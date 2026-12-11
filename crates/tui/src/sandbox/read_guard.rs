//! Read deny-list (S1, #5568 follow-up).
//!
//! # What this is
//!
//! Every sandbox posture Codewhale ships — including `read-only` — grants the
//! sandboxed process read access to the entire filesystem
//! (`policy.rs::has_full_disk_read_access`). #5568 added the *plumbing* for an
//! opt-in deny-list (Seatbelt last-match-wins `deny file-read*` rules;
//! bubblewrap masks), but the list shipped empty, so in practice nothing was
//! denied. This module supplies (a) a curated default set covering the obvious
//! credential stores and (b) the in-process matcher that Codewhale's own
//! file-reading tools consult — those tools call `std::fs` directly inside the
//! harness process and are never wrapped by `sandbox-exec` or `bwrap` at all,
//! so the OS-level rules alone left the largest hole wide open.
//!
//! # What this is NOT
//!
//! **This is defense-in-depth, not a security boundary.** It raises the cost of
//! a confused or prompt-injected agent stumbling into `~/.ssh/id_ed25519`; it
//! does not contain a deliberate attacker. Specifically it does NOT stop:
//!
//! - **Hardlinks.** A hardlink is a second *name* for the same inode with no
//!   trace of the first. `foo` hardlinked to `~/.ssh/id_rsa` canonicalizes to
//!   `foo`, matches nothing, and is read. No path-based deny-list can fix this;
//!   only an inode-level or MAC-label check could.
//! - **Content already elsewhere.** A key copied into the workspace before the
//!   agent ran, or pasted into the conversation, is readable.
//! - **Indirect reads.** `ssh-agent`, `security find-generic-password`,
//!   `aws sts get-session-token`, a helper the user installed — a process that
//!   *hands over* a secret without the agent reading the file. On macOS
//!   `~/Library/Keychains` is denied but the keychain *daemon* is not.
//! - **`danger-full-access`.** That posture bypasses the OS wrapper entirely
//!   (`should_sandbox() == false`). The in-process tool checks still apply, but
//!   a shell command does not.
//! - **Anything on the network side.** A denied read does not stop exfiltration
//!   of what *was* read.
//! - **Reads by MCP servers and other child processes** that Codewhale did not
//!   itself wrap.
//!
//! Treat it as a seatbelt, and keep the real controls (least-privilege
//! credentials, short-lived tokens, approval prompts) doing the real work.
//!
//! # Matching rules
//!
//! - **Deny wins.** A path matching any deny rule is refused; there is no allow
//!   rule that can override one. Exemptions (`sandbox_read_denylist_exempt`)
//!   subtract from the *built-in defaults* only, before matching — a path the
//!   user explicitly listed in `sandbox_denied_read_paths` can never be
//!   exempted back open.
//! - **Symlinks.** Both the literal path and its `canonicalize()`d target are
//!   tested, so a symlink pointing into `~/.ssh` is denied by its target even
//!   though its own name is innocuous. The *rules* are resolved the same way
//!   when they are built: a rule spelled `/etc/ssh` also denies
//!   `/private/etc/ssh` on macOS, where `/etc` is itself a symlink, and a rule
//!   written against a `/var/...` directory fires for the `/private/var/...`
//!   spelling that `canonicalize` and `current_dir` hand back. Without that,
//!   the resolved candidate never matched a literal rule, which is exactly the
//!   shape hosted macOS CI runs in (`$TMPDIR` under `/var/folders`).
//!   Exemptions are matched the same way, so exempting `/private/etc/sudoers`
//!   — the spelling a denial message may name — reopens the `/etc/sudoers`
//!   rule it resolves from. Rules are resolved when the list is built
//!   (startup and config reload); a symlink retargeted afterwards is seen
//!   through the literal candidate only until the list is rebuilt, which is
//!   within the defense-in-depth posture above.
//! - **`..` and relative paths.** Two candidates are tested. The literal one is
//!   lexically normalized (`.`/`..` folded without touching the disk), which
//!   catches traversal into a denied tree even when nothing on the path exists
//!   yet. The resolved one keeps `..` components raw and lets the OS apply
//!   them *after* resolving each symlink component — the secure order — because
//!   with `pub/link -> denied/sub`, the path `pub/link/../secret` really reads
//!   `denied/secret`; folding `..` first would hide that. When the path does
//!   not exist, the deepest existing ancestor is canonicalized (with the same
//!   raw order) and the remainder re-appended.
//! - **Case.** On macOS and Windows — where the default filesystem is
//!   case-insensitive — comparison is case-folded, so `~/.SSH/ID_RSA` is denied.
//!   On Linux comparison is exact, matching the filesystem's own semantics.
//! - **Boundaries are component-wise.** `~/.awsome/notes.md` is not under
//!   `~/.aws`; a plain string `starts_with` would have said it was. Containment
//!   uses the shared exec-policy parser: an invalid deny comparison refuses the
//!   read — as its own refusal, not blamed on whichever rule happened to be
//!   consulted first — while an invalid exemption comparison does not subtract
//!   a rule.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use codewhale_execpolicy::sensitive_paths::{ParsedPath, parse_containment_path};

/// Why a read was refused, so callers can render one clear message.
///
/// A denial is always an explicit error. It is never rendered as an empty file,
/// a zero-length result, or a "not found" — a silent empty read teaches an agent
/// that the file is empty and invites it to try a dozen sibling paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadDenial {
    /// The path the caller asked for, as written.
    pub requested: PathBuf,
    /// The deny rule that matched.
    pub rule: DenyRule,
    /// True when the match was on the symlink target rather than the literal
    /// path — worth saying out loud, or the refusal looks arbitrary.
    pub via_symlink: bool,
}

impl ReadDenial {
    /// One-line, non-leaky refusal message.
    ///
    /// Names the *rule*, not the resolved secret path: telling the model that
    /// `notes.txt` really points at `/Users/x/.ssh/id_ed25519` hands it the
    /// location it was looking for.
    #[must_use]
    pub fn message(&self, tool: &str) -> String {
        let via = if self.via_symlink {
            " (reached through a symlink)"
        } else {
            ""
        };
        if matches!(self.rule, DenyRule::Unverifiable) {
            // The comparison could not be made at all. No configured rule
            // matched, so the exempt advice below would send the user to
            // relax a rule that never fired; the honest answer is to re-spell
            // the path in its ordinary form.
            return format!(
                "{tool} refused to read {}{via}: the path spelling is ambiguous or \
                 unsupported on this platform, and the sandbox read deny-list \
                 treats a comparison it cannot represent as a denial rather \
                 than guess. Read the path in its ordinary absolute form.",
                self.requested.display(),
            );
        }
        format!(
            "{tool} refused to read {}{via}: the sandbox read deny-list blocks {}. \
             This path is treated as a credential store. If it is genuinely needed, \
             add it to `sandbox_read_denylist_exempt` in your Codewhale config.",
            self.requested.display(),
            self.rule.describe(),
        )
    }
}

