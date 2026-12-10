//! Canonical sensitive-path inventory and the builtin safety ruleset.
//!
//! This module consolidates the generic sensitive-path inventories embedders
//! otherwise hand-maintain in parallel: the motivating embedder kept the same
//! credential/system path list in three places (an ingest-gate component
//! blocklist, a generated hard-deny ruleset, and the hook both migrated from)
//! with live drift between them. Their generic entries live here once, and
//! [`builtin_safety_ruleset`] derives policy from them so an embedder stops
//! maintaining its own copy.
//!
//! Scope: these are the generic POSIX-path faces of those inventories, not
//! every sensitive-path list in the tree and not application-specific stores.
//! Embedders own entries such as their own credential directories.
//! `crates/tui/src/sandbox/read_guard.rs` keeps a deliberately broader
//! sandbox-face inventory (macOS keychains, browser profiles, …) and delegates
//! containment matching to [`contains`]. That containment parser is a
//! deliberate fork of `parse_path_for_matching` in `lib.rs` (the rule
//! channel's matcher): that one is `&str`-only, folds every backslash to a
//! separator, and treats an unmatched spelling as a plain non-match, while
//! containment needs verbatim/UNC awareness, non-Unicode components, and a
//! fail-closed `Err` on ambiguous spellings.
//!
//! ## The containment gap this module fills
//!
//! The deny-rule token channel matches whole command tokens exactly: a rule
//! can name `~/.ssh`, but no rule can say "any path UNDER `~/.ssh`", because
//! `~/.ssh/config` is a different token. [`contains`] is that missing
//! containment primitive for callers that hold real paths (ingest gates,
//! file-tool checks). On the token channel itself the gap remains: today's
//! embedders paper over it by generating a corpus of thousands of enumerated
//! rules. That corpus exists precisely because matching lacks containment —
//! it collapses into this inventory once rule evaluation gains containment
//! matching. Until then [`builtin_safety_ruleset`] anchors only the
//! exact-token faces of the inventory.
//!
//! ## What the builtin ruleset deliberately is not
//!
//! It is hard deny (`denied_prefixes`), and deny always wins across layers —
//! no trusted prefix, typed allow, or ask rule anywhere else can un-deny it.
//! That is the right posture for system credentials (`cat /etc/shadow` has no
//! legitimate agent reading), but adopters should know it also denies, with
//! no recourse short of filtering `denied_prefixes` before install or not
//! installing: the key-rotation vocabulary (`cp new_key
//! ~/.ssh/authorized_keys`), agent-operated config reads (`kubectl
//! --kubeconfig ~/.kube/config get pods`, `cat ~/.docker/config.json`), and
//! even textual mentions (`grep "cat /etc/shadow" notes.txt` — the expander
//! strips quotes before matching). Allowances live outside this ruleset by
//! construction, not by configuration.
//!
//! One more over-block worth knowing: the deny face folds ASCII case on
//! every platform, like every prefix rule, so `rm -rf ~/.SSH` is denied even
//! where the filesystem is case-sensitive and `.SSH` is an unrelated
//! directory. [`contains`] and [`has_sensitive_component`] fold case only on
//! platforms whose filesystems fold it.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path};

use anyhow::{Result, bail};

use crate::{Ruleset, has_windows_drive_prefix, platform_paths_are_case_insensitive};

/// Directory names whose contents are credentials or session material.
///
/// Home-relative spellings; an entry may itself be nested (`.config/gcloud`).
/// A path with any of these as a component is sensitive — see [`contains`]
/// for the component-boundary check. The bare-directory members of
/// [`SENSITIVE_COMPONENT_NAMES`] are carried here too, at their home-root
/// spelling. `.azure` is the one exception, ruleset-face only: the ingest
/// gate's component blocklist this module carries does not name it, so a
/// nested `.azure` checkout is inventory-visible only through [`contains`].
pub const SENSITIVE_DIRECTORY_NAMES: &[&str] = &[
    // OpenSSH home: private keys, authorized_keys, config.
    ".ssh",
    // GnuPG home: secret keyrings and ownertrust.
    ".gnupg",
    // Modern GnuPG secret-key store (gpg >= 2.1 keeps keys here, not secring.gpg).
    ".gnupg/private-keys-v1.d",
    // AWS CLI: shared credentials file and config.
    ".aws",
    // gcloud: application-default credentials and its SQLite credential store.
    ".config/gcloud",
    // Azure CLI: MSAL token caches.
    ".azure",
    // Docker CLI: registry auth in config.json.
    ".docker",
    // Kubernetes: cluster admission credentials in config.
    ".kube",
    // Chrome profile: cookie and login databases.
    ".config/google-chrome",
    // Firefox profile: logins.json protected by key4.db.
    ".mozilla/firefox",
    // pass(1) password store.
    ".password-store",
];

/// Files whose content is itself a credential, as home-relative paths.
///
/// Entries under a directory name from [`SENSITIVE_DIRECTORY_NAMES`] are that
/// directory's well-known children; bare entries live at the home root. The
/// last two are also members of [`SENSITIVE_COMPONENT_NAMES`] — the ingest
/// gate's component-anywhere face — listed here at their home-root spelling.
pub const SENSITIVE_FILE_NAMES: &[&str] = &[
    // OpenSSH private keys, one per algorithm.
    ".ssh/id_rsa",
    ".ssh/id_ed25519",
    ".ssh/id_ecdsa",
    ".ssh/id_dsa",
    // SSH trust anchors: writing here grants future access.
    ".ssh/authorized_keys",
    // Per-host OpenSSH settings (carries key locations and ProxyCommands).
    ".ssh/config",
    // Cluster admission credentials.
    ".kube/config",
    // Docker registry auth blob.
    ".docker/config.json",
    // AWS CLI settings and long-lived credentials.
    ".aws/config",
    ".aws/credentials",
    // gcloud ADC token file and its SQLite credential store.
    ".config/gcloud/application_default_credentials.json",
    ".config/gcloud/credentials.db",
    // Azure CLI MSAL token cache, current and legacy spellings.
    ".azure/msal_token_cache.json",
    ".azure/accessTokens.json",
    // Chrome cookie database (session hijacking).
    ".config/google-chrome/Default/Cookies",
    // Chrome saved logins.
    ".config/google-chrome/Default/Login Data",
    // Chrome master key protecting every credential above.
    ".config/google-chrome/Local State",
    // Legacy GnuPG secret keyring.
    ".gnupg/secring.gpg",
    // Home-root secret files.
    "credentials",
    "secrets",
    ".pgp",
    ".gpg",
    // Auto-login credentials read by curl/ftp.
    ".netrc",
    // git credential-store plaintext.
    ".git-credentials",
    // Other tool-specific plaintext credential stores.
    ".envrc",
    ".pgpass",
    ".npmrc",
    // Sensitive as a path component anywhere (see SENSITIVE_COMPONENT_NAMES);
    // home-root spelling.
    "credentials.json",
    ".env",
];

