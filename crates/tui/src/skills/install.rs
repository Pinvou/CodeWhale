//! Community-skill installer (#140).
//!
//! Pulls user-authored skills from GitHub or direct tarball URLs, validates them
//! against a path-traversal- and size-bounded extractor, and writes them into
//! `<skills_dir>/<name>/`. No backend service, no auto-execution: every install
//! is gated by the per-domain [`crate::network_policy::NetworkPolicy`] and
//! validation rejects any tarball entry that escapes the destination directory.
//!
//! Public surface:
//!
//! * [`InstallSource`] — `github:owner/repo`, raw URL, or curated registry
//!   name. Parsed from a single string with [`InstallSource::parse`].
//! * [`install`] / [`update`] / [`uninstall`] — async install, atomic update,
//!   and clean uninstall. All three preserve a `.installed-from` marker so the
//!   bundled `skill-creator` (which lacks the marker) is never touched.
//! * [`InstallOutcome`] — `Installed` / `NeedsApproval(host)` /
//!   `NetworkDenied(host)`. The `NeedsApproval` variant is returned without
//!   side effects so the caller (slash-command, runtime API, etc.) can route
//!   through its own approval flow.
//!
//! # Hard rules
//!
//! * Validation extracts to a temp directory first. The destination path is
//!   only created (via atomic rename) once the tarball clears every check.
//!   Half-installed skills can never appear on disk.
//! * Path traversal rejection covers both `..` segments and absolute paths.
//!   Symlinks inside the selected skill subtree are rejected — there's no use
//!   case for them in a SKILL.md bundle and they're a notorious foothold for
//!   escape. Multi-skill repository archives may contain unrelated symlinks
//!   outside that selected subtree; those entries are ignored and never
//!   extracted.
//! * No `+x` is granted on extracted files. The optional `/skill trust <name>`
//!   command writes a `.trusted` marker; tool-execution gating is a separate
//!   concern that lives next to the tool registry.
//! * Claude Code plugin archives that contain multiple skills are rejected with
//!   an explicit migration message. Codewhale can install individual
//!   `SKILL.md` bundles, including `.claude/skills/<name>/SKILL.md`, but it
//!   does not execute `plugin.json` plugin runtimes or custom command bundles.

use std::cell::Cell;
use std::fs;
use std::io::{Cursor, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;

use anyhow::{Context, Result, bail};
use flate2::read::GzDecoder;
use futures_util::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::network_policy::{Decision, NetworkPolicy, host_from_url};

fn reqwest_client() -> reqwest::Client {
    codewhale_release::platform_http_client_builder()
        // The shared platform builder sets no timeouts; without a bound, a
        // connection that opens but stalls (dead proxy, black-holed route)
        // hangs installs and registry sync forever. Connect is bounded
        // tightly; the total budget is generous for 5 MiB tarballs on slow
        // links (registry sync fans out 8 of these in parallel).
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(600))
        .build()
        .expect("build platform HTTP client")
}

/// Cache directory for registry-synced skills.
///
/// Lives at `~/.codewhale/cache/skills/` so it's separate from user-installed
/// skills and can be blown away without losing anything irreplaceable.
pub fn default_cache_skills_dir() -> PathBuf {
    crate::config::effective_home_dir().map_or_else(
        || PathBuf::from("/tmp/codewhale/cache/skills"),
        |p| p.join(".codewhale").join("cache").join("skills"),
    )
}

/// Default registry. Falls back to a community-curated `index.json` hosted on
/// GitHub raw; users can override via `[skills] registry_url` in config.toml.
pub const DEFAULT_REGISTRY_URL: &str =
    "https://raw.githubusercontent.com/Hmbown/deepseek-skills/main/index.json";

/// Default per-skill size cap (5 MiB). Honored at unpack time so a malicious
/// gzip bomb can't blow up RAM.
pub const DEFAULT_MAX_SIZE_BYTES: u64 = 5 * 1024 * 1024;
/// Receipt cap for the registry index document itself (`fetch_registry`): a
/// catalog JSON, not a tarball, so it gets its own bound instead of the
/// tarball's compression allowance. Enforced during receipt by the same
/// [`read_body_capped`] helper the download sites use — a hostile registry
/// endpoint can no longer stream an unbounded body into `.text()`.
pub const REGISTRY_INDEX_MAX_BYTES: u64 = 16 * 1024 * 1024;
const SYNC_REGISTRY_CONCURRENCY: usize = 8;

/// File written under each installed skill so [`update`] / [`uninstall`] can
/// recover the original [`InstallSource`] without re-parsing user input.
pub const INSTALLED_FROM_MARKER: &str = ".installed-from";

/// File written under each trusted skill. Currently advisory (the install path
/// never auto-runs anything) — the runtime tool-invocation gate consults this
/// marker before executing scripts that ship with the skill.
pub const TRUSTED_MARKER: &str = ".trusted";

// ─────────────────────────────────────────────────────────────────────────────
// Source parsing
// ─────────────────────────────────────────────────────────────────────────────

/// Where a skill is being installed from. See [`InstallSource::parse`] for the
/// accepted spec syntax.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallSource {
    /// `github:owner/repo`. Resolved to
    /// `https://github.com/<owner>/<repo>/archive/refs/heads/main.tar.gz`
    /// with a `master.tar.gz` fallback on 404.
    GitHubRepo(String),
    /// Raw `http(s)://…` tarball URL. Used as-is.
    DirectUrl(String),
    /// Curated registry lookup key. Looked up via the configured `registry_url`.
    Registry(String),
}

impl InstallSource {
    /// Parse a user-supplied spec. Empty / whitespace-only input is rejected.
    ///
    /// * `github:owner/repo` → [`InstallSource::GitHubRepo`]
    /// * `https://github.com/owner/repo[.git]` (no path past the repo) →
    ///   [`InstallSource::GitHubRepo`]
    /// * any other `http://` or `https://` prefix → [`InstallSource::DirectUrl`]
    /// * anything else → [`InstallSource::Registry`]
    pub fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        if trimmed.is_empty() {
            bail!("install source must not be empty");
        }
        if let Some(rest) = trimmed.strip_prefix("github:") {
            let rest = rest.trim();
            // Reject obviously bogus values up front. We intentionally accept
            // case-insensitive owner/repo so `github:Hmbown/Foo` works.
            let (owner, repo) = rest.split_once('/').with_context(|| {
                format!("github source must be 'github:owner/repo' (got {spec})")
            })?;
            let owner = owner.trim();
            let repo = repo.trim().trim_end_matches('/');
            if owner.is_empty() || repo.is_empty() {
                bail!("github source must be 'github:owner/repo' (got {spec})");
            }
            if owner.contains('/') || repo.contains('/') {
                bail!("github source must be 'github:owner/repo' (got {spec})");
            }
            return Ok(Self::GitHubRepo(format!("{owner}/{repo}")));
        }
        if trimmed.starts_with("https://") || trimmed.starts_with("http://") {
            if let Some(repo) = parse_github_browser_url(trimmed) {
                return Ok(Self::GitHubRepo(repo));
            }
            return Ok(Self::DirectUrl(trimmed.to_string()));
        }
        Ok(Self::Registry(trimmed.to_string()))
    }
}

/// Detect bare `https://github.com/<owner>/<repo>` URLs (with or without a
/// trailing `.git`) and return `owner/repo`. Returns `None` for any URL that
/// already points at a specific archive / blob / tree path — those are real
/// direct URLs and the caller fetches them as-is.
fn parse_github_browser_url(url: &str) -> Option<String> {
    let after_scheme = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let (host, rest) = after_scheme.split_once('/')?;
    if !host.eq_ignore_ascii_case("github.com") && !host.eq_ignore_ascii_case("www.github.com") {
        return None;
    }
    let trimmed = rest.trim_end_matches('/');
    let mut parts = trimmed.splitn(3, '/');
    let owner = parts.next()?.trim();
    let repo = parts.next()?.trim().trim_end_matches(".git");
    if owner.is_empty() || repo.is_empty() {
        return None;
    }
    // If there is a third segment, the URL points at a sub-resource
    // (`/archive/...`, `/blob/...`, `/tree/...`). Treat that as a real direct
    // URL — the user explicitly wants whatever lives at that path.
    if parts.next().is_some() {
        return None;
    }
    Some(format!("{owner}/{repo}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// Outcome / result types
// ─────────────────────────────────────────────────────────────────────────────

/// Outcome of an install attempt.
#[derive(Debug)]
pub enum InstallOutcome {
    /// The skill was installed (or already present and idempotent).
    Installed(InstalledSkill),
    /// The host requires user approval before the install can proceed. The
    /// caller should surface this through whatever approval pathway it has and
    /// retry once approved (typically by adding the host to the policy's
    /// allow list).
    NeedsApproval(String),
    /// The host is denied by network policy. The install is aborted.
    NetworkDenied(String),
}

/// Metadata for a successfully installed skill.
#[derive(Debug, Clone)]
pub struct InstalledSkill {
    /// Skill name (taken from SKILL.md frontmatter).
    pub name: String,
    /// Final on-disk path: `<skills_dir>/<name>/`.
    pub path: PathBuf,
    /// SHA-256 over the downloaded tarball bytes. Used by [`update`] to detect
    /// upstream changes without re-extracting; also surfaced for telemetry /
    /// future signature-verification work.
    #[allow(dead_code)]
    pub source_checksum: String,
}

/// Result of an [`update`] call.
#[derive(Debug)]
pub enum UpdateResult {
    /// Upstream tarball is byte-identical to the on-disk checksum; no action.
    NoChange,
    /// Upstream changed and the on-disk install was atomically replaced.
    Updated(InstalledSkill),
    /// Network policy short-circuited the update. Same semantics as
    /// [`InstallOutcome::NeedsApproval`].
    NeedsApproval(String),
    /// Network policy denied the update.
    NetworkDenied(String),
}

/// Errors that can happen during install. Most variants are flattened into
/// `anyhow::Error` at the public boundary; this enum is used internally so
/// tests can pattern-match without parsing strings.
#[derive(Debug, Error)]
pub enum InstallError {
    #[error("entry escapes destination directory: {0}")]
    PathTraversal(String),
    #[error("entry is too large; uncompressed total would exceed {limit} bytes")]
    OversizedTarball { limit: u64 },
    #[error("missing SKILL.md in archive")]
    MissingSkillMd,
    #[error("SKILL.md frontmatter missing required field: {0}")]
    MissingFrontmatterField(&'static str),
    #[error("symlinks are not allowed in skill tarballs")]
    SymlinkRejected,
    #[error(
        "Claude Code plugin archive contains multiple SKILL.md entries; Codewhale installs one SKILL.md bundle at a time and does not run plugin.json/custom-command runtimes. Install or migrate an individual skills/<name> directory instead"
    )]
    ClaudePluginBundle,
    #[error("skill '{0}' is already installed; use update or remove it first")]
    AlreadyInstalled(String),
    #[error("skill '{0}' was not installed via /skill install (no .installed-from marker)")]
    NotInstalledHere(String),
}

// ─────────────────────────────────────────────────────────────────────────────
// Public API
// ─────────────────────────────────────────────────────────────────────────────

/// Install a community skill into `skills_dir`.
///
/// Steps:
///
/// 1. Resolve `source` to one or more candidate URLs (GitHub adds a
///    `master` fallback after `main`).
/// 2. Consult `network` for the host. `Allow` proceeds; `Deny` returns
///    [`InstallOutcome::NetworkDenied`]; `Prompt` returns
///    [`InstallOutcome::NeedsApproval`] without touching disk.
/// 3. Stream the tarball into a tempfile (capped at `max_size`).
/// 4. Validate the archive (path-traversal, size, no symlinks in the selected
///    skill subtree, SKILL.md present with required frontmatter fields) into a
///    sibling `<name>.tmp/` directory.
/// 5. Atomic-rename `<name>.tmp/` → `<name>/`.
/// 6. Write `.installed-from` and return [`InstalledSkill`].
///
/// `update = false` rejects an existing destination. Pass `update = true`
/// from [`update`] to allow replacement.
///
/// Convenience wrapper over [`install_with_registry`] that uses the bundled
/// [`DEFAULT_REGISTRY_URL`]. Public for downstream consumers (tests, runtime
/// API) even though the slash-command path always goes through
/// [`install_with_registry`] so the user's configured registry wins.
#[allow(dead_code)]
pub async fn install(
    source: InstallSource,
    skills_dir: &Path,
    max_size: u64,
    network: &NetworkPolicy,
    update: bool,
) -> Result<InstallOutcome> {
    install_with_registry(
        source,
        skills_dir,
        max_size,
        network,
        update,
        DEFAULT_REGISTRY_URL,
    )
    .await
}

/// Same as [`install`] but lets the caller override the registry URL. Useful
/// for tests; the slash-command path always uses the configured registry.
pub async fn install_with_registry(
    source: InstallSource,
    skills_dir: &Path,
    max_size: u64,
    network: &NetworkPolicy,
    update: bool,
    registry_url: &str,
) -> Result<InstallOutcome> {
    let urls = candidate_urls(&source, network, registry_url).await?;
    let urls = match urls {
        UrlResolution::Resolved(urls) => urls,
        UrlResolution::NeedsApproval(host) => return Ok(InstallOutcome::NeedsApproval(host)),
        UrlResolution::Denied(host) => return Ok(InstallOutcome::NetworkDenied(host)),
    };

    // Try each URL in order — GitHub returns 404 for `main` on master-only
    // repos, and we don't want to fail the install on that.
    let (bytes, source_url) = match download_first_success(&urls, network, max_size).await? {
        DownloadOutcome::Bytes { bytes, url } => (bytes, url),
        DownloadOutcome::NeedsApproval(host) => return Ok(InstallOutcome::NeedsApproval(host)),
        DownloadOutcome::Denied(host) => return Ok(InstallOutcome::NetworkDenied(host)),
    };

    // Compute a checksum before unpacking so [`update`] can detect upstream
    // no-op changes without redoing the extract.
    let checksum = sha256_hex(&bytes);

    let staged = stage_tarball(&bytes, skills_dir, max_size)?;

    // Move the staged dir into its final location. If `update` is set and the
    // destination exists, replace it; otherwise reject.
    // Keep any backup until content digest + marker write succeed so a failed
    // finalize can restore the previous install.
    let final_path = skills_dir.join(&staged.skill_name);
    let mut backup_path: Option<PathBuf> = None;
    if final_path.exists() {
        if !update {
            // Clean up the staging dir before returning the error.
            let _ = fs::remove_dir_all(&staged.staged_path);
            return Err(InstallError::AlreadyInstalled(staged.skill_name).into());
        }
        // Same ownership gate as plugins/install/place.rs: an update may only
        // replace a tree this installer created. The tarball's top-level name
        // is not proof of ownership — without the marker we would delete a
        // user-authored or system skill that happened to share the name.
        if let Err(err) = reject_unmarked_update(&final_path, &staged.skill_name) {
            let _ = fs::remove_dir_all(&staged.staged_path);
            return Err(err.into());
        }
        let backup = skills_dir.join(format!("{}.bak", staged.skill_name));
        if backup.exists() {
            fs::remove_dir_all(&backup).ok();
        }
        fs::rename(&final_path, &backup).with_context(|| {
            format!(
                "failed to backup existing skill at {}",
                final_path.display()
            )
        })?;
        if let Err(err) = fs::rename(&staged.staged_path, &final_path) {
            fs::rename(&backup, &final_path).ok();
            return Err(err).context("failed to install staged skill");
        }
        backup_path = Some(backup);
    } else {
        if let Some(parent) = final_path.parent() {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create skills directory {}", parent.display())
            })?;
        }
        fs::rename(&staged.staged_path, &final_path).context("failed to install staged skill")?;
    }

    // Write the marker last so a partial install never leaves a stale
    // .installed-from on disk. Prefer v2 with package content digest.
    let spec = source_spec_string(&source);
    let content_digest = match super::package_digest::compute_package_digest(&final_path) {
        Ok(digest) => digest,
        Err(err) => {
            let _ = fs::remove_dir_all(&final_path);
            if let Some(backup) = backup_path.take() {
                let _ = fs::rename(&backup, &final_path);
            }
            return Err(anyhow::anyhow!(
                "installed package failed content digest validation: {err}"
            ));
        }
    };
    if let Err(err) = write_installed_from_v2(
        &final_path,
        &spec,
        Some(&source_url),
        &checksum,
        &content_digest,
        &staged.skill_name,
    ) {
        let _ = fs::remove_dir_all(&final_path);
        if let Some(backup) = backup_path.take() {
            let _ = fs::rename(&backup, &final_path);
        }
        return Err(err);
    }
    if let Some(backup) = backup_path {
        fs::remove_dir_all(&backup).ok();
    }

    Ok(InstallOutcome::Installed(InstalledSkill {
        name: staged.skill_name,
        path: final_path,
        source_checksum: checksum,
    }))
}