/// A single deny rule. Kept as an enum rather than a bare path so the refusal
/// message can name the rule ("SSH keys") instead of echoing a secret path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DenyRule {
    /// Everything at or below a directory (or a single file at that path).
    Subtree {
        /// Normalized absolute path, as configured.
        path: PathBuf,
        /// `path` with symlinks resolved, kept only when it differs. A read is
        /// matched against both spellings: the literal one catches
        /// `/etc/sudoers` as written, this one catches `/private/etc/sudoers`
        /// — the same file, reached by the name the OS actually uses. Kept
        /// only when the comparison can represent it (see `parsed_resolved`).
        resolved: Option<PathBuf>,
        /// The parsed literal spelling, cached at build time. `check` compares
        /// parsed forms instead of re-parsing both sides of every
        /// (candidate × rule × spelling) pair — with the default rule set that
        /// loop re-parsed paths ~90 times per read. The parse is pure, so a
        /// spelling that parses here parses identically later. Boxed to keep
        /// `ReadDenial` (which embeds a rule) under clippy's
        /// `result_large_err` threshold; the Box is allocated once at build
        /// and comparisons stay allocation-free. `None` is a belt for callers
        /// that skipped config-time validation and keeps the fail-closed
        /// direction: an unrepresentable rule denies whatever it is consulted
        /// against.
        parsed: Option<Box<ParsedPath>>,
        /// The parsed `resolved` spelling, when kept. Dropped — instead of
        /// installed unrepresentable — when the filesystem changed between
        /// config-time validation and this build such that canonicalization
        /// now yields a spelling the comparison cannot represent (e.g. a
        /// volume remounted without a drive letter): a dropped spelling only
        /// narrows this one rule, while an installed one would fail closed
        /// into a process-wide deny.
        parsed_resolved: Option<Box<ParsedPath>>,
        /// Human label, e.g. "SSH keys (~/.ssh)".
        label: &'static str,
    },
    /// Any file whose *name* matches, anywhere on disk. Used for `.env`, which
    /// has no fixed location.
    FileName {
        /// Human label.
        label: &'static str,
    },
    /// The requested path could not be compared at all — its spelling is
    /// ambiguous or unsupported on this platform (a Windows device namespace,
    /// a drive-relative form). No configured rule matched; the read is
    /// refused because an unrepresentable comparison must not be read as a
    /// safe non-match. Carries no label: it is no rule's doing.
    Unverifiable,
}

impl DenyRule {
    /// A subtree rule that also remembers where its path really leads.
    fn subtree(path: PathBuf, label: &'static str) -> Self {
        let parsed = parse_containment_path(&path).ok().map(Box::new);
        let resolved = canonicalize_best_effort(&path);
        let resolved =
            (resolved != path && parse_containment_path(&resolved).is_ok()).then_some(resolved);
        let parsed_resolved = resolved
            .as_ref()
            .and_then(|r| parse_containment_path(r).ok().map(Box::new));
        DenyRule::Subtree {
            resolved,
            parsed,
            parsed_resolved,
            path,
            label,
        }
    }

    /// True when this rule, under either spelling, lies at or below one of
    /// `roots`. Exemptions subtract whole rules, so both spellings count; an
    /// exemption the comparison cannot represent subtracts nothing (the deny
    /// stays armed — fail closed).
    fn is_within_any(&self, roots: &[PathBuf]) -> bool {
        let DenyRule::Subtree {
            parsed,
            parsed_resolved,
            ..
        } = self
        else {
            return false;
        };
        roots.iter().any(|root| {
            let Ok(root_parsed) = parse_containment_path(root) else {
                return false;
            };
            parsed
                .as_deref()
                .is_some_and(|rule| root_parsed.contains(rule))
                || parsed_resolved
                    .as_deref()
                    .is_some_and(|real| root_parsed.contains(real))
        })
    }

    #[must_use]
    fn describe(&self) -> String {
        match self {
            DenyRule::Subtree { label, .. } => (*label).to_string(),
            DenyRule::FileName { label } => (*label).to_string(),
            DenyRule::Unverifiable => {
                "an ambiguous path spelling the sandbox cannot compare".to_string()
            }
        }
    }
}

/// The compiled deny-list.
#[derive(Debug, Clone, Default)]
pub struct ReadDenylist {
    subtrees: Vec<DenyRule>,
    deny_env_files: bool,
}

impl ReadDenylist {
    /// An empty deny-list: denies nothing. Used when the user turns defaults
    /// off and configures no paths of their own.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Build the effective deny-list.
    ///
    /// * `include_defaults` — apply the built-in credential-store set.
    /// * `extra` — user-configured `sandbox_denied_read_paths`; these are
    ///   absolute (or `~`-prefixed) paths and are never exemptable.
    /// * `exempt` — user-configured `sandbox_read_denylist_exempt`; subtracts
    ///   from the built-in defaults only.
    #[must_use]
    pub fn build(include_defaults: bool, extra: &[PathBuf], exempt: &[PathBuf]) -> Self {
        // Each exemption is kept in both spellings too, so exempting the path a
        // denial named (`/private/etc/sudoers` on macOS) reopens the rule it
        // resolved from (`/etc/sudoers`), and vice versa.
        let exempt_normalized: Vec<PathBuf> = exempt
            .iter()
            .cloned()
            .map(expand_home_prefix)
            .map(|p| normalize_lexically(&p))
            .flat_map(|p| {
                let resolved = canonicalize_best_effort(&p);
                let real = (resolved != p).then_some(resolved);
                std::iter::once(p).chain(real)
            })
            .collect();

        let mut subtrees = Vec::new();
        let mut deny_env_files = false;

        if include_defaults {
            // The `.env` rule has no fixed location, so its exemption is
            // name-shaped: any exempt entry whose FILE NAME is `.env` — bare
            // `.env`, `~/.env`, `some/project/.env` — disables the whole
            // filename rule. Comparing the raw string could never match: the
            // entries above were normalized to absolute paths.
            deny_env_files = !exempt_normalized.iter().any(|p| {
                p.file_name()
                    .is_some_and(|name| name == std::ffi::OsStr::new(".env"))
            });
            for (raw, label) in default_denied_subtrees() {
                let rule = DenyRule::subtree(normalize_lexically(&raw), label);
                if rule.is_within_any(&exempt_normalized) {
                    continue;
                }
                subtrees.push(rule);
            }
        }

        // User-listed denies are appended last and are NOT filtered by the
        // exempt list: deny wins over allow, without exception.
        for raw in extra {
            if let Some(path) = configured_deny_root(raw) {
                subtrees.push(DenyRule::subtree(
                    path,
                    "a path in `sandbox_denied_read_paths`",
                ));
            }
        }

        Self {
            subtrees,
            deny_env_files,
        }
    }