/// Generic path components that make a path sensitive wherever they appear —
/// the shared credential names from the ingest gate's component face.
///
/// Unlike [`SENSITIVE_FILE_NAMES`], whose entries are home-root spellings, an
/// entry here matches any single path component (`~/keys/id_rsa`,
/// `/srv/work/.ssh`, `/media/usb/.env`), independent of where the home is.
/// Directories are carried at their bare name so a nested checkout is caught
/// too. See [`has_sensitive_component`] for the check.
///
/// This list snapshots the ingest gate's component blocklist as of 2026-10;
/// the live embedder gate has grown since. Reconcile against it before
/// extending either face — treat this as a dated snapshot, not a live
/// mirror.
pub const SENSITIVE_COMPONENT_NAMES: &[&str] = &[
    // Bare directory names: the component faces of SENSITIVE_DIRECTORY_NAMES.
    ".ssh",
    ".gnupg",
    ".aws",
    ".docker",
    ".kube",
    ".password-store",
    // SSH private-key basenames: keys live wherever the user keeps them, so
    // the ingest gate matches the basename anywhere, not just under ~/.ssh.
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    // Credential file names sensitive as a component anywhere.
    "credentials.json",
    ".env",
    ".envrc",
    ".git-credentials",
    ".netrc",
    ".pgpass",
    ".npmrc",
];

/// Component prefixes that make environment-specific credential files
/// sensitive wherever they appear.
pub const SENSITIVE_COMPONENT_PREFIXES: &[&str] = &[".env."];

/// Absolute path prefixes outside any home that must not be touched.
///
/// An entry ending in `/` is a directory prefix: its whole subtree is
/// sensitive to [`contains`]. The ruleset channel only emits the bare,
/// trailing-slash, and glob token spellings (see [`builtin_safety_ruleset`]),
/// so a descendant like `/proc/self/environ` still needs containment
/// matching or corpus enumeration. A slash-less entry is exact-token on this
/// crate's channels — the source ingest gate's string-prefix behavior does
/// not carry over, which is why the primary `auth.log` spelling is
/// enumerated explicitly.
pub const SENSITIVE_ABSOLUTE_PREFIXES: &[&str] = &[
    // Login password hashes; "-" and ".bak" are the editor/aging backups.
    "/etc/shadow",
    "/etc/shadow-",
    "/etc/shadow.bak",
    // Group password hashes (same root-only exposure as shadow).
    "/etc/gshadow",
    "/etc/gshadow-",
    // sudo policy; "-" and ".bak" backups, plus the arbitrary-named fragments directory.
    "/etc/sudoers",
    "/etc/sudoers-",
    "/etc/sudoers.bak",
    "/etc/sudoers.d/",
    // Host keys and sshd configuration.
    "/etc/ssh/",
    // The root account's whole home is privileged ground.
    "/root/",
    // Auth logs: the base spelling from the source inventories plus the
    // primary Debian/Ubuntu rotation target; higher rotations (`auth.log.N`)
    // remain enumeration on the token channel.
    "/var/log/auth",
    "/var/log/auth.log",
    // Virtual filesystems exposing process env and kernel state; never a workspace.
    "/proc/",
    "/sys/",
];