/// Re-fetch a previously installed skill and replace it on disk if the
/// upstream tarball changed.
///
/// Reads `.installed-from` to recover the original [`InstallSource`], so
/// a skill installed via `/skill install github:foo/bar` can be updated via
/// `/skill update bar` without the user re-typing the spec.
///
/// Convenience wrapper over [`update_with_registry`].
#[allow(dead_code)]
pub async fn update(
    name: &str,
    skills_dir: &Path,
    max_size: u64,
    network: &NetworkPolicy,
) -> Result<UpdateResult> {
    update_with_registry(name, skills_dir, max_size, network, DEFAULT_REGISTRY_URL).await
}

/// Same as [`update`] but lets the caller override the registry URL.
pub async fn update_with_registry(
    name: &str,
    skills_dir: &Path,
    max_size: u64,
    network: &NetworkPolicy,
    registry_url: &str,
) -> Result<UpdateResult> {
    let target = skill_target_path(name, skills_dir)?;
    if target.exists() {
        ensure_target_within_skills_dir(&target, skills_dir)?;
    }
    let marker_path = target.join(INSTALLED_FROM_MARKER);
    if !marker_path.exists() {
        return Err(InstallError::NotInstalledHere(name.to_string()).into());
    }
    let marker_body = fs::read_to_string(&marker_path)
        .with_context(|| format!("failed to read {}", marker_path.display()))?;
    let marker: InstalledFromMarker = serde_json::from_str(&marker_body)
        .with_context(|| format!("malformed {INSTALLED_FROM_MARKER} for {name}"))?;
    if !is_registry_updatable_spec(&marker.spec) {
        bail!(
            "skill '{name}' was imported locally (spec '{}') and cannot be updated from a registry; \
             re-import or remove it first",
            marker.spec
        );
    }

    // Re-resolve the URL, taking the existing checksum as a short-circuit hint:
    // we still hit the network so the user gets a useful "no upstream change"
    // signal, but we skip the unpack step if the bytes match.
    let source = InstallSource::parse(&marker.spec)?;
    let urls = match candidate_urls(&source, network, registry_url).await? {
        UrlResolution::Resolved(urls) => urls,
        UrlResolution::NeedsApproval(host) => return Ok(UpdateResult::NeedsApproval(host)),
        UrlResolution::Denied(host) => return Ok(UpdateResult::NetworkDenied(host)),
    };
    let (bytes, _url) = match download_first_success(&urls, network, max_size).await? {
        DownloadOutcome::Bytes { bytes, url } => (bytes, url),
        DownloadOutcome::NeedsApproval(host) => return Ok(UpdateResult::NeedsApproval(host)),
        DownloadOutcome::Denied(host) => return Ok(UpdateResult::NetworkDenied(host)),
    };

    let checksum = sha256_hex(&bytes);
    if checksum == marker.source_checksum() {
        return Ok(UpdateResult::NoChange);
    }

    // Bytes changed — fall back to the regular install path with `update = true`
    // so we get the same atomic-replace semantics. Content updates must not
    // inherit a previous trust marker.
    let trust_path = target.join(TRUSTED_MARKER);
    let had_trust = trust_path.exists();
    let outcome =
        install_with_registry(source, skills_dir, max_size, network, true, registry_url).await?;
    match &outcome {
        InstallOutcome::Installed(installed) => {
            if had_trust {
                let _ = fs::remove_file(installed.path.join(TRUSTED_MARKER));
            }
        }
        InstallOutcome::NeedsApproval(_) | InstallOutcome::NetworkDenied(_) => {}
    }
    match outcome {
        InstallOutcome::Installed(installed) => Ok(UpdateResult::Updated(installed)),
        InstallOutcome::NeedsApproval(host) => Ok(UpdateResult::NeedsApproval(host)),
        InstallOutcome::NetworkDenied(host) => Ok(UpdateResult::NetworkDenied(host)),
    }
}

/// Remove a community-installed skill.
///
/// Refuses to touch any directory that doesn't carry the `.installed-from`
/// marker — that's our cue that it's user-owned and not a system skill.
pub fn uninstall(name: &str, skills_dir: &Path) -> Result<()> {
    let target = skill_target_path(name, skills_dir)?;
    if !target.exists() {
        bail!("skill '{name}' is not installed at {}", target.display());
    }
    ensure_target_within_skills_dir(&target, skills_dir)?;
    if !target.join(INSTALLED_FROM_MARKER).exists() {
        return Err(InstallError::NotInstalledHere(name.to_string()).into());
    }
    fs::remove_dir_all(&target)
        .with_context(|| format!("failed to remove {}", target.display()))?;
    Ok(())
}

/// Fetch the curated registry and return the parsed entries.
///
/// Honours `network` (skipping the call entirely on Deny / Prompt).
pub async fn fetch_registry(
    network: &NetworkPolicy,
    registry_url: &str,
) -> Result<RegistryFetchResult> {
    let host = match host_from_url(registry_url) {
        Some(host) => host,
        None => bail!("invalid registry url: {registry_url}"),
    };
    match network.decide(&host) {
        Decision::Allow => {}
        Decision::Deny => return Ok(RegistryFetchResult::Denied(host)),
        Decision::Prompt => return Ok(RegistryFetchResult::NeedsApproval(host)),
    }
    let resp = reqwest_client()
        .get(registry_url)
        .send()
        .await
        .with_context(|| format!("failed to fetch registry {registry_url}"))?
        .error_for_status()
        .with_context(|| format!("registry {registry_url} returned an error status"))?;
    let bytes = read_body_capped(resp, registry_url, REGISTRY_INDEX_MAX_BYTES)
        .await
        .with_context(|| format!("failed to read registry body from {registry_url}"))?;
    let parsed: RegistryDocument = serde_json::from_slice(&bytes)
        .with_context(|| format!("failed to parse registry json from {registry_url}"))?;
    Ok(RegistryFetchResult::Loaded(parsed))
}

// ─────────────────────────────────────────────────────────────────────────────
// Registry sync (issue #433)
// ─────────────────────────────────────────────────────────────────────────────

/// Outcome of a single skill entry during [`sync_registry`].
#[derive(Debug, Clone)]
pub enum SkillSyncOutcome {
    /// Skill downloaded and written to the cache directory.
    Downloaded { name: String, path: PathBuf },
    /// Cached bytes match the upstream ETag / SHA-256; nothing written.
    Fresh { name: String },
    /// Skill download failed; the error is non-fatal so the sync continues.
    Failed { name: String, reason: String },
    /// Network policy blocked the download host.
    Denied { name: String, host: String },
    /// Network policy requires user approval for the download host.
    NeedsApproval { name: String, host: String },
}

/// Overall result of [`sync_registry`].
#[derive(Debug)]
pub enum SyncResult {
    /// Sync completed. `outcomes` contains one entry per skill in the index.
    Done { outcomes: Vec<SkillSyncOutcome> },
    /// The registry fetch was blocked by network policy.
    RegistryDenied(String),
    /// The registry fetch requires user approval.
    RegistryNeedsApproval(String),
}

/// Freshness metadata written alongside each cached skill so subsequent syncs
/// can skip unchanged content.
#[derive(Debug, Serialize, Deserialize)]
struct CacheMeta {
    /// ETag returned by the server for the primary asset, if any.
    #[serde(default)]
    etag: Option<String>,
    /// SHA-256 hex digest of the downloaded bytes.
    sha256: String,
    /// Source URL the asset was fetched from.
    url: String,
}

/// Sync the remote registry to the local cache.
///
/// For every skill listed in `index.json` this function:
///
/// 1. Resolves the download URL (same logic as `install`).
/// 2. Checks the cached `CacheMeta` (etag + sha256) for freshness; skips
///    the download if unchanged.
/// 3. Downloads SKILL.md (and any companion files if the source is a tarball)
///    into `<cache_dir>/<name>/`.
/// 4. Writes updated `CacheMeta` so the next sync is fast.
///
/// Failures per-skill are non-fatal: [`SkillSyncOutcome::Failed`] is recorded
/// and the sync continues. The caller decides how to surface per-skill errors.
pub async fn sync_registry(
    network: &NetworkPolicy,
    registry_url: &str,
    cache_dir: &Path,
    max_size: u64,
) -> Result<SyncResult> {
    let doc = match fetch_registry(network, registry_url).await? {
        RegistryFetchResult::Loaded(doc) => doc,
        RegistryFetchResult::Denied(host) => return Ok(SyncResult::RegistryDenied(host)),
        RegistryFetchResult::NeedsApproval(host) => {
            return Ok(SyncResult::RegistryNeedsApproval(host));
        }
    };

    let outcomes = stream::iter(doc.skills.iter())
        .map(|(name, entry)| sync_one_skill(name, entry, network, cache_dir, max_size))
        .buffered(SYNC_REGISTRY_CONCURRENCY)
        .collect()
        .await;

    Ok(SyncResult::Done { outcomes })
}