    /// True when nothing is denied — i.e. the posture really does grant read of
    /// every file on disk.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.subtrees.is_empty() && !self.deny_env_files
    }

    /// Every literal subtree path, for handing to the OS wrappers
    /// (`SandboxManager::set_denied_read_subpaths`). The filename rule (`.env`)
    /// has no fixed path and therefore cannot be expressed to Seatbelt or
    /// bubblewrap as a subpath — it is enforced in-process only, which is a
    /// real gap for shell commands and is documented as such.
    #[must_use]
    pub fn subtree_paths(&self) -> Vec<PathBuf> {
        self.subtrees
            .iter()
            .filter_map(|rule| match rule {
                DenyRule::Subtree { path, .. } => Some(path.clone()),
                DenyRule::FileName { .. } | DenyRule::Unverifiable => None,
            })
            .collect()
    }

    /// Check a path a tool is about to read.
    ///
    /// `requested` may be relative, may contain `..`, may be a symlink, and may
    /// not exist. Both the lexically normalized path and the canonicalized
    /// target are tested; either matching is a denial.
    pub fn check(&self, requested: &Path) -> Result<(), ReadDenial> {
        if self.is_empty() {
            return Ok(());
        }

        let literal = absolutize(requested);
        let resolved = canonicalize_best_effort(requested);
        let via_symlink = resolved != literal;
        // Parse each candidate once; the rules' parsed forms are cached at
        // build time, so the loop below compares parsed components instead of
        // re-parsing both sides of every (candidate × rule × spelling) pair.
        let literal_parsed = parse_containment_path(&literal).ok();
        let resolved_parsed = parse_containment_path(&resolved).ok();

        for (candidate, candidate_parsed) in
            [(&literal, &literal_parsed), (&resolved, &resolved_parsed)]
        {
            if self.deny_env_files && is_env_file(candidate) {
                return Err(ReadDenial {
                    requested: requested.to_path_buf(),
                    rule: DenyRule::FileName {
                        label: "environment files (`.env`, `.env.<name>`)",
                    },
                    via_symlink: via_symlink && candidate == &resolved,
                });
            }
            for rule in &self.subtrees {
                let DenyRule::Subtree {
                    parsed: rule_parsed,
                    parsed_resolved,
                    ..
                } = rule
                else {
                    continue;
                };
                let hit = match (candidate_parsed.as_ref(), rule_parsed.as_deref()) {
                    (Some(candidate), Some(rule)) => Some(
                        rule.contains(candidate)
                            || parsed_resolved
                                .as_deref()
                                .is_some_and(|real| real.contains(candidate)),
                    ),
                    // Fail closed, as before: a candidate or rule spelling the
                    // comparison cannot represent counts as a hit, never as a
                    // safe non-match. But the failure is not this rule's doing,
                    // so the denial does not blame it.
                    _ => None,
                };
                match hit {
                    Some(true) => {
                        return Err(ReadDenial {
                            requested: requested.to_path_buf(),
                            rule: rule.clone(),
                            via_symlink: via_symlink && candidate == &resolved,
                        });
                    }
                    Some(false) => {}
                    None => {
                        return Err(ReadDenial {
                            requested: requested.to_path_buf(),
                            rule: DenyRule::Unverifiable,
                            via_symlink: via_symlink && candidate == &resolved,
                        });
                    }
                }
            }
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Process-wide active deny-list
//
// Codewhale's file-reading tools (`read_file`, `read`, `read_media`, …) run
// in-process and are never wrapped by `sandbox-exec` or `bwrap`, so they have
// to consult the deny-list themselves. Threading config through every tool
// signature would touch dozens of call sites for one read; a process-global
// set once at startup keeps the blast radius to the tools that actually read
// files.
// ---------------------------------------------------------------------------

static ACTIVE: RwLock<Option<Arc<ReadDenylist>>> = RwLock::new(None);
static FALLBACK: OnceLock<Arc<ReadDenylist>> = OnceLock::new();

/// Install the deny-list resolved from user config. Called once during startup.
pub fn set_active(list: ReadDenylist) {
    if let Ok(mut slot) = ACTIVE.write() {
        *slot = Some(Arc::new(list));
    }
}

/// The deny-list in force for this process.
///
/// Falls back to the built-in defaults when startup has not installed one, so
/// a code path that runs before config load is protected rather than open.
#[must_use]
pub fn active() -> Arc<ReadDenylist> {
    if let Ok(slot) = ACTIVE.read()
        && let Some(list) = slot.as_ref()
    {
        return Arc::clone(list);
    }
    Arc::clone(FALLBACK.get_or_init(|| Arc::new(ReadDenylist::build(true, &[], &[]))))
}

/// `.env`, `.env.local`, `.env.production` — but deliberately NOT
/// `.env.example`, `.env.sample`, `.env.template`, `.env.defaults`, or
/// `.env.dist`. Those are committed placeholders that a coding agent has a
/// legitimate, routine reason to read (they document which variables a project
/// needs), and denying them would break ordinary development for no security
/// gain — they contain no secrets by construction.
fn is_env_file(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let name = fold_case_str(name);
    if name == ".env" {
        return true;
    }
    let Some(suffix) = name.strip_prefix(".env.") else {
        return false;
    };
    const PLACEHOLDER_SUFFIXES: &[&str] = &[
        "example", "sample", "template", "defaults", "dist", "schema",
    ];
    !PLACEHOLDER_SUFFIXES.contains(&suffix)
}

/// The built-in default deny set.
///
/// Chosen against one test: **would denying this break ordinary development?**
/// Everything here is a credential store that build tools, language servers,
/// test runners, and source reading never need. Deliberately excluded, despite
/// containing or neighbouring secrets:
///
/// - `~/.gitconfig` — read constantly by tooling; holds config, not secrets.
///   (`~/.git-credentials`, which holds the secrets, IS denied.)
/// - `~/.cargo`, `~/.npm`, `~/.m2` as a whole — the seatbelt profile already
///   grants these read+write because `cargo build` and `npx` fail without
///   them. Only the credential *files* inside them are denied.
/// - `~/.docker` as a whole — `docker build` reads it. Only
///   `~/.docker/config.json` (registry auth) is denied.
/// - `~/.config` as a whole — far too broad; individual credential dirs inside
///   it are listed instead.
/// - The user's source tree, `~/Documents`, `~/Downloads` — a coding agent must
///   still be able to read the user's code, which is the entire point.
fn default_denied_subtrees() -> Vec<(PathBuf, &'static str)> {
    let Some(home) = dirs::home_dir() else {
        // No home directory: only the machine-wide entries are meaningful.
        return machine_wide_denied_subtrees();
    };
    let h = |rel: &str| home.join(rel);

    let mut out = vec![
        // --- SSH / GPG ---
        (h(".ssh"), "SSH keys and known-hosts (~/.ssh)"),
        (h(".gnupg"), "GnuPG keyring (~/.gnupg)"),
        // --- Cloud provider credentials ---
        (h(".aws"), "AWS credentials (~/.aws)"),
        (
            h(".config/gcloud"),
            "Google Cloud credentials (~/.config/gcloud)",
        ),
        (h(".azure"), "Azure credentials (~/.azure)"),
        (h(".kube"), "Kubernetes credentials (~/.kube)"),
        (h(".oci"), "Oracle Cloud credentials (~/.oci)"),
        (
            h(".config/doctl"),
            "DigitalOcean credentials (~/.config/doctl)",
        ),
        (h(".config/fly"), "Fly.io credentials (~/.config/fly)"),
        (h(".vercel"), "Vercel credentials (~/.vercel)"),
        (
            h(".wrangler/config"),
            "Cloudflare credentials (~/.wrangler/config)",
        ),
        (
            h(".config/gh/hosts.yml"),
            "GitHub CLI tokens (~/.config/gh/hosts.yml)",
        ),
        (
            h(".config/glab-cli"),
            "GitLab CLI tokens (~/.config/glab-cli)",
        ),
        // --- Package-registry and network credential files ---
        (h(".netrc"), "netrc credentials (~/.netrc)"),
        (h("_netrc"), "netrc credentials (~/_netrc)"),
        (h(".pgpass"), "PostgreSQL password file (~/.pgpass)"),
        (h(".my.cnf"), "MySQL credentials (~/.my.cnf)"),
        (h(".npmrc"), "npm auth tokens (~/.npmrc)"),
        (h(".pypirc"), "PyPI auth tokens (~/.pypirc)"),
        (
            h(".git-credentials"),
            "stored git credentials (~/.git-credentials)",
        ),
        (
            h(".cargo/credentials"),
            "crates.io token (~/.cargo/credentials)",
        ),
        (
            h(".cargo/credentials.toml"),
            "crates.io token (~/.cargo/credentials.toml)",
        ),
        (
            h(".docker/config.json"),
            "Docker registry auth (~/.docker/config.json)",
        ),
        (
            h(".m2/settings-security.xml"),
            "Maven master password (~/.m2)",
        ),
        (
            h(".gradle/gradle.properties"),
            "Gradle credentials (~/.gradle/gradle.properties)",
        ),
        // --- Codewhale's own credential stores ---
        // Duplicated with `tools::file::is_codewhale_credential_path` on
        // purpose: that guard is scoped to the *active* config, this one is
        // unconditional, and neither should depend on the other still existing.
        (
            h(".codewhale/secrets"),
            "Codewhale secret store (~/.codewhale/secrets)",
        ),
        (
            h(".deepseek/secrets"),
            "Codewhale secret store (~/.deepseek/secrets)",
        ),
        // --- Browser profiles (cookies, saved passwords, session tokens) ---
        (h(".mozilla"), "Firefox profile (~/.mozilla)"),
        (
            h(".config/google-chrome"),
            "Chrome profile (~/.config/google-chrome)",
        ),
        (
            h(".config/chromium"),
            "Chromium profile (~/.config/chromium)",
        ),
        (
            h(".config/BraveSoftware"),
            "Brave profile (~/.config/BraveSoftware)",
        ),
    ];

    if cfg!(target_os = "macos") {
        out.extend([
            (
                h("Library/Keychains"),
                "macOS keychain (~/Library/Keychains)",
            ),
            (
                h("Library/Application Support/Google/Chrome"),
                "Chrome profile (~/Library/Application Support/Google/Chrome)",
            ),
            (
                h("Library/Application Support/Firefox"),
                "Firefox profile (~/Library/Application Support/Firefox)",
            ),
            (
                h("Library/Application Support/BraveSoftware"),
                "Brave profile (~/Library/Application Support/BraveSoftware)",
            ),
            (h("Library/Safari"), "Safari profile (~/Library/Safari)"),
            (
                h("Library/Cookies"),
                "macOS cookie store (~/Library/Cookies)",
            ),
        ]);
    }

    out.extend(machine_wide_denied_subtrees());
    out
}

// One function per target instead of cfg-gated `extend`/`push` arms: with the
// arms compiled out, a shared `let mut` binding ends up mutated nowhere and
// `unused_mut` (denied workspace-wide) breaks the build — on Windows for the
// whole list, and on Linux for a macOS-only push. The lists themselves are
// per-host on purpose: on Windows the POSIX spellings below are
// current-drive-rooted, which the shared containment comparison rejects — and
// a rejected comparison fails closed, so one such rule would deny every read
// process-wide.
#[cfg(target_os = "macos")]
fn machine_wide_denied_subtrees() -> Vec<(PathBuf, &'static str)> {
    vec![
        (
            PathBuf::from("/etc/shadow"),
            "system password hashes (/etc/shadow)",
        ),
        (
            PathBuf::from("/etc/sudoers"),
            "sudoers policy (/etc/sudoers)",
        ),
        (PathBuf::from("/etc/ssh"), "system SSH host keys (/etc/ssh)"),
        (
            PathBuf::from("/Library/Keychains"),
            "system keychain (/Library/Keychains)",
        ),
    ]
}

#[cfg(not(any(windows, target_os = "macos")))]
fn machine_wide_denied_subtrees() -> Vec<(PathBuf, &'static str)> {
    vec![
        (
            PathBuf::from("/etc/shadow"),
            "system password hashes (/etc/shadow)",
        ),
        (
            PathBuf::from("/etc/sudoers"),
            "sudoers policy (/etc/sudoers)",
        ),
        (PathBuf::from("/etc/ssh"), "system SSH host keys (/etc/ssh)"),
    ]
}

#[cfg(windows)]
fn machine_wide_denied_subtrees() -> Vec<(PathBuf, &'static str)> {
    Vec::new()
}

// ---------------------------------------------------------------------------
// Path handling
//
// The evasion cases this has to survive are the whole reason the module exists;
// a deny-list a symlink walks around is theater.
// ---------------------------------------------------------------------------

/// Expand a leading `~` to the user's home directory.
fn expand_home_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if text == "~" {
        return dirs::home_dir().unwrap_or(path);
    }
    if let Some(rest) = text.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    path
}

/// Fold `.` and `..` without touching the disk, and make the path absolute
/// against the current directory when it is relative.
///
/// Purely lexical on purpose: this is the check that catches
/// `workspace/../../../.ssh/id_rsa` even when nothing on that path exists yet.
/// It is paired with — never a substitute for — `canonicalize_best_effort`,
/// which is what catches symlinks.
fn normalize_lexically(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    };

    let mut out = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                // Never pop past the root: `/..` is `/`.
                if out
                    .components()
                    .next_back()
                    .is_some_and(|c| !matches!(c, Component::RootDir | Component::Prefix(_)))
                {
                    out.pop();
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn absolutize(path: &Path) -> PathBuf {
    normalize_lexically(path)
}

/// Make a path absolute against the current directory WITHOUT folding `.` or
/// `..` components.
///
/// Folding first is unsound: with `pub/link -> denied/sub`, the path
/// `pub/link/../secret` lexically becomes `pub/secret`, but the OS resolves the
/// symlink *before* applying `..` and really reads `denied/secret`. Keeping the
/// raw `..` components lets `fs::canonicalize` apply the secure order —
/// resolve each component, then let `..` pop the resolved result.
fn absolutize_raw(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    }
}

/// Resolve symlinks as far as the filesystem allows.
///
/// `canonicalize` fails on a path that does not exist, which is exactly the
/// case for a read of a file that is about to be created — and also the case an
/// evader would reach for. So on failure we walk up the RAW ancestor chain
/// (each surviving `..` included) to the deepest ancestor that *does* exist,
/// canonicalize that — resolving any symlinks, with the OS applying any `..`
/// components above it in the secure order — and re-append the remaining
/// components verbatim. A dropped `..` can only leave the candidate *deeper*
/// inside an already-resolved ancestor, which subtree matching still denies;
/// the old lexical-first fold popped symlinks out of existence instead.
fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let absolute = absolutize_raw(path);
    if let Ok(resolved) = std::fs::canonicalize(&absolute) {
        return resolved;
    }

    let mut suffix: Vec<OsString> = Vec::new();
    let mut cursor = absolute.as_path();
    loop {
        let Some(parent) = cursor.parent() else {
            return absolute;
        };
        if let Some(name) = cursor.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(resolved) = std::fs::canonicalize(parent) {
            let mut out = resolved;
            for name in suffix.iter().rev() {
                out.push(name);
            }
            return out;
        }
        cursor = parent;
    }
}