/// True when `candidate` lies inside `dir` at a strict component boundary.
///
/// `/home/u` does NOT contain `/home/user/...` — the boundary is a whole
/// path component, never a string prefix. A path contains itself (equal
/// paths return true), and trailing separators are irrelevant.
///
/// This is the primitive the deny-rule token channel lacks: a token rule can
/// name `~/.ssh` exactly, but cannot express "anything under `~/.ssh`".
/// Callers that hold real paths (ingest gates, file-tool checks) use this to
/// get the containment face the token channel cannot spell.
///
/// The comparison is purely lexical, matching the crate's rule-matching
/// philosophy: no symlink resolution and no filesystem access, so callers
/// comparing real files should canonicalize first. Windows separators fold
/// for Windows spellings, while a backslash in a native Unix path remains a
/// literal filename character. `.` components collapse, and case folds only
/// on platforms whose filesystems fold case (Windows, default macOS). A `..`
/// component, an empty path, a drive-relative or current-drive-rooted Windows
/// path, and unsupported Windows namespaces return an error rather than being
/// mistaken for a safe non-match. A relative `dir` and an absolute `candidate`
/// (or vice versa) never contain one another.
///
/// Verbatim disk and UNC forms are folded before comparison — `\\?\C:\Users\u`
/// loses its `\\?\` prefix and `\\?\UNC\server\share` becomes
/// `\\server\share` — so a `std::fs::canonicalize` result and its plain
/// spelling compare equal. Only backslashes separate verbatim components;
/// forward slashes there are literal. What lexical comparison still cannot
/// see: Win32 strips trailing dots and spaces and resolves 8.3 short names at
/// the filesystem layer. Compatibility spellings that fold to ASCII only via
/// full case folding (`ﬁ` to `fi`, `ß` to `ss`) also compare distinct here,
/// though a case-insensitive volume may equate them — again, canonicalizing
/// both sides covers it, since canonicalization returns the on-disk
/// spelling. Spell both sides from the same normalization
/// (canonicalize both) when this answer guards a deny. One residual over-block
/// edge is deliberate: a `dir` that normalizes to no components (`.`) contains
/// every candidate of the same rootedness. Valid text folds U+017F to `s`,
/// U+212A to `k`, and U+0131 to `i`, then Unicode-lowercases. Non-Unicode
/// native components remain byte-for-byte distinct instead of being merged
/// through lossy UTF-8 conversion.
///
/// Parsing is the cost of every comparison here, so a caller that holds fixed
/// roots and many candidates (a deny list, an ingest gate) should parse the
/// roots once with [`parse_containment_path`] and compare with
/// [`ParsedPath::contains`] instead of re-parsing both sides of every pair.
///
/// ```
/// use codewhale_execpolicy::sensitive_paths::contains;
/// use std::path::Path;
///
/// // Containment is at a component boundary, not a string prefix:
/// assert!(contains(Path::new("/home/u"), Path::new("/home/u/notes")).unwrap());
/// assert!(!contains(Path::new("/home/u"), Path::new("/home/user/notes")).unwrap());
/// ```
pub fn contains(dir: &Path, candidate: &Path) -> Result<bool> {
    contains_with_case(dir, candidate, platform_paths_are_case_insensitive())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RealPathForMatching {
    root: Option<String>,
    components: Vec<OsString>,
}

/// A path parsed into the form [`contains`] compares: a normalized root plus
/// folded components. Parsing is the entire cost of a containment comparison,
/// so callers that compare many candidates against fixed roots (deny lists,
/// ingest gates) parse the roots once with [`parse_containment_path`] and
/// reuse them instead of re-parsing both sides of every pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPath {
    inner: RealPathForMatching,
    case_insensitive: bool,
}

impl ParsedPath {
    /// True when `candidate` is `self` itself or lives beneath it, at a strict
    /// component boundary — the parsed form of [`contains`]. Both sides must
    /// come from [`parse_containment_path`] (or the same [`contains`]-family
    /// entry point), so they share one case-folding flag; mixing flags would
    /// compare a folded path against an unfolded one.
    #[must_use]
    pub fn contains(&self, candidate: &ParsedPath) -> bool {
        debug_assert_eq!(
            self.case_insensitive, candidate.case_insensitive,
            "both ParsedPaths must come from the same case-folding flag"
        );
        self.inner.root == candidate.inner.root
            && candidate
                .inner
                .components
                .starts_with(&self.inner.components[..])
    }
}

/// Parse `path` into the form [`contains`] compares, under this platform's
/// case-folding flag (`true` on Windows and macOS, `false` elsewhere).
///
/// Errors exactly when [`contains`] would error for this spelling — empty,
/// traversing (`..`), drive-relative, current-drive-rooted, or an unsupported
/// Windows namespace — so `parse_containment_path(p).is_err()` is the
/// representability probe. The parse is pure: a spelling that parses here
/// parses identically for the life of the process, which is what makes a
/// cached [`ParsedPath`] safe to reuse. See [`contains`] for the comparison
/// semantics; this function does no filesystem access.
pub fn parse_containment_path(path: &Path) -> Result<ParsedPath> {
    let case_insensitive = platform_paths_are_case_insensitive();
    parse_real_path(path, case_insensitive)
        .map(|inner| ParsedPath {
            inner,
            case_insensitive,
        })
        .ok_or_else(|| anyhow::anyhow!("cannot compare an ambiguous or unsupported path"))
}

fn folded_string(value: &str, case_insensitive: bool) -> String {
    if !case_insensitive {
        return value.to_string();
    }
    value
        .chars()
        .map(|ch| match ch {
            '\u{017f}' => 's',
            '\u{212a}' => 'k',
            '\u{0131}' => 'i',
            ch => ch,
        })
        .collect::<String>()
        .to_lowercase()
}

fn folded_os_string(value: &OsStr, case_insensitive: bool) -> OsString {
    match value.to_str() {
        Some(text) => folded_string(text, case_insensitive).into(),
        None => value.to_os_string(),
    }
}

fn parse_windows_path(value: &str, case_insensitive: bool) -> Option<RealPathForMatching> {
    let (value, verbatim) = if let Some(rest) = value.strip_prefix(r"\\?\") {
        if let Some(unc) = rest.strip_prefix(r"UNC\") {
            (Cow::Owned(format!(r"\\{unc}")), true)
        } else if has_windows_drive_prefix(rest) && rest[2..].starts_with('\\') {
            (Cow::Borrowed(rest), true)
        } else {
            return None;
        }
    } else {
        (Cow::Borrowed(value), false)
    };
    let is_separator = |ch| ch == '\\' || (!verbatim && ch == '/');
    let is_separator_byte = |byte: &u8| is_separator(char::from(*byte));

    let (root, components) = if has_windows_drive_prefix(&value) {
        let rest = &value[2..];
        if !rest.as_bytes().first().is_some_and(is_separator_byte) {
            return None;
        }
        (
            Some(format!("{}:", value[..1].to_ascii_lowercase())),
            rest[1..].split(is_separator).collect::<Vec<_>>(),
        )
    } else if value
        .as_bytes()
        .get(..2)
        .is_some_and(|prefix| prefix.iter().all(is_separator_byte))
    {
        let mut parts = value[2..].split(is_separator);
        let server = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        if server.is_empty()
            || share.is_empty()
            || matches!(server, "." | "..")
            || matches!(share, "." | "..")
            || server.contains(':')
            || share.contains(':')
        {
            return None;
        }
        (
            Some(format!(
                "unc:{}/{}",
                folded_string(server, case_insensitive),
                folded_string(share, case_insensitive)
            )),
            parts.collect::<Vec<_>>(),
        )
    } else if value.as_bytes().first().is_some_and(is_separator_byte) {
        return None;
    } else {
        (None, value.split(is_separator).collect::<Vec<_>>())
    };

    let mut normalized = Vec::new();
    for component in components {
        match component {
            "" | "." => {}
            ".." => return None,
            component => {
                let file = component.split(':').next().unwrap_or_default();
                // An ADS suffix on a reserved name (`..:ads`, `.:ads`) must
                // not fold to a literal `..`/`.` component the comparison
                // cannot place — that yields a validated-but-dead rule.
                // NTFS cannot open these spellings, so rejecting is
                // fail-closed with no reachable loss.
                if file.is_empty() || file == "." || file == ".." {
                    return None;
                }
                normalized.push(OsString::from(folded_string(file, case_insensitive)));
            }
        }
    }
    Some(RealPathForMatching {
        root,
        components: normalized,
    })
}