/// Sync a single skill entry from the registry into the cache directory.
async fn sync_one_skill(
    name: &str,
    entry: &RegistryEntry,
    network: &NetworkPolicy,
    cache_dir: &Path,
    max_size: u64,
) -> SkillSyncOutcome {
    // Resolve the source to a concrete URL list.
    let source = match InstallSource::parse(&entry.source) {
        Ok(s) => s,
        Err(err) => {
            return SkillSyncOutcome::Failed {
                name: name.to_string(),
                reason: format!("invalid source spec '{}': {err:#}", entry.source),
            };
        }
    };

    // Registry sources in index.json must not point back at another registry.
    if matches!(source, InstallSource::Registry(_)) {
        return SkillSyncOutcome::Failed {
            name: name.to_string(),
            reason: format!("registry entry for '{name}' must not point to another registry entry"),
        };
    }

    let urls = match &source {
        InstallSource::GitHubRepo(repo) => vec![
            format!("https://github.com/{repo}/archive/refs/heads/main.tar.gz"),
            format!("https://github.com/{repo}/archive/refs/heads/master.tar.gz"),
        ],
        InstallSource::DirectUrl(url) => vec![url.clone()],
        InstallSource::Registry(_) => unreachable!("guarded above"),
    };

    // Check the first downloadable URL against any cached meta.
    let skill_cache_dir = cache_dir.join(name);
    let meta_path = skill_cache_dir.join(".cache-meta.json");

    // Try each candidate URL in order.
    for url in &urls {
        let host = match host_from_url(url) {
            Some(h) => h,
            None => continue,
        };
        match network.decide(&host) {
            Decision::Allow => {}
            Decision::Deny => {
                return SkillSyncOutcome::Denied {
                    name: name.to_string(),
                    host,
                };
            }
            Decision::Prompt => {
                return SkillSyncOutcome::NeedsApproval {
                    name: name.to_string(),
                    host,
                };
            }
        }

        // Perform a HEAD request (or conditional GET) for freshness. We use a
        // simple GET with If-None-Match when we have an ETag, falling back to
        // an unconditional GET for servers that don't support ETags.
        let existing_meta: Option<CacheMeta> = meta_path
            .exists()
            .then(|| {
                fs::read_to_string(&meta_path)
                    .ok()
                    .and_then(|s| serde_json::from_str(&s).ok())
            })
            .flatten();

        // Build the request — add If-None-Match if we have a cached ETag.
        let client = reqwest_client();
        let mut req = client.get(url);
        if let Some(ref meta) = existing_meta
            && let Some(ref etag) = meta.etag
        {
            req = req.header("If-None-Match", etag);
        }

        let resp = match req.send().await {
            Ok(r) => r,
            Err(err) => {
                // Network error — try the next candidate URL.
                let _ = err;
                continue;
            }
        };

        let status = resp.status();

        // 304 Not Modified: cached copy is still fresh.
        if status == reqwest::StatusCode::NOT_MODIFIED {
            return SkillSyncOutcome::Fresh {
                name: name.to_string(),
            };
        }

        if status == reqwest::StatusCode::NOT_FOUND {
            // Try next URL (main → master fallback).
            continue;
        }

        if !status.is_success() {
            return SkillSyncOutcome::Failed {
                name: name.to_string(),
                reason: format!("GET {url} returned HTTP {status}"),
            };
        }

        // Capture ETag before consuming the response body.
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());

        // Same receipt-bounded read as the install path: the cap must bound
        // memory during receipt, not just the final buffer
        // (review 5916462145).
        let compressed_cap = max_size.saturating_mul(4);
        let bytes = match read_body_capped(resp, url, compressed_cap).await {
            Ok(b) => b,
            Err(err) => {
                return SkillSyncOutcome::Failed {
                    name: name.to_string(),
                    reason: format!("download from {url} failed: {err:#}"),
                };
            }
        };

        // Compute SHA-256 of the downloaded bytes.
        let sha256 = sha256_hex(&bytes);

        // Short-circuit: if the hash matches the cached one, we're fresh even
        // without a 304 (some CDNs strip ETags on redirects).
        if let Some(ref meta) = existing_meta
            && meta.sha256 == sha256
            && meta.url == *url
        {
            return SkillSyncOutcome::Fresh {
                name: name.to_string(),
            };
        }

        // Determine whether this is a tarball or a plain SKILL.md.
        // Heuristic: the URL ends with `.tar.gz` or `.tgz`, or the content
        // starts with the gzip magic bytes (0x1f 0x8b).
        let is_tarball =
            url.ends_with(".tar.gz") || url.ends_with(".tgz") || bytes.starts_with(&[0x1f, 0x8b]);

        let final_path: PathBuf = if is_tarball {
            // Extract into a temp staging dir, then rename atomically.
            let staged = match stage_tarball(&bytes, cache_dir, max_size) {
                Ok(s) => s,
                Err(err) => {
                    return SkillSyncOutcome::Failed {
                        name: name.to_string(),
                        reason: format!("tarball extraction failed: {err:#}"),
                    };
                }
            };
            // Move staged dir into its final location, replacing any prior cache.
            let dest = cache_dir.join(name);
            if dest.exists() {
                let _ = fs::remove_dir_all(&dest);
            }
            if let Err(err) = fs::rename(&staged.staged_path, &dest) {
                let _ = fs::remove_dir_all(&staged.staged_path);
                return SkillSyncOutcome::Failed {
                    name: name.to_string(),
                    reason: format!("failed to move staged skill into cache: {err:#}"),
                };
            }
            dest
        } else {
            // Plain SKILL.md (or other companion text file). Write directly.
            if let Err(err) = fs::create_dir_all(&skill_cache_dir) {
                return SkillSyncOutcome::Failed {
                    name: name.to_string(),
                    reason: format!("failed to create cache dir: {err:#}"),
                };
            }
            let skill_md_path = skill_cache_dir.join("SKILL.md");
            if let Err(err) = fs::write(&skill_md_path, &bytes) {
                return SkillSyncOutcome::Failed {
                    name: name.to_string(),
                    reason: format!("failed to write SKILL.md to cache: {err:#}"),
                };
            }
            skill_cache_dir.clone()
        };

        // Write the updated freshness metadata.
        let meta = CacheMeta {
            etag,
            sha256,
            url: url.clone(),
        };
        let meta_json = serde_json::to_string(&meta).unwrap_or_default();
        let _ = fs::write(final_path.join(".cache-meta.json"), meta_json);

        return SkillSyncOutcome::Downloaded {
            name: name.to_string(),
            path: final_path,
        };
    }

    // All candidate URLs exhausted without a successful response.
    SkillSyncOutcome::Failed {
        name: name.to_string(),
        reason: format!(
            "all candidate URLs for '{}' failed or were not found",
            entry.source
        ),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Internal helpers
// ─────────────────────────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub(crate) struct InstalledFromMarker {
    pub(crate) spec: String,
    /// v1 download checksum field.
    #[serde(default)]
    checksum: String,
    #[serde(default)]
    source_checksum: Option<String>,
    #[serde(default)]
    #[allow(dead_code)]
    schema_version: Option<u32>,
    #[serde(default)]
    #[allow(dead_code)]
    content_digest: Option<String>,
}

impl InstalledFromMarker {
    pub(crate) fn source_checksum(&self) -> &str {
        self.source_checksum
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(self.checksum.as_str())
    }
}

/// Remote/registry update is only valid for install specs that are not local imports.
#[must_use]
pub fn is_registry_updatable_spec(spec: &str) -> bool {
    let spec = spec.trim();
    !spec.is_empty() && !spec.starts_with("import:")
}

/// Write schema-v2 `.installed-from` metadata (last step of a successful install).
pub fn write_installed_from_v2(
    skill_dir: &Path,
    spec: &str,
    url: Option<&str>,
    source_checksum: &str,
    content_digest: &str,
    installed_name: &str,
) -> Result<()> {
    let body = serde_json::json!({
        "schema_version": 2,
        "spec": spec,
        "url": url,
        "source_checksum": source_checksum,
        "content_digest": content_digest,
        "installed_name": installed_name,
        "registry_version": null,
    });
    fs::write(skill_dir.join(INSTALLED_FROM_MARKER), body.to_string()).with_context(|| {
        format!(
            "failed to write {} for {}",
            INSTALLED_FROM_MARKER,
            skill_dir.display()
        )
    })?;
    Ok(())
}

/// Write schema-v2 `.trusted` bound to a package content digest.
pub fn write_trust_v2(skill_dir: &Path, content_digest: &str) -> Result<()> {
    let body = serde_json::json!({
        "schema_version": 2,
        "content_digest": content_digest,
    });
    fs::write(skill_dir.join(TRUSTED_MARKER), body.to_string()).with_context(|| {
        format!(
            "failed to write {} for {}",
            TRUSTED_MARKER,
            skill_dir.display()
        )
    })?;
    Ok(())
}

/// Curated-registry document. The shape is intentionally minimal so adding
/// optional metadata later (homepage, version, signature) is forward-compatible.
#[derive(Debug, Clone, Deserialize)]
pub struct RegistryDocument {
    /// Map of skill name → entry.
    #[serde(default)]
    pub skills: std::collections::BTreeMap<String, RegistryEntry>,
}

/// One row in the curated registry. Descriptive matching metadata is optional
/// so old indices keep parsing and new registries can publish it gradually.
#[derive(Debug, Clone, Deserialize)]
pub struct RegistryEntry {
    /// Source spec (e.g. `github:owner/repo`).
    pub source: String,
    /// Optional human-readable description.
    #[serde(default)]
    pub description: Option<String>,
    /// Task phrases that should rank this skill above description fallbacks.
    #[serde(default)]
    pub keywords: Vec<String>,
    /// Relevant web domains, optionally written as full URLs by the registry.
    #[serde(default)]
    pub domains: Vec<String>,
}

/// Successful registry fetch result. Same shape as [`InstallOutcome`] for the
/// network-policy outcomes so the caller can drop directly into approval flow.
#[derive(Debug)]
pub enum RegistryFetchResult {
    Loaded(RegistryDocument),
    NeedsApproval(String),
    Denied(String),
}

enum UrlResolution {
    Resolved(Vec<String>),
    NeedsApproval(String),
    Denied(String),
}

enum DownloadOutcome {
    Bytes { bytes: Vec<u8>, url: String },
    NeedsApproval(String),
    Denied(String),
}

/// Outcome of [`fetch_tarball`], shared with the plugin installer (#5182) so
/// both route `Prompt`/`Deny` hosts through their own approval flows instead
/// of growing a second download path.
#[derive(Debug)]
pub(crate) enum FetchOutcome {
    Bytes { bytes: Vec<u8>, url: String },
    NeedsApproval(String),
    Denied(String),
}

/// Resolve a *remote* [`InstallSource`] (GitHub repo or direct tarball URL)
/// and download the first reachable candidate under the network policy.
/// Registry sources are rejected: skill registry resolution stays inside
/// [`candidate_urls`], and the plugin install on-ramp has no registry index.
pub(crate) async fn fetch_tarball(
    source: &InstallSource,
    network: &NetworkPolicy,
    max_size: u64,
) -> Result<FetchOutcome> {
    let urls = match source {
        InstallSource::GitHubRepo(repo) => vec![
            format!("https://github.com/{repo}/archive/refs/heads/main.tar.gz"),
            format!("https://github.com/{repo}/archive/refs/heads/master.tar.gz"),
        ],
        InstallSource::DirectUrl(url) => vec![url.clone()],
        InstallSource::Registry(name) => {
            bail!("registry source '{name}' cannot be fetched as a plain tarball")
        }
    };
    Ok(
        match download_first_success(&urls, network, max_size).await? {
            DownloadOutcome::Bytes { bytes, url } => FetchOutcome::Bytes { bytes, url },
            DownloadOutcome::NeedsApproval(host) => FetchOutcome::NeedsApproval(host),
            DownloadOutcome::Denied(host) => FetchOutcome::Denied(host),
        },
    )
}

/// Resolve the source spec into one or more candidate URLs to try in order.
async fn candidate_urls(
    source: &InstallSource,
    network: &NetworkPolicy,
    registry_url: &str,
) -> Result<UrlResolution> {
    match source {
        InstallSource::GitHubRepo(repo) => {
            // GitHub's archive endpoint lives on `codeload.github.com` after
            // the redirect, but the public URL we hit is `github.com`. Both
            // typically appear in user allow lists; we check the canonical
            // host.
            Ok(UrlResolution::Resolved(vec![
                format!("https://github.com/{repo}/archive/refs/heads/main.tar.gz"),
                format!("https://github.com/{repo}/archive/refs/heads/master.tar.gz"),
            ]))
        }
        InstallSource::DirectUrl(url) => Ok(UrlResolution::Resolved(vec![url.clone()])),
        InstallSource::Registry(name) => {
            match fetch_registry(network, registry_url).await? {
                RegistryFetchResult::Loaded(doc) => {
                    let entry = doc
                        .skills
                        .get(name)
                        .with_context(|| format!("skill '{name}' not found in registry"))?
                        .clone();
                    let inner = InstallSource::parse(&entry.source).with_context(|| {
                        format!(
                            "registry entry for '{name}' has invalid source: {}",
                            entry.source
                        )
                    })?;
                    // Recurse only one level — registry pointing at registry is
                    // disallowed to avoid cycles.
                    if matches!(inner, InstallSource::Registry(_)) {
                        bail!("registry entry for '{name}' must not point to another registry");
                    }
                    // Reuse this function for the inner source so GitHub fallback
                    // still applies.
                    Box::pin(candidate_urls(&inner, network, registry_url)).await
                }
                RegistryFetchResult::NeedsApproval(host) => Ok(UrlResolution::NeedsApproval(host)),
                RegistryFetchResult::Denied(host) => Ok(UrlResolution::Denied(host)),
            }
        }
    }
}