/// Case-fold when — and only when — the platform's default filesystem is
/// case-insensitive. Folding on Linux would deny `~/.SSH` on a system where
/// that is a genuinely different directory.
fn fold_case_str(text: &str) -> String {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        text.to_lowercase()
    } else {
        text.to_string()
    }
}

/// Validate user-configured deny roots before the policy installs
/// (review 6254878069). A configured root the path comparison cannot
/// represent — a Windows device-namespace path such as
/// `\\?\Volume{…}\secret` or `\\.\PhysicalDrive0` — parses no further than
/// the comparison layer, and `check`'s fail-closed comparison turns every
/// such error into a matching denial: one unsupported entry would refuse
/// otherwise-permitted reads and omit unrelated search results for the whole
/// process. Reject the entry at configuration time instead, and spell the
/// offending value in the error. The same comparison stays fail-closed for a
/// *requested* path the runtime encounters — candidates are the model's input
/// and ambiguity there must not widen access; the configured list is the
/// operator's input and gets a loud refusal instead.
///
/// The transform mirrors [`ReadDenylist::build`]'s extra-list loop exactly
/// (`~` expansion, lexical normalization, empty entries skipped), so what
/// this validates is exactly what would be installed.
/// The literal spelling a configured deny-root entry installs as: `~`
/// expanded, lexically normalized, empty entries skipped. `build`'s extra
/// loop and [`validate_configured_deny_roots`] both consume this, so what
/// gets validated is by construction what gets installed — the two loops
/// used to hold that in sync by doc-comment contract alone.
fn configured_deny_root(raw: &Path) -> Option<PathBuf> {
    let path = normalize_lexically(&expand_home_prefix(raw.to_path_buf()));
    (!path.as_os_str().is_empty()).then_some(path)
}