fn parse_native_path(path: &Path, case_insensitive: bool) -> Option<RealPathForMatching> {
    let mut root = None;
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) => return None,
            Component::RootDir => root = Some("/".to_string()),
            Component::CurDir => {}
            Component::ParentDir => return None,
            Component::Normal(value) => {
                components.push(folded_os_string(value, case_insensitive));
            }
        }
    }
    Some(RealPathForMatching { root, components })
}

#[cfg(windows)]
fn parse_non_unicode_windows_path(
    path: &Path,
    case_insensitive: bool,
) -> Option<RealPathForMatching> {
    let mut root = None;
    let mut rooted = false;
    let mut components = Vec::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => {
                use std::path::Prefix;

                root = Some(match prefix.kind() {
                    Prefix::Disk(drive) | Prefix::VerbatimDisk(drive)
                        if drive.is_ascii_alphabetic() =>
                    {
                        format!("{}:", char::from(drive).to_ascii_lowercase())
                    }
                    Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
                        format!(
                            "unc:{}/{}",
                            folded_string(server.to_str()?, case_insensitive),
                            folded_string(share.to_str()?, case_insensitive)
                        )
                    }
                    _ => return None,
                });
            }
            Component::RootDir => {
                root.as_ref()?;
                rooted = true;
            }
            Component::CurDir => {}
            Component::ParentDir => return None,
            Component::Normal(value) => {
                use std::os::windows::ffi::{OsStrExt, OsStringExt};

                let file = value
                    .encode_wide()
                    .take_while(|unit| *unit != u16::from(b':'))
                    .collect::<Vec<_>>();
                if file.is_empty() {
                    return None;
                }
                let file = OsString::from_wide(&file);
                if file.as_os_str() == OsStr::new(".") || file.as_os_str() == OsStr::new("..") {
                    return None;
                }
                components.push(folded_os_string(&file, case_insensitive));
            }
        }
    }
    if root.is_some() && !rooted {
        return None;
    }
    Some(RealPathForMatching { root, components })
}

fn parse_real_path(path: &Path, case_insensitive: bool) -> Option<RealPathForMatching> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let Some(raw) = path.to_str() else {
        #[cfg(windows)]
        return parse_non_unicode_windows_path(path, case_insensitive);
        #[cfg(not(windows))]
        return parse_native_path(path, case_insensitive);
    };
    if cfg!(windows) || has_windows_drive_prefix(raw) || raw.starts_with(r"\\") {
        parse_windows_path(raw, case_insensitive)
    } else {
        parse_native_path(path, case_insensitive)
    }
}

fn contains_with_case(dir: &Path, candidate: &Path, case_insensitive: bool) -> Result<bool> {
    let dir = parse_real_path(dir, case_insensitive).map(|inner| ParsedPath {
        inner,
        case_insensitive,
    });
    let candidate = parse_real_path(candidate, case_insensitive).map(|inner| ParsedPath {
        inner,
        case_insensitive,
    });
    let (Some(dir), Some(candidate)) = (dir, candidate) else {
        bail!("cannot compare an ambiguous or unsupported path");
    };
    Ok(dir.contains(&candidate))
}

/// True when any single component of `path` is in [`SENSITIVE_COMPONENT_NAMES`].
///
/// This is the generic face of the ingest gate: it catches
/// `~/keys/id_rsa` and a nested `/srv/work/.ssh` that the home-rooted
/// spellings cannot express, wherever the home happens to be. Windows
/// separators and case fold with Windows semantics; native Unix backslashes
/// stay literal. Traversal, empty, drive-relative, current-drive-rooted, and
/// unsupported-namespace paths return an error so a deny caller can reject the
/// ambiguous path instead of allowing it as an ordinary non-match. Windows
/// alternate-data-stream suffixes are folded
/// to their underlying file component.
pub fn has_sensitive_component(path: &Path) -> Result<bool> {
    has_sensitive_component_with_case(path, platform_paths_are_case_insensitive())
}

fn has_sensitive_component_with_case(path: &Path, case_insensitive: bool) -> Result<bool> {
    let Some(parsed) = parse_real_path(path, case_insensitive) else {
        bail!("cannot inspect an ambiguous or unsupported path");
    };
    Ok(parsed.components.iter().any(|component| {
        SENSITIVE_COMPONENT_NAMES
            .iter()
            .any(|name| component == OsStr::new(name))
            || SENSITIVE_COMPONENT_PREFIXES
                .iter()
                .any(|prefix| component.as_encoded_bytes().starts_with(prefix.as_bytes()))
    }))
}