/// Download the first URL whose host the policy allows and which returns 2xx.
/// Returns `NeedsApproval` if every candidate hit `Prompt`, or `Denied` if every
/// candidate was denied.
async fn download_first_success(
    urls: &[String],
    network: &NetworkPolicy,
    max_size: u64,
) -> Result<DownloadOutcome> {
    let mut last_status: Option<reqwest::StatusCode> = None;
    let mut prompt_host: Option<String> = None;
    let mut denied_host: Option<String> = None;
    for url in urls {
        let host = match host_from_url(url) {
            Some(h) => h,
            None => bail!("invalid download url: {url}"),
        };
        match network.decide(&host) {
            Decision::Allow => {}
            Decision::Deny => {
                denied_host.get_or_insert(host);
                continue;
            }
            Decision::Prompt => {
                prompt_host.get_or_insert(host);
                continue;
            }
        }
        match download_with_cap(url, max_size).await? {
            DownloadAttempt::Bytes(bytes) => {
                return Ok(DownloadOutcome::Bytes {
                    bytes,
                    url: url.clone(),
                });
            }
            DownloadAttempt::NotFound(status) => {
                last_status = Some(status);
                continue;
            }
        }
    }
    if let Some(host) = denied_host {
        return Ok(DownloadOutcome::Denied(host));
    }
    if let Some(host) = prompt_host {
        return Ok(DownloadOutcome::NeedsApproval(host));
    }
    bail!(
        "failed to download skill (last status: {})",
        last_status
            .map(|s| s.to_string())
            .unwrap_or_else(|| "unknown".to_string())
    );
}

#[derive(Debug)]
enum DownloadAttempt {
    Bytes(Vec<u8>),
    NotFound(reqwest::StatusCode),
}