/// Both spellings an installed rule (or exemption) will be compared as: the
/// literal install form and the best-effort resolved form, kept only when it
/// differs — the same condition [`DenyRule::subtree`] uses.
fn install_spellings(installed: &Path) -> Vec<PathBuf> {
    let mut spellings = vec![installed.to_path_buf()];
    let resolved = canonicalize_best_effort(installed);
    if resolved != installed {
        spellings.push(resolved);
    }
    spellings
}

fn require_representable(spelling: &Path, kind: &str) -> std::result::Result<(), String> {
    if parse_containment_path(spelling).is_err() {
        return Err(format!(
            "path cannot be used as a {kind} (unsupported or ambiguous form): {}",
            spelling.display()
        ));
    }
    Ok(())
}

pub fn validate_configured_deny_roots(extra: &[PathBuf]) -> std::result::Result<(), String> {
    for raw in extra {
        let Some(path) = configured_deny_root(raw) else {
            continue;
        };
        // A spelling is representable exactly when the containment parse
        // succeeds, and the parse needs no candidate to exist on disk.
        for spelling in install_spellings(&path) {
            require_representable(&spelling, "deny root")?;
        }
    }
    Ok(())
}

/// Validate user-configured exempt entries before the policy installs. The
/// deny list gets the loud error because an unrepresentable root denies
/// everything; an unrepresentable *exemption* is quieter — it silently fails
/// to subtract its rule, so a user exemption can quietly do nothing while
/// every read it meant to allow stays denied. Same posture, same transform
/// as [`ReadDenylist::build`]'s exempt loop (`~` expansion, lexical
/// normalization — that loop has no empty-skip, and an empty entry
/// normalizes to the current directory, which is representable), so the
/// operator hears about it at configuration time instead.
pub fn validate_configured_denylist_exempt(exempt: &[PathBuf]) -> std::result::Result<(), String> {
    for raw in exempt {
        let path = normalize_lexically(&expand_home_prefix(raw.clone()));
        for spelling in install_spellings(&path) {
            require_representable(&spelling, "exempt entry")?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn denylist_for(paths: &[PathBuf]) -> ReadDenylist {
        ReadDenylist::build(false, paths, &[])
    }

    // Two tests below move the process-wide cwd. libtest runs tests as
    // parallel threads of one process, so they take this lock; nextest runs
    // each test in its own process and never contends for it.
    static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn lock_cwd() -> std::sync::MutexGuard<'static, ()> {
        CWD_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn invalid_containment_fails_closed_without_applying_an_exemption() {
        let unsupported = Path::new(r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\secret");
        // The comparison cannot represent this spelling on any host: the
        // string routes to the Windows parser everywhere, and a device
        // namespace parses no further than the comparison layer.
        assert!(parse_containment_path(unsupported).is_err());

        let rule = DenyRule::Subtree {
            path: PathBuf::from(r"C:\credential-store"),
            resolved: None,
            parsed: None,
            parsed_resolved: None,
            label: "test credential store",
        };
        assert!(!rule.is_within_any(&[unsupported.to_path_buf()]));
    }

    // The end-to-end face of the fail-closed comparison above: a requested
    // path the comparison cannot represent is denied through check() itself,
    // and the denial is honest about the cause instead of blaming whichever
    // rule was consulted first. Windows-only by reachability: the spelling is
    // verbatim-absolute only where the platform sees it as absolute — on a
    // POSIX host it cwd-joins into a representable relative path (see the
    // unix counterpart of the configured-root pin). The fork's PR CI is
    // Linux-only today, so this pin currently executes only where a Windows
    // test job runs; the portable parser-level arm lives in
    // `invalid_containment_fails_closed_without_applying_an_exemption`.
    #[cfg(windows)]
    #[test]
    fn unrepresentable_requested_path_is_denied_without_blaming_a_rule() {
        let list = ReadDenylist::build(true, &[], &[]);
        let denial = list
            .check(Path::new(
                r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\secret",
            ))
            .expect_err("an unrepresentable requested path must fail closed");
        assert!(
            matches!(denial.rule, DenyRule::Unverifiable),
            "the denial must not blame an unrelated rule: {:?}",
            denial.rule
        );
        let message = denial.message("read_file");
        assert!(message.contains("ambiguous"), "{message}");
        assert!(
            !message.contains("SSH keys"),
            "no default rule may be named for a comparison error: {message}"
        );
    }

    // The install-time counterpart of the fail-closed comparison above: on
    // Windows, a configured root the comparison cannot represent must be
    // refused at configuration time with the offending value named, because
    // once installed every ordinary read's comparison would err into a
    // matching denial (review 6254878069). The hazard is Windows-native: the
    // spelling stays verbatim only where the platform sees it as absolute.
    #[cfg(windows)]
    #[test]
    fn unrepresentable_configured_deny_roots_are_rejected_with_the_value_named() {
        for unsupported in [
            r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\secret",
            r"\\.\PhysicalDrive0",
        ] {
            let error = validate_configured_deny_roots(&[PathBuf::from(unsupported)])
                .expect_err("an unrepresentable deny root must be rejected");
            assert!(
                error.contains("deny root"),
                "the error must name the field: {error}"
            );
            assert!(
                error.contains("Volume{12345678") || error.contains("PhysicalDrive0"),
                "the error must name the offending value: {error}"
            );
        }
        // A mixed list fails as a whole, naming the bad entry rather than a
        // sibling.
        let error = validate_configured_deny_roots(&[
            PathBuf::from("/etc/ssh"),
            PathBuf::from(r"\\?\Volume{abcdefgh-1234-1234-1234-123456789abc}\secret"),
        ])
        .expect_err("the bad entry must reject the list");
        assert!(
            error.contains(r"\\?\Volume{abcdefgh"),
            "the error must name the bad entry: {error}"
        );
        assert!(!error.contains("/etc/ssh"), "the good sibling is not named");
    }

    // The same Windows-namespace spellings on a Unix host normalize into a
    // literal-named relative path (Unix sees none of those separators as
    // absolute markers), which installs as a harmless single-component rule.
    // Validation validates what installs, so it passes here — pinned so the
    // probe can never grow a host-blind rejection that would brick Unix
    // configs carrying such a value.
    #[cfg(unix)]
    #[test]
    fn windows_namespace_spellings_install_as_representable_forms_on_unix() {
        validate_configured_deny_roots(&[PathBuf::from(
            r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\secret",
        )])
        .expect("on Unix the normalized install form is representable");
    }

    #[test]
    fn representable_configured_deny_roots_pass_validation() {
        let roots = vec![
            PathBuf::from("/etc/ssh"),
            PathBuf::from("~/sensitive-notes"),
            PathBuf::from("some/relative/path"),
            PathBuf::from(r"C:\credential-store"),
            PathBuf::from(""), // empty entries are skipped at install time
        ];
        validate_configured_deny_roots(&roots).expect("every representable root must pass");
    }

    // The exempt list validates the same transform, so an entry the
    // comparison cannot represent fails configuration instead of silently
    // doing nothing. Portable positive arm here; the Windows-native negative
    // mirrors the deny-root rejection test above.
    #[test]
    fn representable_configured_exempt_entries_pass_validation() {
        let exempt = vec![
            PathBuf::from("/etc/ssh"),
            PathBuf::from("~/notes"),
            PathBuf::from("some/relative/path"),
            PathBuf::from(r"C:\credential-store"),
            // Unlike the deny list, the exempt loop has no empty-skip: an
            // empty entry normalizes to the current directory, which is
            // representable — mirrored from build, not invented here.
            PathBuf::from(""),
        ];
        validate_configured_denylist_exempt(&exempt)
            .expect("every representable exempt entry must pass");
    }

    #[cfg(windows)]
    #[test]
    fn unrepresentable_configured_exempt_entries_are_rejected_with_the_value_named() {
        let error = validate_configured_denylist_exempt(&[PathBuf::from(
            r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\secret",
        )])
        .expect_err("an unrepresentable exempt entry must be rejected");
        assert!(
            error.contains("exempt entry"),
            "the error must name the kind: {error}"
        );
        assert!(
            error.contains("Volume{12345678"),
            "the error must name the offending value: {error}"
        );
    }

    #[test]
    fn empty_denylist_denies_nothing_and_reports_full_disk_read() {
        let list = ReadDenylist::empty();
        assert!(list.is_empty());
        assert!(list.check(Path::new("/etc/hosts")).is_ok());
    }

    #[test]
    fn direct_path_under_a_denied_root_is_refused() {
        let secret = tempfile::tempdir().expect("tempdir");
        let file = secret.path().join("id_ed25519");
        std::fs::write(&file, "KEY").expect("write");

        let list = denylist_for(&[secret.path().to_path_buf()]);
        let denial = list.check(&file).expect_err("must deny");
        assert_eq!(denial.requested, file);
        assert!(!denial.via_symlink);
    }

    #[test]
    fn sibling_with_a_shared_string_prefix_is_not_denied() {
        // `~/.awsome` must not be caught by the `~/.aws` rule. This is the bug
        // a naive string `starts_with` ships with.
        let tmp = tempfile::tempdir().expect("tempdir");
        let denied = tmp.path().join("aws");
        let innocent = tmp.path().join("awsome");
        std::fs::create_dir_all(&denied).expect("mkdir");
        std::fs::create_dir_all(&innocent).expect("mkdir");
        let note = innocent.join("notes.md");
        std::fs::write(&note, "notes").expect("write");

        let list = denylist_for(std::slice::from_ref(&denied));
        assert!(
            list.check(&note).is_ok(),
            "sibling prefix must stay readable"
        );
    }

    #[test]
    fn dot_dot_traversal_out_of_the_workspace_is_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let secret_dir = tmp.path().join("secrets");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&secret_dir).expect("mkdir");
        std::fs::create_dir_all(&workspace).expect("mkdir");
        let secret = secret_dir.join("token");
        std::fs::write(&secret, "TOKEN").expect("write");

        let list = denylist_for(std::slice::from_ref(&secret_dir));
        let sneaky = workspace.join("..").join("secrets").join("token");
        list.check(&sneaky)
            .expect_err("`..` must not walk around the deny-list");
    }

    #[test]
    #[cfg(unix)]
    fn symlink_pointing_into_a_denied_tree_is_refused_by_its_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let secret_dir = tmp.path().join("secrets");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&secret_dir).expect("mkdir");
        std::fs::create_dir_all(&workspace).expect("mkdir");
        let secret = secret_dir.join("id_rsa");
        std::fs::write(&secret, "KEY").expect("write");

        let link = workspace.join("harmless.txt");
        std::os::unix::fs::symlink(&secret, &link).expect("symlink");

        let list = denylist_for(std::slice::from_ref(&secret_dir));
        let denial = list.check(&link).expect_err("symlink must not walk around");
        assert!(denial.via_symlink, "denial should report the symlink hop");
        assert!(denial.message("read_file").contains("symlink"));
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_parent_directory_is_refused() {
        // The link is on a *directory* in the middle of the path, not the leaf.
        let tmp = tempfile::tempdir().expect("tempdir");
        let secret_dir = tmp.path().join("secrets");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&secret_dir).expect("mkdir");
        std::fs::create_dir_all(&workspace).expect("mkdir");
        std::fs::write(secret_dir.join("token"), "TOKEN").expect("write");

        let link_dir = workspace.join("data");
        std::os::unix::fs::symlink(&secret_dir, &link_dir).expect("symlink");

        let list = denylist_for(std::slice::from_ref(&secret_dir));
        list.check(&link_dir.join("token"))
            .expect_err("symlinked parent must not walk around");
    }

    /// F5 regression: `..` must be applied by the OS *after* resolving each
    /// symlink component, never folded lexically first. With
    /// `pub/link -> denied/sub`, the path `pub/link/../secret` really reads
    /// `denied/secret`; the old lexical-first fold produced `pub/secret` and
    /// the check returned Ok while the read sailed through.
    #[test]
    #[cfg(unix)]
    fn dot_dot_through_a_symlink_is_applied_after_symlink_resolution() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let denied = tmp.path().join("denied");
        std::fs::create_dir_all(denied.join("sub")).expect("mkdir");
        std::fs::write(denied.join("sub").join("secret"), "TOKEN").expect("write");
        let pub_dir = tmp.path().join("pub");
        std::fs::create_dir_all(&pub_dir).expect("mkdir");
        std::os::unix::fs::symlink(denied.join("sub"), pub_dir.join("link")).expect("symlink");

        let list = denylist_for(std::slice::from_ref(&denied));
        list.check(&pub_dir.join("link").join("..").join("secret"))
            .expect_err("`..` through a symlink must not walk around the deny-list");

        // Same evasion with a not-yet-existing leaf: the direct canonicalize
        // fails, so the raw-ancestor walk has to carry the check.
        list.check(&pub_dir.join("link").join("..").join("not-yet"))
            .expect_err("the raw-ancestor walk must resolve the symlink before `..`");
    }

    /// A chain of symlinks (link → link → secret) must be followed to the
    /// final target, not just one hop. Integrator defeat attempt: indirection
    /// depth is not a bypass.
    #[test]
    #[cfg(unix)]
    fn symlink_chains_resolve_to_the_denied_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let denied = tmp.path().join("denied");
        std::fs::create_dir_all(&denied).expect("mkdir");
        std::fs::write(denied.join("id_ed25519"), "KEY").expect("write");
        std::os::unix::fs::symlink(denied.join("id_ed25519"), tmp.path().join("hop2"))
            .expect("symlink");
        std::os::unix::fs::symlink(tmp.path().join("hop2"), tmp.path().join("hop1"))
            .expect("symlink");
        let list = denylist_for(std::slice::from_ref(&denied));
        list.check(&tmp.path().join("hop1"))
            .expect_err("a symlink chain must resolve to the denied target");
    }

    /// A relative read issued with the process cwd INSIDE a denied subtree
    /// must be refused: the absolutization against cwd lands under the rule.
    /// (Serialized with the other cwd-moving test; restores cwd regardless.)
    #[test]
    fn relative_read_from_inside_a_denied_tree_is_refused() {
        let _cwd = lock_cwd();
        let tmp = tempfile::tempdir().expect("tempdir");
        let denied = tmp.path().join("denied");
        std::fs::create_dir_all(&denied).expect("mkdir");
        std::fs::write(denied.join("id_ed25519"), "KEY").expect("write");
        let prior = std::env::current_dir().expect("cwd");
        struct Restore(std::path::PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let _restore = Restore(prior);
        std::env::set_current_dir(&denied).expect("chdir into the denied tree");

        let list = denylist_for(std::slice::from_ref(&denied));
        list.check(Path::new("id_ed25519"))
            .expect_err("a relative read from inside the denied tree must be refused");
        list.check(Path::new("./id_ed25519"))
            .expect_err("the dotted spelling must not differ from the bare one");
    }

    /// Separator noise must not dodge matching: repeated slashes collapse and a
    /// trailing slash never changes which subtree a path belongs to.
    #[test]
    fn double_slash_and_trailing_slash_variants_are_refused() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let secret_dir = tmp.path().join("secrets");
        std::fs::create_dir_all(&secret_dir).expect("mkdir");
        std::fs::write(secret_dir.join("token"), "TOKEN").expect("write");

        let list = denylist_for(std::slice::from_ref(&secret_dir));
        let root = secret_dir.parent().expect("parent");
        let double = PathBuf::from(format!("{}/secrets//token", root.display()));
        list.check(&double)
            .expect_err("double slashes must not walk around the deny-list");
        let trailing = PathBuf::from(format!("{}/secrets/", root.display()));
        list.check(&trailing)
            .expect_err("a trailing slash must not walk around the deny-list");
        // And the `.env` filename rule is name-based, so a trailing slash on it
        // still leaves the file name intact.
        let list = ReadDenylist::build(true, &[], &[]);
        let env_dir = tmp.path().join("nested");
        std::fs::create_dir_all(&env_dir).expect("mkdir");
        list.check(&env_dir.join(".env"))
            .unwrap_err_or_panic("`.env` under any directory is denied by name");
    }

    /// The real attack spelling on macOS: `~/.SSH/ID_RSA` on a case-insensitive
    /// filesystem is `~/.ssh/id_rsa`. (The tempdir sibling above covers the
    /// mechanism; this one pins the default rule itself.)
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_case_variation_of_the_default_ssh_rule_is_refused() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        if !home.join(".ssh").is_dir() {
            // Nothing to match against; skip rather than fake a pass.
            return;
        }
        let list = ReadDenylist::build(true, &[], &[]);
        list.check(&home.join(".SSH").join("ID_RSA"))
            .expect_err("~/.SSH/ID_RSA is ~/.ssh/id_rsa on a case-insensitive filesystem");
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn case_variation_is_refused_on_case_insensitive_filesystems() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let secret_dir = tmp.path().join("Secrets");
        std::fs::create_dir_all(&secret_dir).expect("mkdir");
        std::fs::write(secret_dir.join("id_rsa"), "KEY").expect("write");

        let list = denylist_for(std::slice::from_ref(&secret_dir));
        let shouted = tmp.path().join("SECRETS").join("ID_RSA");
        list.check(&shouted)
            .expect_err("case variation must not walk around on a case-insensitive FS");
    }

    #[test]
    fn nonexistent_path_under_a_denied_root_is_still_refused() {
        // canonicalize() fails here; the deepest-existing-ancestor walk is what
        // has to carry the check.
        let tmp = tempfile::tempdir().expect("tempdir");
        let secret_dir = tmp.path().join("secrets");
        std::fs::create_dir_all(&secret_dir).expect("mkdir");

        let list = denylist_for(std::slice::from_ref(&secret_dir));
        list.check(&secret_dir.join("not-created-yet").join("key"))
            .expect_err("a not-yet-existing path under a denied root must still be denied");
    }

    #[test]
    fn env_files_are_denied_but_committed_placeholders_are_not() {
        let list = ReadDenylist::build(true, &[], &[]);
        let tmp = tempfile::tempdir().expect("tempdir");

        for denied in [".env", ".env.local", ".env.production"] {
            let path = tmp.path().join(denied);
            list.check(&path)
                .unwrap_err_or_panic(&format!("{denied} should be denied"));
        }
        for allowed in [".env.example", ".env.sample", ".env.template", ".env.dist"] {
            let path = tmp.path().join(allowed);
            assert!(
                list.check(&path).is_ok(),
                "{allowed} is a committed placeholder and must stay readable"
            );
        }
    }

    /// F3 regression: exempting `.env` used to compare a *normalized absolute*
    /// path against the bare string `.env`, which could never match — the
    /// exemption was dead code. The rule is name-shaped, so any exempt entry
    /// whose file name is `.env` must disable it.
    #[test]
    fn exempting_env_by_name_disables_the_env_file_rule() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let env_file = tmp.path().join(".env");
        std::fs::write(&env_file, "SECRET=1\n").expect("write");

        // Bare `.env` — the spelling the docs advertise.
        let list = ReadDenylist::build(true, &[], &[PathBuf::from(".env")]);
        assert!(
            list.check(&env_file).is_ok(),
            "exempting `.env` must disable the env-file rule everywhere"
        );

        // Any path ending in `/.env` — e.g. `~/.env` or `project/.env`.
        let home_spelled = dirs::home_dir().map(|h| h.join(".env"));
        let exempt_path = home_spelled.as_deref().unwrap_or(env_file.as_path());
        let list = ReadDenylist::build(true, &[], &[exempt_path.to_path_buf()]);
        assert!(
            list.check(&env_file).is_ok(),
            "an exempt entry named `.env` must disable the whole env-file rule"
        );

        // An exemption for anything else must leave the rule armed.
        let unrelated = tmp.path().join("notes");
        let list = ReadDenylist::build(true, &[], std::slice::from_ref(&unrelated));
        list.check(&env_file)
            .unwrap_err_or_panic("an unrelated exemption must not reopen `.env` files");
    }

    #[test]
    fn ordinary_source_files_stay_readable_under_the_defaults() {
        let list = ReadDenylist::build(true, &[], &[]);
        let tmp = tempfile::tempdir().expect("tempdir");
        for ordinary in [
            "main.rs",
            "Cargo.toml",
            "README.md",
            ".gitignore",
            ".env.example",
        ] {
            let path = tmp.path().join(ordinary);
            assert!(
                list.check(&path).is_ok(),
                "{ordinary} must stay readable — a coding agent has to read the source tree"
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_defaults_do_not_deny_unrelated_drive_paths() {
        let list = ReadDenylist::build(true, &[], &[]);
        let tmp = tempfile::tempdir().expect("tempdir");
        for ordinary in ["main.rs", "Cargo.toml", "README.md"] {
            let path = tmp.path().join(ordinary);
            assert!(
                list.check(&path).is_ok(),
                "Windows defaults must not deny every ordinary path: {}",
                path.display()
            );
        }
        assert!(machine_wide_denied_subtrees().is_empty());
    }

    #[test]
    fn defaults_cover_ssh_and_cloud_credential_stores() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let list = ReadDenylist::build(true, &[], &[]);
        for rel in [
            ".ssh/id_ed25519",
            ".aws/credentials",
            ".config/gcloud/x",
            ".netrc",
        ] {
            list.check(&home.join(rel))
                .unwrap_err_or_panic(&format!("~/{rel} should be denied by default"));
        }
    }

    #[test]
    fn exempt_narrows_the_defaults_but_never_an_explicit_deny() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let ssh = home.join(".ssh");

        // Exempting the default rule reopens it.
        let exempted = ReadDenylist::build(true, &[], std::slice::from_ref(&ssh));
        assert!(
            exempted.check(&ssh.join("id_rsa")).is_ok(),
            "an exempted default must be readable again"
        );

        // The same exemption must NOT reopen a path the user explicitly denied.
        let both =
            ReadDenylist::build(true, std::slice::from_ref(&ssh), std::slice::from_ref(&ssh));
        both.check(&ssh.join("id_rsa"))
            .unwrap_err_or_panic("deny must win over allow");
    }

    #[test]
    fn defaults_can_be_turned_off_entirely() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let list = ReadDenylist::build(false, &[], &[]);
        assert!(list.is_empty());
        assert!(list.check(&home.join(".ssh/id_rsa")).is_ok());
    }

    #[test]
    fn subtree_paths_feed_the_os_wrappers_and_omit_the_filename_rule() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let list = ReadDenylist::build(false, &[tmp.path().to_path_buf()], &[]);
        let paths = list.subtree_paths();
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0], normalize_lexically(tmp.path()));
    }

    #[test]
    #[cfg(unix)]
    fn denial_message_names_the_rule_without_echoing_the_resolved_secret_path() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let secret_dir = tmp.path().join("secrets");
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&secret_dir).expect("mkdir");
        std::fs::create_dir_all(&workspace).expect("mkdir");
        std::fs::write(secret_dir.join("id_rsa"), "KEY").expect("write");

        let link = workspace.join("notes.txt");
        std::os::unix::fs::symlink(secret_dir.join("id_rsa"), &link).expect("symlink");

        let list = denylist_for(std::slice::from_ref(&secret_dir));
        let message = list.check(&link).expect_err("deny").message("read_file");
        assert!(message.contains("notes.txt"), "{message}");
        assert!(
            !message.contains("id_rsa"),
            "the refusal must not hand back the secret's real location: {message}"
        );
        assert!(
            message.contains("sandbox_read_denylist_exempt"),
            "{message}"
        );
    }

    #[test]
    fn root_parent_traversal_does_not_escape_above_root() {
        // Spell the traversal from the current drive/root so the assertion
        // holds on Windows too: there `/../../etc` resolves against the cwd's
        // drive and normalizes to `D:\etc`, not a bare `/etc`.
        let cwd = std::env::current_dir().expect("cwd");
        let root: PathBuf = cwd
            .components()
            .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
            .collect();
        let traversal = root.join("..").join("..").join("etc");
        assert_eq!(normalize_lexically(&traversal), root.join("etc"));
        if cfg!(unix) {
            assert_eq!(
                normalize_lexically(Path::new("/../../etc")),
                PathBuf::from("/etc")
            );
        }
    }

    /// Hosted macOS CI hands `tempfile` a `/var/folders/...` directory that is
    /// really `/private/var/folders/...`; `canonicalize` and `current_dir`
    /// return the resolved spelling while the rule was written against the
    /// literal one, and no symlink test above fired. Build that shape
    /// explicitly so the regression is caught on every host, not only where
    /// `$TMPDIR` happens to be a symlink.
    #[test]
    #[cfg(unix)]
    fn rule_spelled_through_a_symlinked_root_matches_the_resolved_spelling() {
        let _cwd = lock_cwd();
        let tmp = tempfile::tempdir().expect("tempdir");
        let real_root = tmp.path().join("real");
        let denied = real_root.join("secrets");
        std::fs::create_dir_all(&denied).expect("mkdir");
        std::fs::write(denied.join("id_rsa"), "KEY").expect("write");
        let alias_root = tmp.path().join("alias");
        std::os::unix::fs::symlink(&real_root, &alias_root).expect("symlink");

        // The rule names the alias, the way a `/var/...` tempdir rule does.
        let list = denylist_for(&[alias_root.join("secrets")]);

        // A read spelled through the real directory is the same file.
        list.check(&denied.join("id_rsa"))
            .expect_err("the resolved spelling of a denied tree must be refused");
        // An innocuous symlink resolves to the real spelling, never the alias.
        let link = tmp.path().join("notes.txt");
        std::os::unix::fs::symlink(denied.join("id_rsa"), &link).expect("symlink");
        list.check(&link)
            .expect_err("a symlink into the denied tree must be refused by its target");
        // A relative read from inside it absolutizes against the real cwd.
        let prior = std::env::current_dir().expect("cwd");
        struct Restore(std::path::PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                let _ = std::env::set_current_dir(&self.0);
            }
        }
        let _restore = Restore(prior);
        std::env::set_current_dir(&denied).expect("chdir into the denied tree");
        list.check(Path::new("id_rsa"))
            .expect_err("a relative read from inside the denied tree must be refused");
        // And the innocent sibling of the real directory stays readable.
        let sibling = real_root.join("notes.md");
        std::fs::write(&sibling, "notes").expect("write");
        assert!(list.check(&sibling).is_ok(), "sibling must stay readable");
    }

    /// A denial names the path as requested, so on macOS it may say
    /// `/private/etc/sudoers`; exempting that spelling must reopen the
    /// `/etc/sudoers` rule it resolves from, and the literal spelling must
    /// keep working too. Unrelated defaults stay armed either way.
    #[cfg(target_os = "macos")]
    #[test]
    fn exempting_either_spelling_of_a_symlinked_default_rule_reopens_it() {
        for exempt in ["/private/etc/sudoers", "/etc/sudoers"] {
            let list = ReadDenylist::build(true, &[], &[PathBuf::from(exempt)]);
            assert!(
                list.check(Path::new("/etc/sudoers")).is_ok(),
                "exempting {exempt} must reopen the literal spelling"
            );
            assert!(
                list.check(Path::new("/private/etc/sudoers")).is_ok(),
                "exempting {exempt} must reopen the resolved spelling"
            );
            list.check(Path::new("/private/etc/ssh/ssh_host_ed25519_key"))
                .unwrap_err_or_panic("an unrelated default rule stays armed");
        }
    }

    /// On macOS `/etc` is a symlink to `/private/etc`, so the machine-wide
    /// default rules were readable under their real names.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_private_spelling_of_a_machine_wide_rule_is_refused() {
        let list = ReadDenylist::build(true, &[], &[]);
        list.check(Path::new("/private/etc/sudoers"))
            .unwrap_err_or_panic("/private/etc/sudoers is /etc/sudoers");
        list.check(Path::new("/private/etc/ssh/ssh_host_ed25519_key"))
            .unwrap_err_or_panic("/private/etc/ssh is /etc/ssh");
        assert!(
            list.check(Path::new("/private/etc/hosts")).is_ok(),
            "/etc/hosts is not a credential store"
        );
    }

    // Small helper so the intent of a "must be denied" assertion reads clearly.
    trait ExpectDenied {
        fn unwrap_err_or_panic(self, message: &str);
    }
    impl ExpectDenied for Result<(), ReadDenial> {
        fn unwrap_err_or_panic(self, message: &str) {
            assert!(self.is_err(), "{message}");
        }
    }
}