/// Builds the builtin-default safety ruleset from the inventory.
///
/// This is the first producer of [`crate::RulesetLayer::BuiltinDefault`] —
/// the layer existed so hosts could differentiate engine-provided policy from
/// their own agent/user layers, but nothing populated it. The returned
/// ruleset carries only hard denies: for every inventory path it denies ANY
/// command that names the path as a positional token (`* <path>` uses the
/// engine's middle wildcard to anchor on the tail) — the read face
/// (`cat /etc/shadow`), the destroy face (`rm -rf ~/.ssh`), and the
/// copy/upload faces that take the path as a bare positional argument
/// (`cp /etc/shadow /tmp/exfil`) alike. `cat /etc/shadow` and `rm -rf ~/.ssh`
/// are denied under every approval mode, including `Never`.
///
/// Only exact-token faces are expressible on the token channel: directory
/// entries get their bare, trailing-slash (`rm -rf /etc/ssh/` is a different
/// token), and glob (`rm /etc/ssh/*` is a literal token a model writes)
/// spellings, but a descendant like `/etc/ssh/sshd_config` still needs the
/// generated-corpus enumeration embedders carry today — or [`contains`] at a
/// call site that holds real paths. Home-relative entries are emitted only in
/// the `~/` spelling; `$HOME`-style, Windows, and resolved-home spellings are
/// further enumeration the same containment gap forces. Both enumerations
/// collapse once rule evaluation gains containment matching. The generic
/// POSIX faces of the source inventories are carried here; application-
/// specific stores remain embedder policy. The source ruleset's
/// Windows-native DPAPI credential dirs (`%appdata%\microsoft\credentials`
/// and its `protect`/`vault` siblings) stay in the embedder's Windows-native
/// list — env-var-relative spellings this home-relative inventory cannot
/// carry, and which that list continues to cover.
///
/// The token channel also keeps the engine's raw-token matching, so several
/// bypass families stay open here: kernel-normalized spellings of the same
/// path (`cat /etc//shadow`, `cat /etc/./shadow`, `cat /etc/ssh/../shadow`
/// are different tokens); paths glued into a larger token (`dd
/// if=/etc/shadow`, `curl -F file=@/etc/shadow`, the glued redirect `done
/// </etc/shadow`, an interpreter payload `python3 -c "open('/etc/shadow')"`);
/// remote specs (`scp host:~/.ssh/id_rsa .`); variable indirection
/// (`x=/etc/shadow; cat $x` — the expander models quoting and substitution
/// but deliberately leaves `$VAR` literal, so the indirection ships and the
/// shell resolves it); command-side glob expansion (`cat /etc/shado\[w\]` — a
/// real shell glob-resolves before exec, the matcher does not);
/// cwd-relative composition (`cd /etc && cat shadow`, `tar -C /etc -cf
/// x.tar shadow` — no token ever names an inventory spelling); and aliased
/// home spellings (`cat ~root/.bashrc` — its expansion is an inventory
/// face, but no rule names the alias). Command-native reads with no path
/// token at all (`getent shadow`) are outside a path inventory's scope
/// entirely. The crate's path parsing folds the first family, so callers
/// holding real paths via [`contains`] are covered; closing the rest on the
/// token channel is rule-evaluation work, not inventory work.
///
/// Nothing installs this ruleset globally. An embedder opts in with
/// [`crate::ExecPolicyEngine::with_rulesets`] or `add_ruleset`; `set_ruleset`
/// replaces a whole layer, so a second BuiltinDefault producer installing over
/// this one would evict it wholesale.
#[must_use]
pub fn builtin_safety_ruleset() -> Ruleset {
    let mut denied_prefixes = Vec::new();
    for prefix in SENSITIVE_ABSOLUTE_PREFIXES {
        let base = prefix.trim_end_matches('/');
        debug_assert!(
            !base.is_empty(),
            "inventory entry {prefix:?} normalizes to no path"
        );
        if base.is_empty() {
            // A wildcard-only rule would deny every command; skipping is the
            // safe release-mode behavior if an entry ever regresses.
            continue;
        }
        denied_prefixes.push(format!("* {base}"));
        if prefix.ends_with('/') {
            denied_prefixes.push(format!("* {prefix}"));
            denied_prefixes.push(format!("* {prefix}*"));
        }
    }
    for dir in SENSITIVE_DIRECTORY_NAMES {
        denied_prefixes.push(format!("* ~/{dir}"));
        denied_prefixes.push(format!("* ~/{dir}/"));
        denied_prefixes.push(format!("* ~/{dir}/*"));
    }
    for file in SENSITIVE_FILE_NAMES {
        denied_prefixes.push(format!("* ~/{file}"));
    }
    denied_prefixes.sort();
    denied_prefixes.dedup();
    Ruleset {
        denied_prefixes,
        ..Ruleset::builtin_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        AskForApproval, ExecApprovalRequirement, ExecPolicyContext, ExecPolicyEngine,
        PermissionAction, RulesetLayer, ToolAskRule,
    };

    fn ctx(command: &str) -> ExecPolicyContext<'_> {
        ExecPolicyContext {
            command,
            cwd: "/workspace",
            tool: Some("exec_shell"),
            path: None,
            ask_for_approval: AskForApproval::Never,
            sandbox_mode: Some("workspace-write"),
            workspace_roots: Vec::new(),
        }
    }

    #[test]
    fn inventory_is_non_empty_deduped_and_spotted() {
        for (name, list) in [
            ("directory names", SENSITIVE_DIRECTORY_NAMES),
            ("file names", SENSITIVE_FILE_NAMES),
            ("component names", SENSITIVE_COMPONENT_NAMES),
            ("absolute prefixes", SENSITIVE_ABSOLUTE_PREFIXES),
        ] {
            assert!(!list.is_empty(), "{name} inventory is empty");
            let mut sorted = list.to_vec();
            sorted.sort();
            sorted.dedup();
            assert_eq!(sorted.len(), list.len(), "{name} inventory has duplicates");
        }
        // Spot vectors from the generic source inventories.
        assert!(SENSITIVE_DIRECTORY_NAMES.contains(&".ssh"));
        assert!(SENSITIVE_DIRECTORY_NAMES.contains(&".config/gcloud"));
        assert!(SENSITIVE_FILE_NAMES.contains(&".ssh/id_rsa"));
        assert!(SENSITIVE_FILE_NAMES.contains(&".env"));
        assert!(SENSITIVE_ABSOLUTE_PREFIXES.contains(&"/etc/shadow"));
        assert!(SENSITIVE_ABSOLUTE_PREFIXES.contains(&"/proc/"));
        assert!(SENSITIVE_ABSOLUTE_PREFIXES.contains(&"/var/log/auth.log"));
        // The component face snapshots the ingest gate's component blocklist
        // (2026-10; see the const doc for the dated-snapshot caveat).
        assert!(SENSITIVE_COMPONENT_NAMES.contains(&"id_rsa"));
        assert!(SENSITIVE_COMPONENT_NAMES.contains(&".password-store"));
        assert!(!SENSITIVE_DIRECTORY_NAMES.contains(&".dws"));
        assert!(!SENSITIVE_DIRECTORY_NAMES.contains(&".tmeet"));
        assert!(!SENSITIVE_COMPONENT_NAMES.contains(&".dws"));
        assert!(!SENSITIVE_COMPONENT_NAMES.contains(&".tmeet"));
    }

    #[test]
    fn contains_respects_component_boundaries() {
        let cases: &[(&str, &str, bool)] = &[
            // A dir that normalizes to no components contains every candidate
            // of the same rootedness — the documented over-block edge.
            (".", "x", true),
            // Relative-to-relative compares by components alone.
            (".ssh", ".ssh/id_rsa", true),
            (".ssh", ".subdir/x", false),
            // Windows drive paths normalize identically on every host.
            ("C:/Users/u", "C:/Users/u/notes", true),
            ("C:/Users/u", "C:/Users/ursula/x", false),
            ("C:\\Users\\u", "C:\\Users\\u\\notes.txt", true),
            // Verbatim disk and UNC forms fold to their plain spellings.
            ("\\\\?\\C:\\Users\\u", "C:\\Users\\u\\notes", true),
            ("C:\\Users\\u", "\\\\?\\C:\\Users\\u\\notes.txt", true),
            ("\\\\?\\UNC\\server\\share", "\\\\server\\share\\x", true),
            // Forward slashes are literal filename characters in verbatim paths.
            ("\\\\?\\C:\\Users/u", "\\\\?\\C:\\Users/u\\notes", true),
            ("\\\\?\\C:\\Users/u", "C:\\Users\\u\\notes", false),
            // Case folds only where the platform's filesystem folds case.
            (
                "C:/etc/SSH",
                "C:/etc/ssh/x",
                platform_paths_are_case_insensitive(),
            ),
            // The drive-letter root folds on every host and under every flag:
            // `c:` and `C:` name the same volume wherever drives exist.
            ("C:/Users/u", "c:/Users/u/notes", true),
        ];
        for (dir, candidate, expected) in cases {
            assert_eq!(
                contains(Path::new(dir), Path::new(candidate)).unwrap(),
                *expected,
                "contains({dir:?}, {candidate:?})"
            );
        }
        for (dir, candidate) in [
            ("C:/home/u", "C:/home/u/../u2/x"),
            ("..", "C:/home/u"),
            ("C:foo", "C:foo/bar"),
            ("C:/home/u", ""),
        ] {
            assert!(
                contains(Path::new(dir), Path::new(candidate)).is_err(),
                "ambiguous containment must not look like a safe non-match: {dir:?}, {candidate:?}"
            );
        }

        // The folding flag drives the fold on every host — pin both arms so
        // a case-insensitive regression cannot hide behind a Linux CI run.
        assert!(
            contains_with_case(Path::new("C:/etc/SSH"), Path::new("C:/etc/ssh/x"), true).unwrap()
        );
        assert!(
            !contains_with_case(Path::new("C:/etc/SSH"), Path::new("C:/etc/ssh/x"), false).unwrap()
        );
        // The drive fold is unconditional — pinned under both flags so a
        // regression to flag-dependent folding cannot hide on either host.
        assert!(
            contains_with_case(Path::new("C:/Users/u"), Path::new("c:/Users/u/x"), true).unwrap()
        );
        assert!(
            contains_with_case(Path::new("C:/Users/u"), Path::new("c:/Users/u/x"), false).unwrap()
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn native_unix_contains_respects_component_boundaries() {
        let cases: &[(&str, &str, bool)] = &[
            ("/home/u", "/home/user/secrets", false),
            ("/home/u", "/home/u/notes", true),
            ("/home/u", "/home/u", true),
            ("/home/u/", "/home/u/x", true),
            ("/home/u", "/home", false),
            ("/etc/ssh", "/etc/ssh/sshd_config", true),
            ("/etc/./ssh", "/etc/ssh/x", true),
            ("/etc//ssh", "/etc/ssh/x", true),
            ("/home/u", ".ssh/id_rsa", false),
            (".ssh", "/home/u/.ssh/id_rsa", false),
            (".ssh", "/.ssh/id_rsa", false),
            (
                "/etc/SSH",
                "/etc/ssh/x",
                platform_paths_are_case_insensitive(),
            ),
        ];
        for (dir, candidate, expected) in cases {
            assert_eq!(
                contains(Path::new(dir), Path::new(candidate)).unwrap(),
                *expected,
                "contains({dir:?}, {candidate:?})"
            );
        }
        assert!(
            !contains(
                Path::new(r"\\server\share"),
                Path::new("/server/share/secret")
            )
            .unwrap()
        );
        assert!(
            !contains(
                Path::new(r"/tmp/root\child"),
                Path::new("/tmp/root/child/file")
            )
            .unwrap()
        );
    }

    #[test]
    fn unsupported_and_ambiguous_windows_namespaces_are_rejected() {
        for path in [
            r"\\?\Volume{12345678-1234-1234-1234-123456789abc}\secret",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\secret",
            r"\\?\C:relative",
            // An ADS suffix on a reserved name folds to a literal `..`/`.`
            // component the comparison cannot place — rejected rather than
            // installing a validated-but-dead rule.
            r"C:\keys\..:ads",
            r"C:\keys\.:ads",
            // UNC server validation: `.` names the device namespace, `..` is
            // not a server name; both spellings parse no further.
            r"\\.\pipe\x",
            r"\\..\share",
        ] {
            assert!(
                contains(Path::new(path), Path::new(path)).is_err(),
                "{path:?}"
            );
            assert!(
                has_sensitive_component(Path::new(path)).is_err(),
                "{path:?}"
            );
        }
        for path in [r"\Windows\System32", "/Windows/System32"] {
            assert!(
                parse_windows_path(path, true).is_none(),
                "current-drive-rooted path must be ambiguous on every host: {path:?}"
            );
        }
        #[cfg(windows)]
        for path in [r"\Windows\System32", "/Windows/System32"] {
            assert!(
                contains(Path::new(path), Path::new(path)).is_err(),
                "{path:?}"
            );
        }
    }

    #[test]
    fn unicode_inventory_folding_matches_the_source_gate() {
        assert_eq!(folded_string("\u{017f}\u{212a}\u{0131}ABC", true), "skiabc");
        for path in [".\u{017f}sh/config", ".\u{212a}ube/config", "\u{0131}d_rsa"] {
            assert!(
                has_sensitive_component_with_case(Path::new(path), true).unwrap(),
                "source-gate fold must match {path:?}"
            );
            assert!(
                !has_sensitive_component_with_case(Path::new(path), false).unwrap(),
                "case-sensitive comparison must retain {path:?}"
            );
        }
        assert!(
            contains_with_case(
                Path::new("C:/Users/.ssh"),
                Path::new("C:/Users/.\u{017f}sh/id_rsa"),
                true,
            )
            .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_native_components_do_not_merge_through_lossy_folding() {
        use std::os::unix::ffi::OsStringExt;

        let first = std::path::PathBuf::from(OsString::from_vec(vec![0xff]));
        let second = std::path::PathBuf::from(OsString::from_vec(vec![0xfe]));
        assert!(!contains_with_case(&first, &second, true).unwrap());
        assert!(contains_with_case(&first, &first.join("child"), true).unwrap());

        let env = std::path::PathBuf::from(OsString::from_vec(b".env.\xff".to_vec()));
        assert!(has_sensitive_component_with_case(&env, true).unwrap());
    }

    #[cfg(windows)]
    #[test]
    fn non_unicode_windows_components_strip_ads_suffixes() {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        let mut root = OsStr::new(r"C:\keys\").encode_wide().collect::<Vec<_>>();
        root.push(0xd800);
        let root = std::path::PathBuf::from(OsString::from_wide(&root));
        let candidate = root.join(r"id_rsa::$DATA");

        assert!(contains_with_case(&root, &candidate, true).unwrap());
        assert!(has_sensitive_component_with_case(&candidate, true).unwrap());
    }

    #[test]
    fn sensitive_components_match_anywhere_in_a_path() {
        // The face the ingest gate carries and the home-rooted spellings in
        // SENSITIVE_FILE_NAMES cannot express.
        let cases: &[(&str, bool)] = &[
            ("~/keys/id_rsa", true),
            ("srv/work/.ssh/config", true),
            ("~/notes/credentials.json", true),
            ("id_rsa", true),
            // The generic component faces of environment and tool credentials.
            ("srv/app/.env", true),
            ("srv/app/.env.local", true),
            ("srv/app/.envrc", true),
            ("srv/app/.git-credentials", true),
            ("srv/app/.netrc", true),
            ("srv/app/.pgpass", true),
            ("srv/app/.npmrc", true),
            (r"C:\keys\id_rsa::$DATA", true),
            // Embedder-specific stores are not generic Codewhale policy.
            ("srv/work/.dws/state", false),
            ("notes/.tmeet/x", false),
            // Whole-component equality only.
            ("~/keys/id_rsa_backup", false),
            ("~/notes/id_ring", false),
            // Absolute-prefix faces cover /etc/shadow, not the component face.
            ("etc/shadow", false),
        ];
        for (path, expected) in cases {
            assert_eq!(
                has_sensitive_component(Path::new(path)).unwrap(),
                *expected,
                "has_sensitive_component({path:?})"
            );
        }
        for path in ["~/.ssh/../id_rsa", "", "C:relative"] {
            assert!(
                has_sensitive_component(Path::new(path)).is_err(),
                "ambiguous input must not look safe: {path:?}"
            );
        }

        // A backslash in a real Unix filename is not a component separator.
        #[cfg(not(windows))]
        assert!(!has_sensitive_component(Path::new(r"/tmp/reports\.env")).unwrap());

        // The component face folds case where the platform folds case.
        assert!(has_sensitive_component_with_case(Path::new("C:\\Keys\\ID_RSA"), true).unwrap());
        assert!(!has_sensitive_component_with_case(Path::new("C:\\Keys\\ID_RSA"), false).unwrap());
    }

    #[test]
    fn builtin_ruleset_targets_the_builtin_layer_and_denies_representative_commands() {
        let ruleset = builtin_safety_ruleset();
        assert_eq!(ruleset.layer, RulesetLayer::BuiltinDefault);
        assert!(ruleset.trusted_prefixes.is_empty());
        assert!(ruleset.ask_rules.is_empty());
        assert!(!ruleset.denied_prefixes.is_empty());

        let engine = ExecPolicyEngine::with_rulesets(vec![ruleset]);
        for command in [
            "cat /etc/shadow",
            "sudo cat /etc/shadow",
            "rm -rf ~/.ssh",
            "rm -rf ~/.ssh/",
            // The absolute trailing-slash and glob faces of a directory entry.
            "rm -rf /etc/ssh/",
            "rm /etc/ssh/*",
            // The same faces for /root/, plus the home-rooted FILE face: each
            // inventory entry must yield real deny rules, so a generator
            // regression (dropped `~/`, lost slash) cannot ship green.
            "rm -rf /root/",
            "rm /root/*",
            "cat ~/.netrc",
            "cat ~/.env",
            "cat /var/log/auth.log",
            "cp /etc/shadow /tmp/exfil",
            "grep root /etc/shadow",
            // Deny matching must survive a benign leading segment.
            "ls && cat /etc/shadow",
        ] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                !decision.allow
                    && matches!(
                        decision.requirement,
                        ExecApprovalRequirement::Forbidden { .. }
                    ),
                "{command} must be hard-denied: {decision:?}"
            );
        }
        // The deny matcher lowercases, like every other prefix rule.
        let decision = engine.check(ctx("CAT /ETC/SHADOW")).unwrap();
        assert!(!decision.allow, "case-spelled sensitive path: {decision:?}");
    }

    #[test]
    fn no_allowance_at_another_layer_can_un_deny_the_builtin_set() {
        // A user-layer trusted prefix AND a typed allow rule both name
        // `cat /etc/shadow`; the module doc's "deny always wins across
        // layers" says neither may un-deny the builtin ruleset.
        let user_allowance = Ruleset::user(vec!["cat /etc/shadow".to_string()], Vec::new())
            .with_ask_rules(vec![ToolAskRule {
                action: PermissionAction::Allow,
                ..ToolAskRule::exec_shell("cat /etc/shadow")
            }]);
        let engine =
            ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset(), user_allowance]);
        let decision = engine.check(ctx("cat /etc/shadow")).unwrap();
        assert!(
            matches!(
                decision.requirement,
                ExecApprovalRequirement::Forbidden { .. }
            ),
            "user-layer allowance must not un-deny the builtin deny: {decision:?}"
        );
    }

    #[test]
    fn builtin_ruleset_enumerates_every_inventory_entry() {
        // Every entry must yield its token faces, so a generator regression
        // (dropped `~/`, lost slash, missing glob face) cannot ship green.
        let denied = &builtin_safety_ruleset().denied_prefixes;
        // Every face above must also survive dedup: the generator sorts and
        // dedups its output, so a regression emitting duplicates shows here.
        let mut sorted = denied.clone();
        sorted.sort();
        sorted.dedup();
        assert_eq!(sorted.len(), denied.len(), "ruleset output must be deduped");
        for prefix in SENSITIVE_ABSOLUTE_PREFIXES {
            let base = prefix.trim_end_matches('/');
            assert!(
                denied.contains(&format!("* {base}")),
                "bare face missing for {prefix:?}"
            );
            if prefix.ends_with('/') {
                assert!(
                    denied.contains(&format!("* {prefix}")),
                    "trailing-slash face missing for {prefix:?}"
                );
                assert!(
                    denied.contains(&format!("* {prefix}*")),
                    "glob face missing for {prefix:?}"
                );
            }
        }
        for dir in SENSITIVE_DIRECTORY_NAMES {
            for face in [
                format!("* ~/{dir}"),
                format!("* ~/{dir}/"),
                format!("* ~/{dir}/*"),
            ] {
                assert!(denied.contains(&face), "directory face missing: {face:?}");
            }
        }
        for file in SENSITIVE_FILE_NAMES {
            assert!(
                denied.contains(&format!("* ~/{file}")),
                "file face missing for {file:?}"
            );
        }
    }

    #[test]
    fn component_face_and_directory_inventory_agree_on_bare_names() {
        // Every bare directory on the component face is carried in the
        // directory inventory at its home-root spelling, and every
        // single-component directory except `.azure` rides the component
        // face — `.azure` is ruleset-face only, because the ingest gate's
        // component blocklist does not name it. Pinned in both directions so
        // drift across the two generic faces cannot ship silently.
        for name in SENSITIVE_DIRECTORY_NAMES {
            if !name.contains('/') && *name != ".azure" {
                assert!(
                    SENSITIVE_COMPONENT_NAMES.contains(name),
                    "{name:?} is a single-component directory missing from SENSITIVE_COMPONENT_NAMES"
                );
            }
        }
        assert!(!SENSITIVE_COMPONENT_NAMES.contains(&".azure"));
        for name in [
            "credentials.json",
            ".env",
            ".envrc",
            ".git-credentials",
            ".netrc",
            ".pgpass",
            ".npmrc",
        ] {
            assert!(
                SENSITIVE_COMPONENT_NAMES.contains(&name),
                "{name:?} is missing from the source gate's component face"
            );
        }
        assert!(SENSITIVE_COMPONENT_PREFIXES.contains(&".env."));
    }

    #[test]
    fn no_approval_mode_weakens_the_builtin_denies() {
        // The deny scan returns Forbidden before any mode logic runs; pin the
        // builtin ruleset against every mode, not just the Never fast path.
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        let modes = [
            AskForApproval::Never,
            AskForApproval::UnlessTrusted,
            AskForApproval::OnRequest,
            AskForApproval::OnFailure,
            AskForApproval::Reject {
                sandbox_approval: false,
                rules: false,
                mcp_elicitations: false,
            },
        ];
        for mode in modes {
            let mut context = ctx("cat /etc/shadow");
            context.ask_for_approval = mode.clone();
            let decision = engine.check(context).unwrap();
            assert!(
                matches!(
                    decision.requirement,
                    ExecApprovalRequirement::Forbidden { .. }
                ),
                "mode {mode:?} must not weaken the builtin deny: {decision:?}"
            );
        }
    }

    #[test]
    fn builtin_ruleset_leaves_innocuous_commands_alone() {
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        // Under `Never` an unmatched command runs with no prompt at all, so
        // "allowed" here really means the deny scan found nothing.
        for command in [
            "ls /tmp",
            "echo hello",
            "cat README.md",
            "git status",
            "cat ~/.dws/state",
            "cat ~/.tmeet/state",
        ] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                decision.allow && !decision.requires_approval,
                "{command} must run cleanly: {decision:?}"
            );
        }
    }
}