/// Read a response body into memory with a compressed-size cap ENFORCED
/// DURING RECEIPT (review 5916462145): an oversized declared
/// `Content-Length` is rejected before any body byte is buffered, and the
/// body is read chunk-by-chunk with the cap checked BEFORE each chunk is
/// appended — the cap bounds process memory, not just the final buffer.
async fn read_body_capped(
    resp: reqwest::Response,
    url: &str,
    compressed_cap: u64,
) -> Result<Vec<u8>> {
    if let Some(declared) = resp.content_length()
        && declared > compressed_cap
    {
        bail!("{url} declares {declared} bytes, over the compressed cap of {compressed_cap}");
    }
    let mut stream = resp.bytes_stream();
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.with_context(|| format!("failed to read body of {url}"))?;
        if bytes.len() as u64 + chunk.len() as u64 > compressed_cap {
            bail!("{url} exceeds compressed size cap of {compressed_cap} bytes");
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// Stream a URL into memory with a size cap ENFORCED DURING RECEIPT
/// (review 5916462145) — see [`read_body_capped`]. (The *4 accounts for
/// compression; the unpack step still enforces `max_size` on the
/// *uncompressed* bytes.)
async fn download_with_cap(url: &str, max_size: u64) -> Result<DownloadAttempt> {
    let resp = reqwest_client()
        .get(url)
        .send()
        .await
        .with_context(|| format!("failed to GET {url}"))?;
    let status = resp.status();
    if !status.is_success() {
        if status == reqwest::StatusCode::NOT_FOUND {
            return Ok(DownloadAttempt::NotFound(status));
        }
        bail!("download {url} returned {status}");
    }
    // Soft cap on the *compressed* download — well above max_size to allow
    // for highly compressible payloads but still bounded.
    let compressed_cap = max_size.saturating_mul(4);
    let bytes = read_body_capped(resp, url, compressed_cap).await?;
    Ok(DownloadAttempt::Bytes(bytes))
}

struct StagedSkill {
    skill_name: String,
    staged_path: PathBuf,
}

/// Validate a tarball and extract it into `<skills_dir>/<name>.tmp/`.
fn stage_tarball(bytes: &[u8], skills_dir: &Path, max_size: u64) -> Result<StagedSkill> {
    fs::create_dir_all(skills_dir)
        .with_context(|| format!("failed to create skills directory {}", skills_dir.display()))?;

    // Two passes: first determine the skill name (and therefore the staged
    // dir) by finding the SKILL.md, then extract under that staged dir.
    // Both passes share the same archive bytes; we reset by wrapping fresh
    // decoders.

    let scan = scan_tarball(bytes, max_size)?;

    // Prepare staged directory. Use a `.tmp` suffix so a crashed install
    // never collides with a real name; remove any leftover from a prior
    // failed attempt.
    let staged_path = skills_dir.join(format!("{}.tmp", scan.skill_name));
    if staged_path.exists() {
        fs::remove_dir_all(&staged_path).with_context(|| {
            format!(
                "failed to clean stale staging dir {}",
                staged_path.display()
            )
        })?;
    }
    fs::create_dir_all(&staged_path)
        .with_context(|| format!("failed to create staging dir {}", staged_path.display()))?;

    // Second pass — extract.
    let result = extract_into(&scan, bytes, &staged_path, max_size);
    if let Err(err) = result {
        // Cleanup on failure so a half-staged directory doesn't survive.
        let _ = fs::remove_dir_all(&staged_path);
        return Err(err);
    }

    Ok(StagedSkill {
        skill_name: scan.skill_name,
        staged_path,
    })
}

#[derive(Debug)]
struct TarballScan {
    /// Skill name from SKILL.md frontmatter.
    skill_name: String,
    /// Archive prefix to strip from each entry (e.g. `repo-main/`). May be empty.
    prefix: String,
    /// Sub-directory inside `prefix` that the SKILL.md lives in (`""` if root,
    /// or `skills/<name>` for repos that bundle multiple skills).
    skill_root: String,
}

/// First pass: locate SKILL.md, validate frontmatter, compute total size,
/// reject path-traversal entries and symlinks inside the selected install
/// subtree. We do not write anything in this pass; that's the second pass's job.
fn scan_tarball(bytes: &[u8], max_size: u64) -> Result<TarballScan> {
    with_bounded_tar_archive(
        bytes,
        max_size,
        || InstallError::OversizedTarball { limit: max_size }.into(),
        |archive, metadata_allowance| {
            let mut total_size: u64 = 0;
            let mut prefix: Option<String> = None;
            let mut skill_md_relative: Option<(SkillMdCandidate, Vec<u8>)> = None;
            let mut skill_md_candidate_count: usize = 0;
            let mut has_claude_plugin_manifest = false;
            let mut link_paths: Vec<String> = Vec::new();

            for entry in archive
                .entries()
                .context("failed to read tar entries (corrupt archive?)")?
            {
                let mut entry = entry.context("failed to read tar entry")?;
                if !charge_tarball_entry(metadata_allowance) {
                    return Err(anyhow::Error::from(InstallError::OversizedTarball {
                        limit: max_size,
                    })
                    .context(format!(
                        "archive exceeds the {MAX_TARBALL_ENTRIES} entry limit"
                    )));
                }
                let header = entry.header().clone();
                let entry_type = header.entry_type();
                let path = entry
                    .path()
                    .context("tar entry has invalid path")?
                    .to_path_buf();
                let path_str = path.to_string_lossy().into_owned();
                if !is_safe_path(&path) {
                    return Err(InstallError::PathTraversal(path_str).into());
                }
                if is_claude_plugin_manifest_path(&path) {
                    has_claude_plugin_manifest = true;
                }

                // Track total size against `max_size` (uncompressed) using the
                // entry's effective size (PAX `size` overrides the raw ustar
                // header), maxed with the raw header so neither view can
                // understate it.
                let declared_size = effective_entry_size(&entry, &header);
                let remaining = max_size.saturating_sub(total_size);
                total_size = add_entry_size(total_size, declared_size, max_size)?;

                // Detect prefix from the first entry. GitHub archives wrap
                // everything in `<repo>-<branch>/`; direct tarballs may have no
                // prefix. We treat the first path component as the prefix iff
                // the archive has more than one entry under it, but for
                // SKILL.md detection we just strip the first component if every
                // entry shares it.
                if prefix.is_none() {
                    if let Some(Component::Normal(first)) = path.components().next() {
                        let candidate = first.to_string_lossy().into_owned();
                        // Only treat the first component as a prefix if it's a
                        // directory-like (no extension and the path has more
                        // components). Otherwise leave prefix empty.
                        if path.components().count() > 1 {
                            prefix = Some(candidate);
                        } else {
                            prefix = Some(String::new());
                        }
                    } else {
                        prefix = Some(String::new());
                    }
                }

                if entry_type_is_link(entry_type) {
                    link_paths.push(path_str);
                    continue;
                }

                // SKILL.md detection. Match the same workflow layouts that
                // runtime discovery understands:
                //   * `<prefix>/SKILL.md`
                //   * `<prefix>/*/skills/<name>/SKILL.md`
                //   * `<prefix>/<name>/SKILL.md`
                if entry_type.is_file() {
                    let stripped = strip_prefix(&path_str, prefix.as_deref().unwrap_or(""));
                    if let Some(candidate) = skill_md_candidate(&stripped) {
                        skill_md_candidate_count += 1;
                        let buf = read_entry_bounded(&mut entry, declared_size, remaining)
                            .map_err(|error| {
                                map_bounded_entry_read_error(
                                    error,
                                    "SKILL.md from archive".to_string(),
                                    || InstallError::OversizedTarball { limit: max_size }.into(),
                                )
                            })?;
                        // Prefer the most explicit match: repo-root SKILL.md
                        // first, then known skill-directory layouts, then a
                        // single nested `<name>/SKILL.md` repository.
                        let replace = skill_md_relative
                            .as_ref()
                            .is_none_or(|(current, _)| candidate.rank < current.rank);
                        if replace {
                            skill_md_relative = Some((candidate, buf));
                        }
                    }
                }
            }

            let prefix = prefix.unwrap_or_default();
            if has_claude_plugin_manifest && skill_md_candidate_count > 1 {
                return Err(InstallError::ClaudePluginBundle.into());
            }
            let (skill_md, skill_md_bytes) = skill_md_relative
                .ok_or(InstallError::MissingSkillMd)
                .map_err(anyhow::Error::from)?;

            for link_path in link_paths {
                if is_within_selected_root(&link_path, &prefix, &skill_md.skill_root) {
                    return Err(InstallError::SymlinkRejected.into());
                }
            }

            // Parse frontmatter to extract the skill name. We reuse the same
            // parser shape as `SkillRegistry::parse_skill` but inline it here
            // so we don't depend on the discovery module's private function.
            let name = parse_frontmatter_name(&skill_md_bytes)?;

            Ok(TarballScan {
                skill_name: name,
                prefix,
                skill_root: skill_md.skill_root,
            })
        },
    )
}

struct SkillMdCandidate {
    rank: u8,
    skill_root: String,
}

fn skill_md_candidate(stripped_path: &str) -> Option<SkillMdCandidate> {
    if stripped_path.eq_ignore_ascii_case("SKILL.md") {
        return Some(SkillMdCandidate {
            rank: 0,
            skill_root: String::new(),
        });
    }

    let parts: Vec<&str> = stripped_path.split('/').collect();
    if parts
        .last()
        .is_none_or(|last| !last.eq_ignore_ascii_case("SKILL.md"))
    {
        return None;
    }

    // Common workflow-pack layouts:
    // `skills/<name>/SKILL.md`, `.agents/skills/<name>/SKILL.md`,
    // `.claude/skills/<name>/SKILL.md`, and nested package layouts such as
    // `packages/foo/skills/<name>/SKILL.md`.
    if parts.len() >= 3 {
        let container = parts[parts.len() - 3];
        let name = parts[parts.len() - 2];
        if container.eq_ignore_ascii_case("skills") && !name.is_empty() {
            return Some(SkillMdCandidate {
                rank: 1,
                skill_root: parts[..parts.len() - 1].join("/"),
            });
        }
    }

    // Single-skill repos sometimes keep their root tidy with
    // `<skill-name>/SKILL.md` plus sibling docs at repo root.
    if parts.len() == 2 && !parts[0].is_empty() {
        return Some(SkillMdCandidate {
            rank: 2,
            skill_root: parts[0].to_string(),
        });
    }

    None
}

fn is_claude_plugin_manifest_path(path: &Path) -> bool {
    let parts: Vec<String> = path
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect();

    parts.windows(2).any(|window| {
        window[0].eq_ignore_ascii_case(".claude-plugin")
            && window[1].eq_ignore_ascii_case("plugin.json")
    })
}

fn extract_into(scan: &TarballScan, bytes: &[u8], dest: &Path, max_size: u64) -> Result<()> {
    let prefix_with_root = if scan.skill_root.is_empty() {
        scan.prefix.clone()
    } else if scan.prefix.is_empty() {
        scan.skill_root.clone()
    } else {
        format!("{}/{}", scan.prefix, scan.skill_root)
    };

    with_bounded_tar_archive(
        bytes,
        max_size,
        || InstallError::OversizedTarball { limit: max_size }.into(),
        |archive, metadata_allowance| {
            let mut total_size: u64 = 0;

            for entry in archive
                .entries()
                .context("failed to read tar entries (corrupt archive?)")?
            {
                let mut entry = entry.context("failed to read tar entry")?;
                if !charge_tarball_entry(metadata_allowance) {
                    return Err(anyhow::Error::from(InstallError::OversizedTarball {
                        limit: max_size,
                    })
                    .context(format!(
                        "archive exceeds the {MAX_TARBALL_ENTRIES} entry limit"
                    )));
                }
                let header = entry.header().clone();
                let entry_type = header.entry_type();
                let path = entry
                    .path()
                    .context("tar entry has invalid path")?
                    .to_path_buf();
                let path_str = path.to_string_lossy().into_owned();
                if !is_safe_path(&path) {
                    return Err(InstallError::PathTraversal(path_str).into());
                }

                // Only extract entries that live under our skill root. For
                // simple tarballs (`SKILL.md` at root) that's everything; for
                // multi-skill repos it's the `skills/<name>/` slice.
                let stripped = strip_prefix(&path_str, &prefix_with_root).into_owned();
                if stripped.is_empty() && entry_type.is_dir() {
                    // The root directory itself — already created.
                    continue;
                }
                if stripped == path_str && !prefix_with_root.is_empty() {
                    // Nothing to strip => entry is outside our subtree, skip.
                    continue;
                }
                // Defense-in-depth: re-validate the stripped path.
                let stripped_path = Path::new(&stripped);
                if !is_safe_path(stripped_path) {
                    return Err(InstallError::PathTraversal(stripped).into());
                }
                // Links inside the selected subtree are rejected before any
                // skip, so a dot-named symlink cannot evade link rejection.
                if entry_type_is_link(entry_type) {
                    return Err(InstallError::SymlinkRejected.into());
                }
                // Never materialize archive-shipped install/trust markers: a
                // forged `.installed-from` would rewrite provenance and a
                // forged `.trusted` would look like an existing trust receipt.
                // Only those reserved names are skipped; every other dot-named
                // file (e.g. `.gitignore`) is extracted as before.
                if is_reserved_install_marker(stripped_path) {
                    continue;
                }

                let target = dest.join(stripped_path);
                // Final paranoia check: ensure the resolved target stays under
                // dest. We can't canonicalize (target doesn't exist yet), so we
                // walk components one more time after composing.
                let target_components: Vec<_> = target.components().collect();
                let dest_components: Vec<_> = dest.components().collect();
                if !target_components.starts_with(dest_components.as_slice()) {
                    return Err(InstallError::PathTraversal(stripped).into());
                }

                if entry_type.is_dir() {
                    fs::create_dir_all(&target)
                        .with_context(|| format!("failed to create dir {}", target.display()))?;
                    continue;
                }
                if entry_type.is_file() {
                    if let Some(parent) = target.parent() {
                        fs::create_dir_all(parent).with_context(|| {
                            format!("failed to create dir {}", parent.display())
                        })?;
                    }
                    let declared_size = effective_entry_size(&entry, &header);
                    let remaining = max_size.saturating_sub(total_size);
                    let buf = read_entry_bounded(&mut entry, declared_size, remaining).map_err(
                        |error| {
                            map_bounded_entry_read_error(error, path.display().to_string(), || {
                                InstallError::OversizedTarball { limit: max_size }.into()
                            })
                        },
                    )?;
                    total_size = add_entry_size(total_size, buf.len() as u64, max_size)?;
                    let mut out = fs::OpenOptions::new()
                        .create_new(true)
                        .write(true)
                        .open(&target)
                        .with_context(|| format!("failed to create {}", target.display()))?;
                    out.write_all(&buf)
                        .with_context(|| format!("failed to write {}", target.display()))?;
                }
            }
            Ok(())
        },
    )
}

fn selected_root(prefix: &str, skill_root: &str) -> String {
    if skill_root.is_empty() {
        prefix.to_string()
    } else if prefix.is_empty() {
        skill_root.to_string()
    } else {
        format!("{prefix}/{skill_root}")
    }
}

fn is_within_selected_root(path: &str, prefix: &str, skill_root: &str) -> bool {
    let root = selected_root(prefix, skill_root);
    if root.is_empty() {
        return true;
    }
    path == root || path.starts_with(&format!("{root}/"))
}

/// Whether a staged/archive path is one of the reserved install/trust marker
/// file names ([`INSTALLED_FROM_MARKER`], [`TRUSTED_MARKER`]).
///
/// Archive extraction must never materialize these markers: an archive-shipped
/// `.installed-from` would forge install provenance and an archive-shipped
/// `.trusted` would look like an existing trust receipt. Only these exact
/// reserved names are excluded — every other dot-named file (`.gitignore`,
/// `.env.example`, `.assets/...`) is extracted normally, matching pre-existing
/// behavior.
pub(crate) fn is_reserved_install_marker(path: &Path) -> bool {
    path.components().any(|component| {
        matches!(component, Component::Normal(name)
            if name == std::ffi::OsStr::new(INSTALLED_FROM_MARKER)
                || name == std::ffi::OsStr::new(TRUSTED_MARKER))
    })
}

/// Ensure a tar path has no `..` segments and is not absolute.
pub(crate) fn is_safe_path(path: &Path) -> bool {
    if path.is_absolute() {
        return false;
    }
    for component in path.components() {
        match component {
            Component::ParentDir => return false,
            Component::Prefix(_) | Component::RootDir => return false,
            _ => {}
        }
    }
    true
}

/// Whether a tar entry is a symbolic or hard link.
pub(crate) fn entry_type_is_link(entry_type: tar::EntryType) -> bool {
    entry_type.is_symlink() || entry_type.is_hard_link()
}

/// Accumulate one entry's size, rejecting arithmetic overflow and totals above
/// `max_size`. A total exactly equal to `max_size` is allowed.
pub fn add_entry_size(
    total: u64,
    added: u64,
    max_size: u64,
) -> std::result::Result<u64, InstallError> {
    let total = total
        .checked_add(added)
        .ok_or(InstallError::OversizedTarball { limit: max_size })?;
    if total > max_size {
        return Err(InstallError::OversizedTarball { limit: max_size });
    }
    Ok(total)
}

/// Effective payload size of a tar entry: PAX `size` overrides the raw ustar
/// header, so take the max of both views to fail closed if either is larger.
pub(crate) fn effective_entry_size<R: Read>(
    entry: &tar::Entry<'_, R>,
    header: &tar::Header,
) -> u64 {
    entry.size().max(header.size().unwrap_or(0))
}

/// Outcome of reading a tar entry payload under a remaining byte budget.
pub(crate) enum BoundedEntryReadError {
    /// The declared size or delivered bytes exceed the remaining budget;
    /// callers map this neutral signal to their module's oversized error.
    Overflow,
    Io(std::io::Error),
}

/// Read a tar entry payload into memory while enforcing `declared_size` and
/// `remaining_budget` bytes.
///
/// Rejects a declared size past the remaining budget before reading, then
/// reads through `take(declared + 1)`. `tar::Entry` already bounds its own
/// reads by the entry's effective size, so the `take` + overflow check is
/// defense in depth against a size discrepancy rather than the primary cap.
pub(crate) fn read_entry_bounded<R: Read>(
    entry: R,
    declared_size: u64,
    remaining_budget: u64,
) -> std::result::Result<Vec<u8>, BoundedEntryReadError> {
    if declared_size > remaining_budget {
        return Err(BoundedEntryReadError::Overflow);
    }
    let mut buf = Vec::new();
    entry
        .take(declared_size.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(BoundedEntryReadError::Io)?;
    if buf.len() as u64 > declared_size {
        return Err(BoundedEntryReadError::Overflow);
    }
    Ok(buf)
}

/// Map a [`BoundedEntryReadError`] from either install surface: an overflow
/// becomes the surface's oversized error and an I/O failure carries the entry
/// context. Shared between skills and plugins — the two former copies were
/// algorithmically identical apart from the oversized constructor.
pub(crate) fn map_bounded_entry_read_error(
    error: BoundedEntryReadError,
    read_context: String,
    oversized: impl FnOnce() -> anyhow::Error,
) -> anyhow::Error {
    match error {
        BoundedEntryReadError::Overflow => oversized(),
        BoundedEntryReadError::Io(error) => {
            anyhow::Error::new(error).context(format!("failed to read {read_context}"))
        }
    }
}

/// Decompressed-byte allowance above the content budget for tar headers,
/// padding, and extension metadata (`x`, `L`, `K`). `tar::Archive::entries`
/// decodes those extension payloads internally before yielding an entry, so
/// they never reach `add_entry_size`; this bounded allowance caps them.
pub(crate) const TAR_METADATA_ALLOWANCE_BYTES: u64 = 1024 * 1024;

fn decompressed_stream_cap(max_size: u64) -> u64 {
    max_size.saturating_add(TAR_METADATA_ALLOWANCE_BYTES)
}

/// `Read` adapter that fails once a decompressed stream exceeds
/// `limit + extra` bytes and records the overrun in a shared flag. `extra` is
/// a shared cell the owning pass grows as it yields entries (see
/// `ENTRY_METADATA_ALLOWANCE_STEP`), so header/padding overhead scales with
/// the archive's entry count instead of a fixed allowance that could
/// false-reject legitimate near-cap bundles.
pub(crate) struct LimitedReader<R> {
    inner: R,
    limit: u64,
    extra: Rc<Cell<u64>>,
    read: u64,
    exceeded: Rc<Cell<bool>>,
}

/// Per-yielded-entry growth of the decompressed-stream allowance: a 512-byte
/// header plus data padding, plus headroom for a PAX/GNU extension record
/// (header + padded record runs ~1.5-2 KiB actual, and tar-rs consumes the
/// extension records before yielding the owning entry, so the charge for
/// them lands one yield late).
pub(crate) const ENTRY_METADATA_ALLOWANCE_STEP: u64 = 2048;

/// Hard ceiling on the number of entries one tarball may yield in a scan or
/// extract pass, mirroring the local-copy path's `MAX_BUNDLE_FILES`: a
/// header-only archive costs only ~512 stream bytes per entry against this
/// per-entry allowance, so an unbounded entry count would let the allowance
/// grow without limit and drive millions of `create_new` writes during
/// extraction.
pub(crate) const MAX_TARBALL_ENTRIES: u64 = 4_096;

/// The allowance value at which the entry ceiling fires
/// (`MAX_TARBALL_ENTRIES * ENTRY_METADATA_ALLOWANCE_STEP`). The scan/extract
/// loops charge each yielded entry through [`charge_tarball_entry`], which
/// checks this cell, bounding both the allowance itself and the number of
/// files written.
pub(crate) const MAX_TARBALL_METADATA_ALLOWANCE: u64 =
    ENTRY_METADATA_ALLOWANCE_STEP * MAX_TARBALL_ENTRIES;

/// Charge one yielded entry against the shared per-entry metadata allowance
/// and report whether the archive is still within [`MAX_TARBALL_ENTRIES`].
///
/// Returns `false` on the first entry past the ceiling; callers fail closed
/// with their surface's oversized error (augmented with an entry-limit
/// context) once this trips. A header-only entry costs only ~512 stream
/// bytes against the allowance, so the decompressed-stream cap alone cannot
/// bound the entry count.
pub(crate) fn charge_tarball_entry(metadata_allowance: &Cell<u64>) -> bool {
    let charged = metadata_allowance
        .get()
        .saturating_add(ENTRY_METADATA_ALLOWANCE_STEP);
    metadata_allowance.set(charged);
    charged <= MAX_TARBALL_METADATA_ALLOWANCE
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let remaining = self
            .limit
            .saturating_add(self.extra.get())
            .saturating_sub(self.read);
        if remaining == 0 {
            // Probe a byte so a stream ending exactly at the cap is EOF rather
            // than an overrun.
            let mut probe = [0_u8; 1];
            return match self.inner.read(&mut probe) {
                Ok(0) => Ok(0),
                Ok(_) => {
                    self.exceeded.set(true);
                    Err(std::io::Error::other(
                        "decompressed archive exceeds its allowed size",
                    ))
                }
                Err(error) => Err(error),
            };
        }
        let max_read = remaining.min(buf.len() as u64) as usize;
        let n = self.inner.read(&mut buf[..max_read])?;
        self.read += n as u64;
        Ok(n)
    }
}

/// Run `process` over a gzip-decoded tar archive whose decompressed stream is
/// capped at `max_size + TAR_METADATA_ALLOWANCE_BYTES`, plus a per-entry
/// metadata allowance the pass grows by `ENTRY_METADATA_ALLOWANCE_STEP` for
/// every yielded entry (headers, padding, and PAX/GNU extension records scale
/// with the entry count). If the cap trips, `oversized` supplies the caller's
/// existing oversized error instead of a generic I/O error. The second
/// closure argument is that shared allowance cell.
pub(crate) fn with_bounded_tar_archive<'a, T, F>(
    bytes: &'a [u8],
    max_size: u64,
    oversized: impl FnOnce() -> anyhow::Error,
    process: F,
) -> Result<T>
where
    F: FnOnce(
        &mut tar::Archive<LimitedReader<GzDecoder<Cursor<&'a [u8]>>>>,
        &Cell<u64>,
    ) -> Result<T>,
{
    let exceeded = Rc::new(Cell::new(false));
    let metadata_allowance = Rc::new(Cell::new(0_u64));
    let reader = LimitedReader {
        inner: GzDecoder::new(Cursor::new(bytes)),
        limit: decompressed_stream_cap(max_size),
        extra: Rc::clone(&metadata_allowance),
        read: 0,
        exceeded: Rc::clone(&exceeded),
    };
    let mut archive = tar::Archive::new(reader);
    process(&mut archive, &metadata_allowance)
        .map_err(|error| if exceeded.get() { oversized() } else { error })
}

fn skill_target_path(name: &str, skills_dir: &Path) -> Result<PathBuf> {
    let name = validate_skill_name_segment(name)?;
    Ok(skills_dir.join(name))
}

pub(crate) fn validate_skill_name_segment(name: &str) -> Result<&str> {
    if name.is_empty() || name.trim() != name || name.chars().any(char::is_whitespace) {
        bail!("skill name must be a single path-safe segment (got '{name}')");
    }
    if name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        bail!("skill name must be a single path-safe segment (got '{name}')");
    }
    let mut components = Path::new(name).components();
    if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
        bail!("skill name must be a single path-safe segment (got '{name}')");
    }
    Ok(name)
}

fn ensure_target_within_skills_dir(target: &Path, skills_dir: &Path) -> Result<()> {
    let skills_dir = fs::canonicalize(skills_dir)
        .with_context(|| format!("failed to resolve {}", skills_dir.display()))?;
    let target = fs::canonicalize(target)
        .with_context(|| format!("failed to resolve {}", target.display()))?;
    if !target.starts_with(&skills_dir) {
        bail!(
            "skill path {} escapes skills directory {}",
            target.display(),
            skills_dir.display()
        );
    }
    Ok(())
}

/// Strip a leading directory prefix (e.g. `repo-main/`) from a tarball path.
fn strip_prefix<'a>(path: &'a str, prefix: &str) -> std::borrow::Cow<'a, str> {
    if prefix.is_empty() {
        return std::borrow::Cow::Borrowed(path);
    }
    let with_slash = format!("{prefix}/");
    if let Some(rest) = path.strip_prefix(&with_slash) {
        std::borrow::Cow::Owned(rest.to_string())
    } else if path == prefix {
        std::borrow::Cow::Borrowed("")
    } else {
        std::borrow::Cow::Borrowed(path)
    }
}

/// Extract `name:` and ensure `description:` exist in the SKILL.md frontmatter.
/// Also verifies the leading `---` fence so we reject malformed files early.
fn parse_frontmatter_name(bytes: &[u8]) -> Result<String> {
    let content = std::str::from_utf8(bytes).context("SKILL.md is not valid UTF-8")?;
    let trimmed = content.trim_start();
    if !trimmed.starts_with("---") {
        bail!("SKILL.md is missing the leading '---' frontmatter fence");
    }
    let after_open = &trimmed[3..];
    let close = after_open.find("---").ok_or_else(|| {
        anyhow::anyhow!("SKILL.md is missing the closing '---' frontmatter fence")
    })?;
    let frontmatter = &after_open[..close];

    let mut name: Option<String> = None;
    let mut has_description = false;
    for raw in frontmatter.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once(':') {
            let key = key.trim().to_ascii_lowercase();
            let value = value.trim().to_string();
            match key.as_str() {
                "name" if !value.is_empty() => name = Some(value),
                "description" if !value.is_empty() => has_description = true,
                _ => {}
            }
        }
    }

    let name = name.ok_or(InstallError::MissingFrontmatterField("name"))?;
    if !has_description {
        return Err(InstallError::MissingFrontmatterField("description").into());
    }
    if validate_skill_name_segment(&name).is_err() {
        bail!("SKILL.md `name` must be a single path-safe segment (got '{name}')");
    }
    Ok(name)
}

fn reject_unmarked_update(final_path: &Path, name: &str) -> std::result::Result<(), InstallError> {
    if final_path.join(INSTALLED_FROM_MARKER).exists() {
        Ok(())
    } else {
        Err(InstallError::NotInstalledHere(name.to_string()))
    }
}

pub(crate) fn source_spec_string(source: &InstallSource) -> String {
    match source {
        InstallSource::GitHubRepo(repo) => format!("github:{repo}"),
        InstallSource::DirectUrl(url) => url.clone(),
        InstallSource::Registry(name) => name.clone(),
    }
}

pub(crate) fn sha256_hex(bytes: &[u8]) -> String {
    hex_bytes(Sha256::digest(bytes))
}

fn hex_bytes(bytes: impl AsRef<[u8]>) -> String {
    let bytes = bytes.as_ref();
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

/// Raw adversarial tarball fixtures shared by skill and plugin install tests.
#[cfg(test)]
pub(crate) mod test_fixtures {
    use std::io::Write as _;

    use super::TAR_METADATA_ALLOWANCE_BYTES;

    fn raw_ustar_header(name: &[u8], size: u64, entry_type: u8) -> [u8; 512] {
        let mut header = [0_u8; 512];
        header[..name.len()].copy_from_slice(name);
        header[100..108].copy_from_slice(b"0000644\0");
        header[108..116].copy_from_slice(b"0000000\0");
        header[116..124].copy_from_slice(b"0000000\0");
        let size = format!("{:011o}\0", size);
        header[124..136].copy_from_slice(size.as_bytes());
        header[136..148].copy_from_slice(b"00000000000\0");
        header[148..156].copy_from_slice(b"        ");
        header[156] = entry_type;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        let checksum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        let checksum = format!("{checksum:06o}\0 ");
        header[148..156].copy_from_slice(checksum.as_bytes());
        header
    }

    fn gzip(tar_bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(tar_bytes).unwrap();
        encoder.finish().unwrap()
    }

    /// Tiny gzip whose ustar header claims 0 bytes for `path` while a PAX
    /// local extension declares `pax_size` bytes.
    pub(crate) fn raw_pax_size_tarball(path: &[u8], pax_size: u64) -> Vec<u8> {
        let body = format!(" size={pax_size}\n");
        let mut length = body.len() + 1;
        loop {
            let record = format!("{length}{body}");
            if record.len() == length {
                break;
            }
            length = record.len();
        }
        let record = format!("{length}{body}");
        let pax_header = raw_ustar_header(b"PaxHeaders.X/entry", record.len() as u64, b'x');
        let file_header = raw_ustar_header(path, 0, b'0');
        let mut tar_bytes = Vec::new();
        tar_bytes.extend_from_slice(&pax_header);
        tar_bytes.extend_from_slice(record.as_bytes());
        let pad = (512 - record.len() % 512) % 512;
        tar_bytes.extend(std::iter::repeat_n(0, pad));
        tar_bytes.extend_from_slice(&file_header);
        tar_bytes.extend(std::iter::repeat_n(0, 1024));
        gzip(&tar_bytes)
    }

    /// Discriminating fixture for the extract-side pre-check: the PAX
    /// extension declares `pax_size` (above the caller's cap) while the raw
    /// ustar header claims 0, and the archive carries only `body_len` actual
    /// body bytes followed by a truncated `tail`-byte end region. At the head,
    /// `read_entry_bounded` refuses on `declared > remaining` before any read.
    /// The pre-#218 extractor accepted the ENTRY (it read and charged only the
    /// few body bytes) but then failed the archive with a generic skip-EOF
    /// I/O error, NOT the oversized variant — the error-VARIANT assertion in
    /// the tests is the discriminator, and the truncation is load-bearing: a
    /// complete end region would let the old extractor charge the full
    /// declared size and reject with the same variant, silencing the pin. Do
    /// not "complete" the tail.
    pub(crate) fn raw_pax_size_tarball_truncated_body(
        path: &[u8],
        pax_size: u64,
        body_len: usize,
        tail: usize,
    ) -> Vec<u8> {
        let record_body = format!(" size={pax_size}\n");
        let mut length = record_body.len() + 1;
        loop {
            let record = format!("{length}{record_body}");
            if record.len() == length {
                break;
            }
            length = record.len();
        }
        let record = format!("{length}{record_body}");
        let pax_header = raw_ustar_header(b"PaxHeaders.X/entry", record.len() as u64, b'x');
        let file_header = raw_ustar_header(path, 0, b'0');
        let mut tar_bytes = Vec::new();
        tar_bytes.extend_from_slice(&pax_header);
        tar_bytes.extend_from_slice(record.as_bytes());
        let pad = (512 - record.len() % 512) % 512;
        tar_bytes.extend(std::iter::repeat_n(0, pad));
        tar_bytes.extend_from_slice(&file_header);
        tar_bytes.extend(std::iter::repeat_n(b'A', body_len));
        tar_bytes.extend(std::iter::repeat_n(0, tail));
        gzip(&tar_bytes)
    }

    /// A gzip archive carrying `count` zero-length entries under `root/`
    /// plus a minimal `root/SKILL.md` with valid frontmatter, so a scan
    /// succeeds structurally. The decompressed stream carries `count` × 512
    /// bytes of pure header metadata: for `count` above 2048 that exceeds the
    /// 1 MiB base allowance, which is what makes the allowance-scaling pin
    /// discriminating (the unwired allowance rejected it; the wired one
    /// passes).
    pub(crate) fn many_entry_tarball(root: &[u8], count: usize) -> Vec<u8> {
        let root_str = String::from_utf8_lossy(root).into_owned();
        let mut tar_bytes = Vec::with_capacity((count + 2) * 512 + 1024);
        for index in 0..count {
            let name = format!("{root_str}/entry-{index:05}");
            tar_bytes.extend_from_slice(&raw_ustar_header(name.as_bytes(), 0, b'0'));
        }
        let skill_md_name = format!("{root_str}/SKILL.md");
        let skill_md = "---\nname: demo\ndescription: fixture\n---\n";
        tar_bytes.extend_from_slice(&raw_ustar_header(
            skill_md_name.as_bytes(),
            skill_md.len() as u64,
            b'0',
        ));
        tar_bytes.extend_from_slice(skill_md.as_bytes());
        let pad = (512 - skill_md.len() % 512) % 512;
        tar_bytes.extend(std::iter::repeat_n(0, pad));
        tar_bytes.extend(std::iter::repeat_n(0, 1024));
        gzip(&tar_bytes)
    }

    /// A gzip archive with a minimal `root/SKILL.md` plus archive-shipped
    /// `root/.trusted` and `root/.installed-from` markers: extraction must
    /// skip both reserved marker names so an archive cannot ship trust or
    /// provenance state.
    pub(crate) fn reserved_markers_tarball(root: &[u8]) -> Vec<u8> {
        let root_str = String::from_utf8_lossy(root).into_owned();
        let mut tar_bytes = Vec::new();
        let skill_md_name = format!("{root_str}/SKILL.md");
        let skill_md = "---\nname: demo\ndescription: fixture\n---\n";
        tar_bytes.extend_from_slice(&raw_ustar_header(
            skill_md_name.as_bytes(),
            skill_md.len() as u64,
            b'0',
        ));
        tar_bytes.extend_from_slice(skill_md.as_bytes());
        let pad = (512 - skill_md.len() % 512) % 512;
        tar_bytes.extend(std::iter::repeat_n(0, pad));
        let trusted_name = format!("{root_str}/.trusted");
        let installed_name = format!("{root_str}/.installed-from");
        for (name, body) in [
            (trusted_name.as_str(), b"forged00".as_slice()),
            (installed_name.as_str(), br#"{"spec":"forged"}"#.as_slice()),
        ] {
            tar_bytes.extend_from_slice(&raw_ustar_header(
                name.as_bytes(),
                body.len() as u64,
                b'0',
            ));
            tar_bytes.extend_from_slice(body);
            let pad = (512 - body.len() % 512) % 512;
            tar_bytes.extend(std::iter::repeat_n(0, pad));
        }
        tar_bytes.extend(std::iter::repeat_n(0, 1024));
        gzip(&tar_bytes)
    }

    /// Tiny gzip carrying a PAX local-extension (`x`) or GNU long-name (`L`)
    /// header that declares a 1 GiB payload, backed by zero bytes larger than
    /// the metadata allowance. `tar` consumes such extension payloads inside
    /// `entries()` before yielding an entry, so only the decompressed-stream
    /// cap can refuse them.
    pub(crate) fn raw_oversized_extension_tarball(entry_type: u8, path: &[u8]) -> Vec<u8> {
        const DECLARED_SIZE: u64 = 1024 * 1024 * 1024;
        let payload_len = TAR_METADATA_ALLOWANCE_BYTES as usize + 64 * 1024;
        let header = raw_ustar_header(b"PaxHeaders.X/entry", DECLARED_SIZE, entry_type);
        let mut tar_bytes = Vec::with_capacity(512 + payload_len + 1536);
        tar_bytes.extend_from_slice(&header);
        tar_bytes.resize(512 + payload_len, 0);
        let pad = (512 - payload_len % 512) % 512;
        tar_bytes.resize(tar_bytes.len() + pad, 0);
        tar_bytes.extend_from_slice(&raw_ustar_header(path, 0, b'0'));
        tar_bytes.extend(std::iter::repeat_n(0, 1024));
        gzip(&tar_bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::test_fixtures::{
        many_entry_tarball, raw_oversized_extension_tarball, raw_pax_size_tarball,
        raw_pax_size_tarball_truncated_body, reserved_markers_tarball,
    };
    use super::*;

    fn skill_tarball(entries: &[(&str, &[u8])], link: Option<(&str, &str)>) -> Vec<u8> {
        let encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        let mut builder = tar::Builder::new(encoder);
        for (path, body) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(body.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, *body).unwrap();
        }
        if let Some((link_path, target)) = link {
            let mut link_header = tar::Header::new_gnu();
            link_header.set_entry_type(tar::EntryType::Symlink);
            link_header.set_size(0);
            link_header.set_mode(0o777);
            link_header.set_cksum();
            builder
                .append_link(&mut link_header, link_path, target)
                .unwrap();
        }
        let encoder = builder.into_inner().unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn parse_github_source() {
        let s = InstallSource::parse("github:Hmbown/test-skill").unwrap();
        assert_eq!(
            s,
            InstallSource::GitHubRepo("Hmbown/test-skill".to_string())
        );
    }

    #[test]
    fn parse_github_source_rejects_missing_repo() {
        let err = InstallSource::parse("github:Hmbown").unwrap_err();
        assert!(err.to_string().contains("github source must"), "got: {err}");
    }

    #[test]
    fn parse_github_source_rejects_extra_slashes() {
        let err = InstallSource::parse("github:Hmbown/repo/extra").unwrap_err();
        assert!(err.to_string().contains("github source must"), "got: {err}");
    }

    #[test]
    fn parse_direct_url_source() {
        let s = InstallSource::parse("https://example.com/skill.tar.gz").unwrap();
        assert_eq!(
            s,
            InstallSource::DirectUrl("https://example.com/skill.tar.gz".to_string())
        );
        let s = InstallSource::parse("http://example.com/skill.tar.gz").unwrap();
        assert_eq!(
            s,
            InstallSource::DirectUrl("http://example.com/skill.tar.gz".to_string())
        );
    }

    #[test]
    fn parse_github_browser_url_routes_to_github_repo() {
        // Regression for #269: `https://github.com/<owner>/<repo>` was being
        // parsed as a DirectUrl, so the installer downloaded the HTML repo
        // page and tried to gzip-decode HTML ("invalid gzip header").
        for spec in [
            "https://github.com/obra/superpowers",
            "https://github.com/obra/superpowers/",
            "https://github.com/obra/superpowers.git",
            "https://github.com/obra/superpowers.git/",
            "https://www.github.com/obra/superpowers",
            "http://github.com/obra/superpowers",
            "  https://github.com/obra/superpowers  ",
        ] {
            let parsed = InstallSource::parse(spec)
                .unwrap_or_else(|err| panic!("parse({spec}) failed: {err}"));
            assert_eq!(
                parsed,
                InstallSource::GitHubRepo("obra/superpowers".to_string()),
                "spec {spec} must route to GitHubRepo",
            );
        }
    }

    #[test]
    fn parse_github_archive_url_stays_direct() {
        // URLs that point at a specific subresource (archive tarball, blob,
        // tree) are real direct URLs — the user picked that exact path.
        for spec in [
            "https://github.com/obra/superpowers/archive/refs/heads/main.tar.gz",
            "https://github.com/obra/superpowers/blob/main/README.md",
            "https://github.com/obra/superpowers/tree/main",
        ] {
            let parsed = InstallSource::parse(spec).unwrap();
            assert!(
                matches!(parsed, InstallSource::DirectUrl(_)),
                "spec {spec} must stay DirectUrl, got {parsed:?}",
            );
        }
    }

    #[test]
    fn parse_registry_source() {
        let s = InstallSource::parse("my-skill").unwrap();
        assert_eq!(s, InstallSource::Registry("my-skill".to_string()));
    }

    #[test]
    fn parse_rejects_empty() {
        assert!(InstallSource::parse("").is_err());
        assert!(InstallSource::parse("   ").is_err());
    }

    #[test]
    fn is_safe_path_rejects_traversal() {
        assert!(!is_safe_path(Path::new("../etc/passwd")));
        assert!(!is_safe_path(Path::new("foo/../bar")));
        assert!(!is_safe_path(Path::new("/etc/passwd")));
        assert!(is_safe_path(Path::new("foo/bar/baz")));
        assert!(is_safe_path(Path::new("SKILL.md")));
    }

    #[test]
    fn entry_type_is_link_accepts_only_link_entries() {
        assert!(entry_type_is_link(tar::EntryType::Symlink));
        assert!(entry_type_is_link(tar::EntryType::Link));
        // The judgment is an exact match on the two link flavors; pin every
        // other named variant so a future tar-crate reclassification cannot
        // silently widen it. GNULongLink in particular is a metadata header
        // ("long link name"), not a link entry.
        for other in [
            tar::EntryType::Regular,
            tar::EntryType::Directory,
            tar::EntryType::Char,
            tar::EntryType::Block,
            tar::EntryType::Fifo,
            tar::EntryType::Continuous,
            tar::EntryType::GNULongName,
            tar::EntryType::GNULongLink,
            tar::EntryType::GNUSparse,
            tar::EntryType::XHeader,
            tar::EntryType::XGlobalHeader,
        ] {
            assert!(!entry_type_is_link(other), "{other:?} must not be a link");
        }
    }

    #[test]
    fn raw_pax_size_override_is_rejected_against_the_cap() {
        let bytes = raw_pax_size_tarball(b"repo-main/SKILL.md", 10 * 1024 * 1024 * 1024);
        let err = scan_tarball(&bytes, 512).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<InstallError>(),
                Some(InstallError::OversizedTarball { .. })
            ),
            "a PAX size override must be caught by the scan cap, got: {err:#}"
        );
        let scan = TarballScan {
            skill_name: "demo".to_string(),
            prefix: "repo-main".to_string(),
            skill_root: String::new(),
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("stage");
        let err = extract_into(&scan, &bytes, &dest, 512).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<InstallError>(),
                Some(InstallError::OversizedTarball { .. })
            ),
            "extraction must also reject the PAX size override, got: {err:#}"
        );
    }

    #[test]
    fn scan_passes_a_header_heavy_archive_within_the_entry_scaled_allowance() {
        // 2500 zero-length entries put ~1.22 MiB of pure header metadata on
        // the decompressed stream — above the fixed 1 MiB base allowance, so
        // the round-1 unwired allowance rejected this archive. The per-entry
        // allowance (wired to the reader this round) scales past it, and the
        // archive must scan cleanly; the entry ceiling stays far away at
        // 2500 < 4096.
        let bytes = many_entry_tarball(b"repo-main", 2500);
        scan_tarball(&bytes, 64 * 1024)
            .expect("a header-heavy archive within the entry-scaled allowance must scan");
    }

    #[test]
    fn scan_rejects_an_archive_past_the_tarball_entry_ceiling() {
        // 5000 entries push the allowance past
        // `MAX_TARBALL_METADATA_ALLOWANCE` (4096 x 2048): header-only
        // archives cost ~512 stream bytes per entry against the allowance,
        // so an unbounded entry count would grow it without limit.
        let bytes = many_entry_tarball(b"repo-main", 5000);
        let err = scan_tarball(&bytes, 64 * 1024).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<InstallError>(),
                Some(InstallError::OversizedTarball { .. })
            ),
            "an archive past the entry ceiling must refuse as oversized, got: {err:#}"
        );
        assert!(
            format!("{err:#}").contains("4096 entry limit"),
            "entry-ceiling refusal must name the entry limit, got: {err:#}"
        );
    }

    #[test]
    fn extract_skips_an_archive_shipped_trust_marker() {
        // Archive-shipped reserved markers (`.trusted`, `.installed-from`) must
        // never be materialized: `.trusted` would look like a trust receipt
        // and `.installed-from` would forge provenance. Other dot files are
        // still extracted (covered separately).
        let bytes = reserved_markers_tarball(b"repo-main");
        let scan = scan_tarball(&bytes, 4096).expect("fixture must scan");
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("stage");
        extract_into(&scan, &bytes, &dest, 4096).expect("extraction must succeed");
        assert!(
            dest.join("SKILL.md").exists(),
            "SKILL.md must still be staged"
        );
        assert!(
            !dest.join(".trusted").exists(),
            "an archive-shipped .trusted marker must never reach the staged tree"
        );
        assert!(
            !dest.join(".installed-from").exists(),
            "an archive-shipped .installed-from marker must never reach the staged tree"
        );
    }

    #[test]
    fn extract_stages_benign_dot_files() {
        // Regression pin against over-skipping: only reserved markers are
        // skipped, so benign dot-named files are extracted as before.
        let skill_md = b"---\nname: demo\ndescription: fixture\n---\n";
        let bytes = skill_tarball(
            &[
                ("repo-main/SKILL.md", skill_md),
                ("repo-main/.gitignore", b"target/\n"),
                ("repo-main/.env.example", b"KEY=value\n"),
                ("repo-main/.assets/logo.txt", b"asset\n"),
            ],
            None,
        );
        let scan = scan_tarball(&bytes, 4096).expect("fixture must scan");
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("stage");
        extract_into(&scan, &bytes, &dest, 4096).expect("extraction must succeed");
        assert_eq!(
            std::fs::read(dest.join(".gitignore")).expect(".gitignore must be staged"),
            b"target/\n"
        );
        assert_eq!(
            std::fs::read(dest.join(".env.example")).expect(".env.example must be staged"),
            b"KEY=value\n"
        );
        assert_eq!(
            std::fs::read(dest.join(".assets/logo.txt")).expect(".assets file must be staged"),
            b"asset\n"
        );
    }

    #[test]
    fn extract_rejects_a_dot_named_symlink_inside_the_selected_root() {
        // Link rejection runs before the reserved-marker skip, so a dot-named
        // link cannot silently evade rejection.
        let skill_md = b"---\nname: demo\ndescription: fixture\n---\n";
        let bytes = skill_tarball(
            &[("repo-main/SKILL.md", skill_md)],
            Some(("repo-main/.hidden-link", "/etc/passwd")),
        );
        let scan = TarballScan {
            skill_name: "demo".to_string(),
            prefix: "repo-main".to_string(),
            skill_root: String::new(),
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("stage");
        let err = extract_into(&scan, &bytes, &dest, 4096).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<InstallError>(),
                Some(InstallError::SymlinkRejected)
            ),
            "a dot-named symlink inside the subtree must be rejected as a link, got: {err:#}"
        );
    }

    #[test]
    fn reserved_install_marker_matches_only_reserved_names() {
        for marker in [INSTALLED_FROM_MARKER, TRUSTED_MARKER] {
            assert!(is_reserved_install_marker(Path::new(marker)));
            assert!(is_reserved_install_marker(Path::new(&format!(
                "nested/{marker}"
            ))));
        }
        for benign in [
            ".gitignore",
            ".env.example",
            ".assets/logo.txt",
            ".claude-plugin/plugin.json",
            "SKILL.md",
        ] {
            assert!(
                !is_reserved_install_marker(Path::new(benign)),
                "{benign} must not be treated as a reserved marker"
            );
        }
    }

    #[test]
    fn skills_extract_rejects_a_pax_size_override_even_when_the_actual_body_fits() {
        // Skills-side pin for the extract pre-check (the plugin side carries
        // its own): the declared size is refused before any read, so the
        // read-then-charge extractor this replaced — which accepted the entry
        // and then failed the archive with a generic skip-EOF I/O error —
        // cannot satisfy the variant assertion.
        let bytes = raw_pax_size_tarball_truncated_body(b"repo-main/SKILL.md", 600, 8, 16);
        let scan = TarballScan {
            skill_name: "demo".to_string(),
            prefix: "repo-main".to_string(),
            skill_root: String::new(),
        };
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("stage");
        let err = extract_into(&scan, &bytes, &dest, 512).unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<InstallError>(),
                Some(InstallError::OversizedTarball { .. })
            ),
            "a declared size above the remaining budget must refuse before reading: {err:#}"
        );
    }

    #[test]
    fn extension_metadata_over_budget_is_rejected_without_unbounded_allocation() {
        let scan = TarballScan {
            skill_name: "demo".to_string(),
            prefix: "repo-main".to_string(),
            skill_root: String::new(),
        };
        for entry_type in *b"xL" {
            let bytes = raw_oversized_extension_tarball(entry_type, b"repo-main/SKILL.md");
            assert!(
                bytes.len() < 64 * 1024,
                "extension bomb fixture must stay tiny when compressed (got {} bytes)",
                bytes.len()
            );
            let err = scan_tarball(&bytes, 512).unwrap_err();
            assert!(
                matches!(
                    err.downcast_ref::<InstallError>(),
                    Some(InstallError::OversizedTarball { .. })
                ),
                "extension type {} must trip the decompressed-stream cap in scan, got: {err:#}",
                entry_type as char
            );
            let tmp = tempfile::tempdir().expect("tempdir");
            let err = extract_into(&scan, &bytes, &tmp.path().join("stage"), 512).unwrap_err();
            assert!(
                matches!(
                    err.downcast_ref::<InstallError>(),
                    Some(InstallError::OversizedTarball { .. })
                ),
                "extension type {} must trip the decompressed-stream cap in extract, got: {err:#}",
                entry_type as char
            );
        }
    }

    #[test]
    fn add_entry_size_rejects_entries_past_the_cap() {
        assert_eq!(add_entry_size(0, 4, 5).unwrap(), 4);
        // Exactly at the cap is still allowed (the check is `>`, not `>=`).
        assert_eq!(add_entry_size(4, 1, 5).unwrap(), 5);
        // One byte past the cap rejects with the oversized error.
        let err = add_entry_size(5, 1, 5).unwrap_err();
        assert!(matches!(err, InstallError::OversizedTarball { limit: 5 }));
        // Overflow rejects even when saturation would otherwise stay at the cap.
        let err = add_entry_size(u64::MAX, 1, u64::MAX).unwrap_err();
        assert!(matches!(
            err,
            InstallError::OversizedTarball { limit: u64::MAX }
        ));
    }

    #[test]
    fn parse_frontmatter_extracts_name() {
        let body = b"---\nname: hello\ndescription: greeter\n---\nbody\n";
        assert_eq!(parse_frontmatter_name(body).unwrap(), "hello");
    }

    #[test]
    fn parse_frontmatter_missing_name_fails() {
        let body = b"---\ndescription: x\n---\n";
        let err = parse_frontmatter_name(body).unwrap_err();
        assert!(format!("{err}").contains("name"));
    }

    #[test]
    fn parse_frontmatter_missing_description_fails() {
        let body = b"---\nname: x\n---\n";
        let err = parse_frontmatter_name(body).unwrap_err();
        assert!(format!("{err}").contains("description"));
    }

    #[test]
    fn parse_frontmatter_rejects_unsafe_name() {
        let body = b"---\nname: ../evil\ndescription: x\n---\n";
        assert!(parse_frontmatter_name(body).is_err());

        let body = b"---\nname: a name with spaces\ndescription: x\n---\n";
        assert!(parse_frontmatter_name(body).is_err());

        let body = b"---\nname: tab\tname\ndescription: x\n---\n";
        assert!(parse_frontmatter_name(body).is_err());
    }

    #[test]
    fn parse_frontmatter_requires_opening_fence() {
        let body = b"name: hello\ndescription: x\n";
        assert!(parse_frontmatter_name(body).is_err());
    }

    #[test]
    fn update_refuses_to_replace_a_directory_without_an_install_marker() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dest = tmp.path().join("hand-authored");
        std::fs::create_dir_all(&dest).expect("dest");
        std::fs::write(dest.join("SKILL.md"), "---\nname: hand-authored\n---\n").expect("skill md");
        assert!(!dest.join(INSTALLED_FROM_MARKER).exists());
        let err = reject_unmarked_update(&dest, "hand-authored").unwrap_err();
        assert!(matches!(err, InstallError::NotInstalledHere(name) if name == "hand-authored"));
        assert!(dest.join("SKILL.md").exists(), "unmarked tree must survive");
    }

    #[test]
    fn user_skill_names_must_be_single_safe_segments() {
        for bad in [
            "",
            "../evil",
            "/tmp/evil",
            "two words",
            "two\twords",
            "evil/name",
            "evil\\name",
            ".",
            "..",
            " leading",
            "trailing ",
        ] {
            assert!(
                validate_skill_name_segment(bad).is_err(),
                "expected {bad:?} to be rejected"
            );
        }
        assert_eq!(
            validate_skill_name_segment("safe-name_1").unwrap(),
            "safe-name_1"
        );
    }

    #[test]
    fn uninstall_and_trust_reject_unsafe_skill_names_before_path_join() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let skills_dir = tmp.path().join("skills");
        std::fs::create_dir_all(&skills_dir).expect("skills dir");

        for bad in [
            "../evil",
            "/tmp/evil",
            "evil/name",
            "evil\\name",
            "two words",
        ] {
            assert!(uninstall(bad, &skills_dir).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_rejects_symlink_target_escaping_skills_dir() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let skills_dir = tmp.path().join("skills");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&skills_dir).expect("skills dir");
        std::fs::create_dir_all(&outside).expect("outside dir");
        std::fs::write(outside.join(INSTALLED_FROM_MARKER), "{}").expect("marker");
        std::os::unix::fs::symlink(&outside, skills_dir.join("linked")).expect("symlink");

        let err = uninstall("linked", &skills_dir).unwrap_err();
        assert!(err.to_string().contains("escapes skills directory"));
        assert!(outside.exists());
    }

    #[test]
    fn strip_prefix_handles_all_cases() {
        assert_eq!(strip_prefix("foo/bar", "foo"), "bar");
        assert_eq!(strip_prefix("foo", "foo"), "");
        assert_eq!(strip_prefix("baz/bar", "foo"), "baz/bar");
        assert_eq!(strip_prefix("foo/bar", ""), "foo/bar");
    }

    #[test]
    fn source_spec_string_roundtrips() {
        assert_eq!(
            source_spec_string(&InstallSource::GitHubRepo("a/b".into())),
            "github:a/b"
        );
        assert_eq!(
            source_spec_string(&InstallSource::DirectUrl("https://x".into())),
            "https://x"
        );
        assert_eq!(
            source_spec_string(&InstallSource::Registry("x".into())),
            "x"
        );
    }

    #[tokio::test]
    async fn download_cap_bounds_receipt_not_just_the_final_buffer() {
        // Review 5916462145: the cap must hold DURING receipt — an
        // oversized body must abort mid-read instead of buffering whole.
        // download_with_cap applies the *4 compression allowance itself;
        // size the fixture against the compressed cap it will compare.
        let max_size: u64 = 4096;
        let compressed_cap: u64 = max_size * 4; // 16 KiB

        // Listener serving two shapes. Shape 2 keeps streaming 16 KiB chunks
        // until its write fails or a bound far above any kernel socket
        // buffer is reached, and reports (write_failed, delivered). Under
        // the bounded reader the client stops reading at the cap and drops
        // the connection, so the server's writes fill the socket buffer and
        // then fail on the reset — a mid-flight write failure with only a
        // fraction delivered. A post-buffer reader (the pre-fix shape)
        // consumes every byte, so the write never fails and the bound is
        // reached. The 32 MiB bound exceeds every default loopback buffer
        // ceiling (Linux tcp_rmem/wmem autotune maxes are a few MiB), so
        // the outcome does not depend on platform buffer sizing.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            // Shape 1: declares an oversize Content-Length up front.
            let (mut sock, _) = listener.accept().await.expect("accept 1");
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let body = vec![b'a'; (compressed_cap + 1024) as usize]; // 17 KiB > cap
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            use tokio::io::AsyncWriteExt;
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&body).await;

            // Shape 2: no Content-Length (streamed); keeps writing past the
            // cap and tolerates the client hanging up mid-flight.
            let (mut sock, _) = listener.accept().await.expect("accept 2");
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let head = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{}", "");
            let _ = sock.write_all(head.as_bytes()).await;
            let chunk = vec![b'b'; 16 * 1024];
            let chunk_bound = 2048; // 32 MiB ≫ any loopback kernel buffer
            let mut delivered = 0usize;
            let mut write_failed = false;
            for _ in 0..chunk_bound {
                if sock.write_all(&chunk).await.is_err() {
                    write_failed = true; // the client's cap aborted the read
                    break;
                }
                delivered += 1;
            }
            (write_failed, delivered)
        });

        // Shape 1: the declared oversize is refused before any body byte.
        let error = match download_with_cap(&format!("http://{addr}/declared"), max_size).await {
            Err(error) => error,
            Ok(attempt) => panic!("a declared oversize must be refused, got {attempt:?}"),
        };
        assert!(
            error.to_string().contains("declares"),
            "declared-size refusal: {error:#}"
        );

        // Shape 2: a streamed oversize aborts at the cap, not after — the
        // client must stop reading and drop the connection while the server
        // is still writing, which surfaces as the server's write failing
        // with only a fraction of the bound delivered (a post-buffer revert
        // consumes everything, so the write never fails).
        let error = match download_with_cap(&format!("http://{addr}/streamed"), max_size).await {
            Err(error) => error,
            Ok(_) => panic!("a streamed oversize must abort at the cap"),
        };
        assert!(
            error.to_string().contains("exceeds compressed size cap"),
            "receipt-bound refusal: {error:#}"
        );
        let (write_failed, delivered) = server.await.expect("server task");
        assert!(
            write_failed,
            "the client must abort the read and drop the connection at the cap; the server wrote \
             all {delivered} bounded chunks without a write failure, which means the whole body \
             was buffered"
        );
        assert!(
            delivered < 2048,
            "the write must fail before the 32 MiB bound; delivered {delivered}/2048 chunks"
        );
    }

    #[tokio::test]
    async fn registry_index_read_is_capped_during_receipt() {
        // The registry index rides the same during-receipt cap as the
        // download sites. Shape 1 kills a revert that drops the routing
        // entirely (the declared oversize must be refused before any body
        // byte); shape 2 kills a fetch_registry-local buffer-then-post-check
        // (the streamed oversize must abort the read mid-flight). A minimal
        // under-cap document still parses, pinning the happy path.
        assert_eq!(REGISTRY_INDEX_MAX_BYTES, 16 * 1024 * 1024);
        let policy = NetworkPolicy {
            default: Decision::Allow.into(),
            allow: vec!["127.0.0.1".to_string()],
            ..NetworkPolicy::default()
        };

        // Shape 1: declares an oversize Content-Length up front.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept 1");
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                REGISTRY_INDEX_MAX_BYTES + 1024
            );
            use tokio::io::AsyncWriteExt;
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(&vec![b'a'; 1024]).await;
        });
        let url = format!("http://{addr}/declared.json");
        let error = match fetch_registry(&policy, &url).await {
            Err(error) => error,
            Ok(result) => panic!("a declared oversize must be refused, got {result:?}"),
        };
        // `{:#}` renders the whole anyhow chain — the cap message is the
        // source under the read context.
        assert!(
            format!("{error:#}").contains("declares"),
            "declared-size refusal: {error:#}"
        );
        server.await.expect("server task");

        // Shape 2: no Content-Length; keeps streaming past the cap and
        // tolerates the client hanging up mid-flight (same kernel-buffer
        // independence argument as the download receipt test).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 2");
        let addr = listener.local_addr().expect("addr 2");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept 2");
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let head = "HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n".to_string();
            use tokio::io::AsyncWriteExt;
            let _ = sock.write_all(head.as_bytes()).await;
            let chunk = vec![b'b'; 16 * 1024];
            let mut write_failed = false;
            for _ in 0..3072 {
                // 48 MiB ≫ the 16 MiB cap
                if sock.write_all(&chunk).await.is_err() {
                    write_failed = true; // the client's cap aborted the read
                    break;
                }
            }
            write_failed
        });
        let url = format!("http://{addr}/streamed.json");
        let error = match fetch_registry(&policy, &url).await {
            Err(error) => error,
            Ok(_) => panic!("a streamed oversize must abort at the cap"),
        };
        assert!(
            format!("{error:#}").contains("exceeds compressed size cap"),
            "receipt-bound refusal: {error:#}"
        );
        assert!(
            server.await.expect("server task 2"),
            "the client must abort the read at the cap instead of buffering the whole body"
        );

        // Positive path: a small valid index parses through the same
        // capped reader.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind 3");
        let addr = listener.local_addr().expect("addr 3");
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept 3");
            let mut buf = [0u8; 4096];
            let _ = tokio::io::AsyncReadExt::read(&mut sock, &mut buf).await;
            let body = br#"{"skills": {}}"#;
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            use tokio::io::AsyncWriteExt;
            let _ = sock.write_all(head.as_bytes()).await;
            let _ = sock.write_all(body).await;
        });
        let url = format!("http://{addr}/small.json");
        match fetch_registry(&policy, &url).await {
            Ok(RegistryFetchResult::Loaded(doc)) => {
                assert!(doc.skills.is_empty(), "minimal index parses to no skills");
            }
            Ok(other) => panic!("a small valid index must load, got {other:?}"),
            Err(error) => panic!("a small valid index must parse: {error:#}"),
        }
        server.await.expect("server task 3");
    }
}
