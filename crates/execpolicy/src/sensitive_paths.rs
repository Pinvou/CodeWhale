//! Canonical sensitive-path inventory and the builtin safety ruleset.
//!
//! This module is the shared inventory target for the generic sensitive-path
//! faces embedders otherwise hand-maintain in parallel: historically the
//! motivating embedder carried the same credential/system path list in three
//! places (an ingest-gate component blocklist, a generated hard-deny ruleset,
//! and the hook both migrated from, later folded into the ruleset) with live
//! drift between the surviving two. Its generic entries live here once as a
//! snapshot; `crates/tui/src/sandbox/read_guard.rs` consumes the generic
//! directory, file, tail, and absolute-prefix constants for its built-in
//! defaults and consumes the shared containment parser through
//! [`parse_containment_path`] and [`ParsedPath::contains`]. The component
//! face ([`SENSITIVE_COMPONENT_NAMES`]) and `has_sensitive_component` remain
//! exec-token-channel/embedder API: the read guard matches whole subtrees,
//! not components, and does not install component-anywhere faces.
//! `builtin_safety_ruleset` remains opt-in and has no in-tree installer, so
//! full embedder adoption is still consumer-side.
//!
//! Scope: these are the generic POSIX-path faces of those inventories, not
//! every sensitive-path list in the tree and not application-specific stores.
//! Embedders own entries such as their own credential directories.
//! `read_guard` also keeps its extra defaults — home-rooted generic faces not
//! expressed by the directory/file/tail/absolute-prefix constants, plus
//! sandbox-specific stores such as macOS keychains and browser profiles — and
//! excludes `/proc/` and `/sys/` from its OS-workspace masks. That
//! containment parser is a deliberate fork of
//! `parse_path_for_matching_with_case` in `lib.rs` (the rule channel's
//! matcher): that one is `&str`-only, trims surrounding whitespace, folds every
//! backslash to a separator, and treats an unmatched spelling as a plain
//! non-match, while containment needs verbatim/UNC/volume awareness,
//! non-Unicode components, and a fail-closed `Err` on ambiguous spellings.
//! The two channels also fold differently: the rule channel folds ASCII-only
//! (`to_ascii_lowercase`), while containment applies the platform fold table
//! documented on [`ParsedPath::contains`] (U+017F/U+0131/U+03C2/U+00B5 plus
//! full `to_lowercase`); non-ASCII spellings therefore compare differently
//! across the channels on a case-insensitive host.
//! Containment also does not trim surrounding whitespace, and Windows-shaped
//! spellings are parsed under Windows rules on every host (so a Unix relative
//! filename shaped like `C:foo` or starting `\\` is treated as a Windows path
//! spelling; `read_guard` absolutizes before parsing). Neither channel adds
//! dependencies on purpose: the compat-fold subset and the two small lexers
//! are pinned by tests, and a security matcher should not grow
//! parsing-framework surface (and supply chain) for what it saves.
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
/// [`builtin_safety_ruleset`] emits exact-token rules for these under `~/`
/// (bare, trailing-slash, and literal glob-token spellings), and
/// callers holding real paths use [`contains`] with the concrete root. The
/// bare-directory members of [`SENSITIVE_COMPONENT_NAMES`] are carried here
/// too, at their home-root spelling.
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
    // gcloud as a bare directory name (source gate carries it as a component
    // too; the directory face keeps `~/gcloud` alongside the standard config).
    "gcloud",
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
    // Git metadata (remotes can embed credentials; config/hooks are sensitive).
    ".git",
    // minikube cluster credentials (ca.key, client.key, profile config).
    ".minikube",
];

/// Files whose content is itself a credential, as home-relative paths.
///
/// Entries under a directory name from [`SENSITIVE_DIRECTORY_NAMES`] are that
/// directory's well-known children; bare entries live at the home root.
/// Several entries (`.envrc`, `.git-credentials`, `.netrc`, `.pgpass`,
/// `.npmrc`, `credentials.json`, `.env`) are exact members of
/// [`SENSITIVE_COMPONENT_NAMES`] — the ingest gate's component-anywhere face —
/// listed here at their home-root spelling; prefixed entries such as
/// `.ssh/id_rsa` overlap that face by basename (`id_rsa`).
pub const SENSITIVE_FILE_NAMES: &[&str] = &[
    // OpenSSH private keys, one per algorithm (including FIDO/SK keys).
    ".ssh/id_rsa",
    ".ssh/id_ed25519",
    ".ssh/id_ed25519_sk",
    ".ssh/id_ecdsa",
    ".ssh/id_ecdsa_sk",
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
/// too. [`SENSITIVE_COMPONENT_SUFFIXES`], [`SENSITIVE_COMPONENT_PREFIXES`], and
/// [`SENSITIVE_PATH_TAILS`] cover the adjacent naming faces. See
/// [`has_sensitive_component`] for the check.
///
/// This list snapshots the generic entries of the ingest gate's component
/// blocklist as of 2026-12; embedder-specific stores from the generated
/// hard-deny ruleset (`.dws`, `.tmeet`) stay embedder policy. Reconcile
/// against the live gate before extending either face.
pub const SENSITIVE_COMPONENT_NAMES: &[&str] = &[
    // Bare directory names: the component faces of SENSITIVE_DIRECTORY_NAMES.
    ".ssh",
    ".gnupg",
    ".aws",
    ".docker",
    ".kube",
    ".password-store",
    ".azure",
    ".git",
    ".minikube",
    // SSH private-key basenames: keys live wherever the user keeps them, so
    // the ingest gate matches the basename anywhere, not just under ~/.ssh.
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "id_ed25519_sk",
    "id_ecdsa_sk",
    // Credential file names sensitive as a component anywhere.
    "credentials.json",
    "credentials.toml",
    "credentials.db",
    "credentials.tfrc.json",
    "application_default_credentials.json",
    "msal_token_cache.json",
    "accessTokens.json",
    "rclone.conf",
    ".env",
    ".envrc",
    ".git-credentials",
    ".gitconfig",
    ".gitcookies",
    ".netrc",
    "_netrc",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".vault-token",
    ".s3cfg",
    ".boto",
    ".my.cnf",
    ".msmtprc",
    ".yarnrc",
    ".yarnrc.yml",
    ".authinfo",
    ".authinfo.gpg",
    ".wgetrc",
    ".curlrc",
    "_curlrc",
    ".hgrc",
    "gcloud",
    "adbkey",
];

/// Component suffixes that make credential files sensitive wherever they
/// appear (`production.env`, `config.env`). Mirrors the embedder gate's `.env`
/// suffix face; `.env` exact and `.env.*` prefix faces are separate above.
/// This generic face intentionally has no placeholder carve-out: the source
/// ingest gate blocks `sample.env` and `.env.example` too, while
/// `read_guard`'s own `.env` filename rule leaves documented placeholders
/// readable.
pub const SENSITIVE_COMPONENT_SUFFIXES: &[&str] = &[".env"];

/// Component prefixes that make environment-specific credential files
/// sensitive wherever they appear (`<project>/.env.local`). The source gate
/// deliberately applies this broadly (`.env.example` included); callers that
/// want the placeholder carve-out use the read-guard filename rule instead.
pub const SENSITIVE_COMPONENT_PREFIXES: &[&str] = &[".env."];

/// Directory-scoped credential tails: a path is sensitive when its trailing
/// components equal one of these sequences (e.g.
/// `.config/gh/hosts.yml`, `.m2/settings.xml`). Mirrors the embedder gate's
/// directory-scoped face without matching an innocent same-named file at the
/// workspace root.
pub const SENSITIVE_PATH_TAILS: &[&[&str]] = &[
    &[".config", "gh", "hosts.yml"],
    &[".m2", "settings.xml"],
    &[".config", "sops", "age", "keys.txt"],
    &[".config", "google-chrome", "Local State"],
    &[".config", "chromium", "Local State"],
    &[".config", "git", "credentials"],
    &[".config", "git", "config"],
    &[".gradle", "gradle.properties"],
    &[".config", "containers", "auth.json"],
    &[".android", "debug.keystore"],
];

/// Absolute path prefixes outside any home that must not be touched.
///
/// An entry ending in `/` is a directory prefix: its whole subtree is
/// sensitive to [`contains`]. The ruleset channel only emits the bare,
/// trailing-slash, and literal glob-token spellings (see
/// [`builtin_safety_ruleset`]), so a descendant like `/proc/self/environ`
/// still needs containment matching or corpus enumeration. A slash-less entry
/// is exact-token on this crate's channels — the embedder's component-prefix
/// wildcard families (`/etc/shadow.*`, `/etc/gshadow.*`, `/etc/sudoers.*`,
/// `/var/log/auth.log*`, `/etc/security/opasswd*`) cannot be expressed by
/// this module's lexical containment or token rules and stay embedder-side;
/// `/var/root/`, the literal `~` editor-backup spellings, and the exact
/// `/etc/security/opasswd` base spelling are included. Those backup faces are
/// absolute system spellings only: a home-relative backup is covered when it
/// sits under an inventoried directory (`~/.ssh/id_rsa.bak` under the `.ssh`
/// face), not by name alone. This list is a
/// snapshot of the generic POSIX faces as of 2026-12; reconcile against the
/// live embedder gate before extending.
pub const SENSITIVE_ABSOLUTE_PREFIXES: &[&str] = &[
    // Login password hashes; "-", ".bak", and "~" are the editor/aging backups.
    "/etc/shadow",
    "/etc/shadow-",
    "/etc/shadow.bak",
    "/etc/shadow~",
    // Group password hashes (same root-only exposure as shadow).
    "/etc/gshadow",
    "/etc/gshadow-",
    "/etc/gshadow.bak",
    "/etc/gshadow~",
    // sudo policy; "-", ".bak", and "~" backups, plus the arbitrary-named fragments directory.
    "/etc/sudoers",
    "/etc/sudoers-",
    "/etc/sudoers.bak",
    "/etc/sudoers~",
    "/etc/sudoers.d/",
    // Host keys and sshd configuration.
    "/etc/ssh/",
    // The root account's whole home is privileged ground (Linux and macOS).
    "/root/",
    "/var/root/",
    // pam_unix password history; the `.old`/`.bak` backup family stays
    // embedder-side (the embedder gate carries `/etc/security/opasswd*`).
    "/etc/security/opasswd",
    // Auth logs: the base spelling from the source inventories plus the
    // primary Debian/Ubuntu rotation target; higher rotations (`auth.log.N`)
    // remain enumeration — on the token channel because the spelling is a
    // different token, and on a subtree consumer like `read_guard` because
    // component-boundary containment of `/var/log/auth` does not cover
    // `auth.log.1` either. The same enumeration limit applies to the
    // `.old`/`.pacnew`-style backup families of the other entries.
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
/// This relation includes the macOS alias-prefix fallback (`/System`
/// contains firmlink-folded `/Users` descendants), which is what a deny
/// root wants. A caller that SUBTRACTS — deny-list exemptions — must use
/// [`ParsedPath::contains_strict`] instead: an alias-prefix exemption would
/// otherwise disarm unrelated defaults.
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
/// literal filename character — except that Windows-shaped spellings
/// (`C:...` or leading `\\`) are routed to the Windows parser on every host,
/// so a Unix relative filename shaped that way is not a literal path here.
/// `.` components collapse, and case folds only on platforms whose filesystems
/// fold case (Windows, default macOS), except the drive-letter root, which is
/// lowercased on every host. On macOS, known firmlink roots spelled under
/// `/System/Volumes/Data/<root>/...` fold to `/<root>/...` so data-volume
/// spellings compare equal to their firmlinked root, while an alias-prefix
/// directory (`/System`, `/System/Volumes`, `/System/Volumes/Data`) still
/// contains those folded candidates. A `..` component, an
/// empty path, a drive-relative or current-drive-rooted Windows path,
/// malformed UNC/verbatim spellings, and unsupported Windows namespaces
/// return an error rather than being mistaken for a safe non-match (on
/// non-Windows hosts, a current-drive-rooted Windows spelling is simply a
/// native Unix path). A relative `dir` and an absolute `candidate` (or vice
/// versa) never contain one another.
///
/// Verbatim disk, volume-GUID, and UNC forms are folded before comparison —
/// `\\?\C:\Users\u` loses its `\\?\` prefix, `\\?\Volume{GUID}\x` becomes a
/// `vol:guid` root, and `\\?\UNC\server\share` becomes `\\server\share` —
/// so a `std::fs::canonicalize` result (including volume-GUID paths for
/// folder-mounted volumes) and its plain spelling compare equal. Only
/// backslashes separate verbatim components in representable spellings;
/// forward slashes there are literal, and a non-Unicode verbatim spelling
/// containing `/` is rejected instead of split differently. What lexical
/// comparison still cannot see: Win32 strips trailing dots and spaces,
/// resolves 8.3 short names at the filesystem layer, and reserves device
/// names (`CON`, `NUL`, `COM1`…), which this comparison treats as ordinary
/// components — a spelling that names a device can never read a directory
/// entry, so treating them literally never fails a deny open.
/// Compatibility spellings that fold to ASCII only via full case folding
/// (`ﬁ` to `fi`, `ß` to `ss`) also compare distinct here, though a
/// case-insensitive volume may equate them — again, canonicalizing both sides
/// covers it, since canonicalization returns the on-disk spelling. The
/// reverse face also exists: full `to_lowercase` merges a few letterlike
/// pairs NTFS `$UpCase` keeps distinct (U+2126 omega with omega, U+212B
/// angstrom with a-ring, U+1E9E capital sharp s with sharp s, U+212A Kelvin
/// sign with `k`/`K`, and İ with `i` + combining dot), so those variants
/// over-match each other here. The
/// inventory is pure ASCII, so this can only over-block a deny side; it
/// matters for an exemption spelled with one variant of such a pair, which
/// would over-subtract its twin. Spell both
/// sides from the same normalization (canonicalize both) when this answer
/// guards a deny. One residual over-block edge is deliberate: a `dir` that
/// normalizes to no components (`.`) contains every candidate of the same
/// rootedness. Valid text Unicode-lowercases and folds U+017F to `s`,
/// U+0131 to `i`, final sigma (U+03C2) to sigma, and micro sign (U+00B5) to
/// Greek mu; U+212A lowercases to `k`. U+0130 (İ) lowercases to `i` plus a
/// combining dot, so it compares distinct from `i` and `I` here — a stricter
/// class than NTFS folding draws, never a looser one. Non-Unicode native components remain
/// byte-for-byte distinct instead of being merged through lossy UTF-8
/// conversion, and are not case-folded. A non-Unicode component under a
/// volume-GUID verbatim path is rejected fail-closed (the Windows canonical
/// spelling without non-Unicode components is representable). A bare
/// verbatim-UNC share root on the non-Unicode channel (`\\?\UNC\s\share`
/// with no trailing separator or descendant) is rejected as well: std emits
/// no root component for that shape, so the wide parser reports it
/// unrepresentable while the identical UTF-8 spelling parses — a
/// fail-closed over-block face, disclosed for completeness. A lowercase
/// verbatim-UNC spelling (`\\?\unc\s\share`) is rejected fail-closed on the
/// non-Unicode channel too: std matches the literal `UNC\` prefix
/// case-sensitively there, so the spelling parses as a generic verbatim
/// prefix, while the UTF-8 channel folds the UNC token case-insensitively —
/// asymmetric with that fold, again a fail-closed over-block, disclosed for
/// completeness. A spelling
/// padded with leading blanks in front of a Windows drive, UNC, or a
/// rooted shape (backslash- or forward-slash-rooted: ` \x`, ` /etc/shadow`)
/// is rejected fail-closed — the forward-slash forms are ordinary native
/// relative paths on Unix, so this deliberately over-blocks a relative name
/// with a leading blank: some sources
/// report Win32 normalization skips the blanks before path classification
/// (unverified from a POSIX host — Wine and ReactOS classify the raw
/// spelling, blanks included), so the padded spelling is treated as
/// ambiguous rather than a literal relative name. That rejection is
/// deliberate fail-closed hardening, not a verified bypass.
///
/// On Windows, a drive-rooted rule also does not see alternate-volume
/// spellings of the same files: an admin-share or mapped-drive alias
/// (`\\localhost\c$\Users\u\...`, `\\?\UNC\localhost\c$\...`,
/// a `subst`/mapped drive letter for `C:`, or a volume-GUID spelling
/// `\\?\Volume{guid}\...` of a drive-lettered volume) parses to a different
/// root (`unc:localhost/c$`, `z:`, `vol:{guid}`), so containment never
/// matches while the OS opens the same file. Keep rule roots and candidate
/// roots on the same volume — canonicalizing both sides yields the on-disk
/// spelling — and treat alias roots as their own family when authoring deny
/// roots.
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
/// // Containment is at a component boundary, not a string prefix. A
/// // Windows-style drive spelling compares identically on every host:
/// assert!(contains(Path::new("C:/home/u"), Path::new("C:/home/u/notes")).unwrap());
/// assert!(!contains(Path::new("C:/home/u"), Path::new("C:/home/user/notes")).unwrap());
/// ```
pub fn contains(dir: &Path, candidate: &Path) -> Result<bool> {
    contains_with_case(dir, candidate, platform_paths_are_case_insensitive())
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RealPathForMatching {
    root: Option<String>,
    components: Vec<OsString>,
    /// True for a macOS native path that is a proper prefix of the
    /// `/System/Volumes/Data` firmlink prefix (`/System`,
    /// `/System/Volumes`, `/System/Volumes/Data` itself). Those directories
    /// lexically contain data-volume paths whose parsed components folded
    /// away the alias prefix, so [`ParsedPath::contains`] must also match
    /// firmlink-root candidates against them.
    macos_data_volume_prefix: bool,
    /// For a macOS data-volume path that is an unfurled proper ancestor of one
    /// or more firmlink roots (e.g. `/System/Volumes/Data/System/Library` or
    /// `/System/Volumes/Data/usr`), the `/System/Volumes/Data`-relative
    /// components such as `["system", "library"]`. Its folded descendants
    /// start with a firmlink root extending this prefix.
    macos_data_volume_ancestor: Option<Vec<OsString>>,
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
        if self.contains_components(candidate) {
            return true;
        }
        if self.inner.root.as_deref() != Some("/") || candidate.inner.root.as_deref() != Some("/") {
            return false;
        }
        if self.inner.macos_data_volume_prefix
            && is_firmlink_root_prefix(&candidate.inner.components, self.case_insensitive)
        {
            return true;
        }
        self.inner
            .macos_data_volume_ancestor
            .as_deref()
            .is_some_and(|prefix| {
                firmlink_root_descends_from_prefix(
                    prefix,
                    &candidate.inner.components,
                    self.case_insensitive,
                )
            })
    }

    /// Like [`Self::contains`], but without the macOS alias-prefix fallback
    /// that makes `/System`, `/System/Volumes`, and `/System/Volumes/Data`
    /// contain every folded firmlink-root candidate. Subtract-only callers
    /// (deny-list exemptions) use this strict relation: an exemption for an
    /// alias-prefix ancestor must not subtract unrelated defaults such as
    /// `~/.ssh` or `/etc/sudoers`. "Strict" means no alias fallback — the
    /// relation is still equality-inclusive (plain prefix matching), not a
    /// proper-prefix relation, so an exemption equal to a default root
    /// disarms exactly that root.
    #[must_use]
    pub fn contains_strict(&self, candidate: &ParsedPath) -> bool {
        debug_assert_eq!(
            self.case_insensitive, candidate.case_insensitive,
            "both ParsedPaths must come from the same case-folding flag"
        );
        self.contains_components(candidate)
    }

    fn contains_components(&self, candidate: &ParsedPath) -> bool {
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
/// traversing (`..`), drive-relative or current-drive-rooted Windows paths,
/// malformed UNC/verbatim spellings, or an unsupported Windows namespace (on
/// non-Windows hosts a Windows-only spelling the routing classifies as a
/// native Unix path instead follows the native rules) — so
/// `parse_containment_path(p).is_err()` is the representability probe. The
/// parse is pure: a spelling that parses here parses identically for the life
/// of the process, which is what makes a cached [`ParsedPath`] safe to reuse.
/// See [`contains`] for the comparison semantics; this function does no
/// filesystem access.
pub fn parse_containment_path(path: &Path) -> Result<ParsedPath> {
    parse_containment_path_with_case(path, platform_paths_are_case_insensitive()).ok_or_else(|| {
        anyhow::anyhow!(
            "cannot compare an ambiguous or unsupported path: {}",
            path.display()
        )
    })
}

fn parse_containment_path_with_case(path: &Path, case_insensitive: bool) -> Option<ParsedPath> {
    parse_real_path(path, case_insensitive).map(|inner| ParsedPath {
        inner,
        case_insensitive,
    })
}

/// The case-fold class of NTFS/APFS-style filesystems: Unicode simple
/// lowercasing plus the compat folds (`ſ`→`s`, `ı`→`i`, final sigma→`σ`,
/// micro sign→`μ`) those filesystems apply and plain lowercasing does not.
/// Crate-internal shared helper so the exec channel's command normalization
/// folds the SAME class the containment channel folds — two consumers of
/// one inventory must not disagree about how a spelling reaches the OS.
pub(crate) fn folded_string(value: &str, case_insensitive: bool) -> String {
    if !case_insensitive {
        return value.to_string();
    }
    let lowered = value.to_lowercase();
    let needs_compat_fold = lowered
        .chars()
        .any(|ch| matches!(ch, '\u{017f}' | '\u{0131}' | '\u{03c2}' | '\u{00b5}'));
    if !needs_compat_fold {
        return lowered;
    }
    lowered
        .chars()
        .map(|ch| match ch {
            // Long s and dotless i are case-folded by NTFS/APFS-style folds
            // but not by Unicode simple lowercasing.
            '\u{017f}' => 's',
            '\u{0131}' => 'i',
            // Final sigma and micro sign fold to their ordinary Greek forms.
            '\u{03c2}' => '\u{03c3}',
            '\u{00b5}' => '\u{03bc}',
            ch => ch,
        })
        .collect()
}

/// Component equality under the active folding flag. Parsed components are
/// already folded when `case_insensitive`; expected inventory strings may
/// themselves contain mixed case (`accessTokens.json`, `Local State`), so
/// they must be folded the same way before comparing.
fn component_matches(component: &OsStr, expected: &str, case_insensitive: bool) -> bool {
    if !case_insensitive {
        return component == OsStr::new(expected);
    }
    component
        .to_str()
        .is_some_and(|text| text == folded_string(expected, case_insensitive))
}

/// The non-Unicode arm compares bytes. Folding matters on the *component*
/// side even though `expected` is pure ASCII: on a case-insensitive volume a
/// non-Unicode name spelled `.ENV.` + invalid UTF-8 is the same file as its
/// `.env.` twin, so a byte-verbatim comparison would let that crafted
/// spelling escape the `.env`/`.env.*` faces entirely. `expected` is ASCII,
/// so ASCII-only case-insensitive byte comparison is exactly the fold class
/// the inventory needs; fold `expected` here too if a mixed-case prefix or
/// suffix is ever added, or the non-Unicode channel would drift from the
/// UTF-8 channel's folding.
fn component_starts_with(component: &OsStr, expected: &str, case_insensitive: bool) -> bool {
    let expected_bytes = expected.as_bytes();
    match component.to_str() {
        Some(text) if case_insensitive => text.starts_with(&folded_string(expected, true)),
        Some(text) => text.starts_with(expected),
        None => {
            let bytes = component.as_encoded_bytes();
            if bytes.len() < expected_bytes.len() {
                return false;
            }
            if case_insensitive {
                bytes[..expected_bytes.len()]
                    .iter()
                    .zip(expected_bytes)
                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
            } else {
                bytes[..expected_bytes.len()] == *expected_bytes
            }
        }
    }
}

/// See [`component_starts_with`] for the non-Unicode arm note.
fn component_ends_with(component: &OsStr, expected: &str, case_insensitive: bool) -> bool {
    let expected_bytes = expected.as_bytes();
    match component.to_str() {
        Some(text) if case_insensitive => text.ends_with(&folded_string(expected, true)),
        Some(text) => text.ends_with(expected),
        None => {
            let bytes = component.as_encoded_bytes();
            if bytes.len() < expected_bytes.len() {
                return false;
            }
            let tail = &bytes[bytes.len() - expected_bytes.len()..];
            if case_insensitive {
                tail.iter()
                    .zip(expected_bytes)
                    .all(|(a, b)| a.eq_ignore_ascii_case(b))
            } else {
                tail == expected_bytes
            }
        }
    }
}

/// macOS `/usr/share/firmlinks` snapshot: each entry is the component sequence
/// on the system volume that the same path under `/System/Volumes/Data`
/// resolves to. Nested entries keep their full component prefix so they can
/// be matched after the `/System/Volumes/Data` prefix.
///
/// Verified entry-by-entry against the shipping macOS 26.4 table (`/pkg` is
/// 26.4's addition; the `AssetsV2`/`PreinstalledAssetsV2` entries came in
/// earlier releases). Re-verify on each
/// new macOS release: a root missing from this snapshot fails open for
/// `/System/Volumes/Data/<root>/...` spellings of that root, and a Linux CI
/// run cannot catch the drift on its own (the iteration test derives both
/// sides from this table; the length pin in the fold test makes table growth
/// at least deliberate).
const FIRMLINK_ROOTS: &[&[&str]] = &[
    &["AppleInternal"],
    &["Applications"],
    &["Library"],
    &["System", "Library", "Assets"],
    &["System", "Library", "AssetsV2"],
    &["System", "Library", "Caches"],
    &[
        "System",
        "Library",
        "CoreServices",
        "CoreTypes.bundle",
        "Contents",
        "Library",
    ],
    &["System", "Library", "PreinstalledAssets"],
    &["System", "Library", "PreinstalledAssetsV2"],
    &["System", "Library", "Speech"],
    &["Users"],
    &["Volumes"],
    &["cores"],
    &["opt"],
    &["pkg"], // macOS 26.4 (Tahoe) added this 19th firmlink.
    &["private"],
    &["usr", "libexec", "cups"],
    &["usr", "local"],
    &["usr", "share", "snmp"],
];

/// ASCII-only fold for the firmlink-root comparison: the roots are pure
/// ASCII, so `eq_ignore_ascii_case` matches the platform fold there without
/// the Unicode compat folds [`component_matches`] applies to inventory names.
fn component_matches_ascii(component: &OsStr, wanted: &str, case_insensitive: bool) -> bool {
    component.to_str().is_some_and(|text| {
        if case_insensitive {
            text.eq_ignore_ascii_case(wanted)
        } else {
            text == wanted
        }
    })
}

fn is_firmlink_root_prefix(components: &[OsString], case_insensitive: bool) -> bool {
    FIRMLINK_ROOTS.iter().any(|root| {
        components.len() >= root.len()
            && components
                .iter()
                .zip(root.iter())
                .all(|(component, wanted)| {
                    component_matches_ascii(component, wanted, case_insensitive)
                })
    })
}

/// True when `components` is a non-empty proper prefix of at least one known
/// firmlink root (`/System/Volumes/Data/System/Library` for
/// `System/Library/Caches`, or `/System/Volumes/Data/usr` for `usr/local`).
fn is_firmlink_root_ancestor_prefix(components: &[OsString], case_insensitive: bool) -> bool {
    !components.is_empty()
        && FIRMLINK_ROOTS.iter().any(|root| {
            components.len() < root.len()
                && components
                    .iter()
                    .zip(root.iter())
                    .all(|(component, wanted)| {
                        component_matches_ascii(component, wanted, case_insensitive)
                    })
        })
}

/// True when a folded `candidate` lies under a firmlink root that extends the
/// data-volume ancestor `prefix` — the fallback for unfurled data-volume
/// parents such as `/System/Volumes/Data/System/Library` that contain folded
/// descendants like `/System/Library/Caches/x`.
fn firmlink_root_descends_from_prefix(
    prefix: &[OsString],
    candidate: &[OsString],
    case_insensitive: bool,
) -> bool {
    FIRMLINK_ROOTS.iter().any(|root| {
        root.len() > prefix.len()
            && prefix.iter().zip(root.iter()).all(|(component, wanted)| {
                component_matches_ascii(component, wanted, case_insensitive)
            })
            && candidate.len() >= root.len()
            && candidate
                .iter()
                .zip(root.iter())
                .all(|(component, wanted)| {
                    component_matches_ascii(component, wanted, case_insensitive)
                })
    })
}

fn folded_os_string(value: &OsStr, case_insensitive: bool) -> OsString {
    match value.to_str() {
        Some(text) => folded_string(text, case_insensitive).into(),
        None => value.to_os_string(),
    }
}

fn unc_name_is_valid(name: &str) -> bool {
    !name.is_empty()
        && !matches!(name, "." | "..")
        && !name.bytes().any(|byte| matches!(byte, b':' | b'?' | b'/'))
}

/// Split a `\\?\Volume{GUID}` verbatim spelling into its GUID and tail.
///
/// Windows `canonicalize` returns volume-GUID paths for volumes mounted into
/// an NTFS folder without a drive letter. Those are ordinary paths, not an
/// unsupported device namespace, so parse them into a `vol:<guid>` root.
fn volume_guid_is_valid(guid: &str) -> bool {
    let bytes = guid.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn parse_verbatim_volume(rest: &str) -> Option<(&str, &str)> {
    if !rest
        .as_bytes()
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"Volume{"))
    {
        return None;
    }
    let after = &rest[7..];
    let end = after.find('}')?;
    let guid = &after[..end];
    if !volume_guid_is_valid(guid) {
        return None;
    }
    let tail = &after[end + 1..];
    if tail.is_empty() || tail.starts_with('\\') {
        Some((guid, tail))
    } else {
        None
    }
}

fn parse_windows_path(value: &str, case_insensitive: bool) -> Option<RealPathForMatching> {
    let mut verbatim_volume_root = None;
    let (value, verbatim) = if let Some(rest) = value.strip_prefix(r"\\?\") {
        if let Some((guid, tail)) = parse_verbatim_volume(rest) {
            verbatim_volume_root = Some(format!("vol:{}", guid.to_ascii_lowercase()));
            (Cow::Borrowed(tail.strip_prefix('\\').unwrap_or(tail)), true)
        } else if rest
            .as_bytes()
            .get(..4)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"UNC\\"))
        {
            (Cow::Owned(format!(r"\\{}", &rest[4..])), true)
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

    let (root, components) = if let Some(root) = verbatim_volume_root {
        (Some(root), value.split(is_separator).collect::<Vec<_>>())
    } else if has_windows_drive_prefix(&value) {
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
        if !unc_name_is_valid(server) || !unc_name_is_valid(share) {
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
        macos_data_volume_prefix: false,
        macos_data_volume_ancestor: None,
    })
}

fn parse_native_path(
    path: &Path,
    case_insensitive: bool,
    macos_firmlink_alias: bool,
) -> Option<RealPathForMatching> {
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
    // macOS data-volume firmlinks: `/System/Volumes/Data/Users/...` and
    // `/Users/...` name the same file. Fold the alias for the known firmlink
    // roots so canonicalized/path spellings compare equal, and mark the
    // alias-prefix ancestors (`/System`, `/System/Volumes`,
    // `/System/Volumes/Data`) so containment stays monotone for them.
    let mut macos_data_volume_prefix = false;
    let mut macos_data_volume_ancestor = None;
    if macos_firmlink_alias && root.as_deref() == Some("/") {
        let component_is = |index: usize, wanted: &str| {
            components.get(index).is_some_and(|component| {
                component_matches_ascii(component, wanted, case_insensitive)
            })
        };
        if component_is(0, "System") {
            if components.len() == 1 {
                macos_data_volume_prefix = true;
            } else if component_is(1, "Volumes") {
                if components.len() == 2 {
                    macos_data_volume_prefix = true;
                } else if component_is(2, "Data") {
                    if components.len() == 3 {
                        macos_data_volume_prefix = true;
                    } else if is_firmlink_root_prefix(&components[3..], case_insensitive) {
                        components.drain(..3);
                    } else if is_firmlink_root_ancestor_prefix(&components[3..], case_insensitive) {
                        macos_data_volume_ancestor = Some(components[3..].to_vec());
                    }
                }
            }
        }
    }
    Some(RealPathForMatching {
        root,
        components,
        macos_data_volume_prefix,
        macos_data_volume_ancestor,
    })
}

#[cfg(windows)]
fn parse_non_unicode_windows_path(
    path: &Path,
    case_insensitive: bool,
) -> Option<RealPathForMatching> {
    {
        use std::os::windows::ffi::OsStrExt;

        let wide = path.as_os_str().encode_wide().collect::<Vec<_>>();
        let backslash = b'\\' as u16;
        // Same ambiguity as the UTF-8 arm: leading blanks before a Windows
        // drive, UNC, or rooted shape are reported to be Win32-normalized
        // away on one side of the comparison only (unverified from a POSIX
        // host). Fail closed instead of comparing a relative component list
        // the OS may resolve as an absolute Windows path.
        let trimmed_offset = wide
            .iter()
            .position(|unit| *unit != u16::from(b' ') && *unit != u16::from(b'\t'))
            .unwrap_or(wide.len());
        let trimmed = &wide[trimmed_offset..];
        // `u16` has no ASCII classification methods; use the same range
        // pattern as the verbatim check below. A single leading backslash
        // covers both UNC (`\\...`) and current-drive-rooted (`\...`) shape.
        let has_drive_shape = trimmed.len() >= 2
            && matches!(trimmed[0], 0x41..=0x5A | 0x61..=0x7A)
            && trimmed[1] == u16::from(b':');
        // A single leading separator covers UNC (`\\...`), current-drive-rooted
        // (`\...`), and their forward-slash twins (`//...`, `/...`): the
        // non-verbatim wide parse treats `/` as a separator exactly like the
        // UTF-8 parser, so a padded forward-slash shape is the same ambiguity
        // and must not dodge the class its unpadded twin belongs to.
        let has_rooted_or_unc_shape = matches!(
            trimmed.first(),
            Some(&unit) if unit == backslash || unit == u16::from(b'/')
        );
        if trimmed_offset > 0 && (has_drive_shape || has_rooted_or_unc_shape) {
            return None;
        }
        let verbatim = wide.len() >= 4
            && wide[0] == backslash
            && wide[1] == backslash
            && wide[2] == u16::from(b'?')
            && wide[3] == backslash;
        if verbatim
            && (wide.iter().skip(4).any(|&unit| unit == u16::from(b'/'))
                || (wide.len() >= 7
                    && matches!(wide[4], 0x41..=0x5A | 0x61..=0x7A)
                    && wide[5] == u16::from(b':')
                    && wide[6] == u16::from(b'/')))
        {
            // Fail closed on a forward slash inside a verbatim path. std
            // treats `/` as a LITERAL inside a verbatim path (its components
            // switch to backslash-only separators there), and so does the
            // UTF-8 channel; the up-front rejection is therefore a redundant
            // over-block rather than a divergence guard, kept because the
            // spelling is unsupported by the wide parser either way (std
            // declines verbatim recognition when the raw span holds `/`, and
            // this arm fails closed before that ambiguity can matter).
            return None;
        }
    }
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
                        let server = server.to_str()?;
                        let share = share.to_str()?;
                        if !unc_name_is_valid(server) || !unc_name_is_valid(share) {
                            return None;
                        }
                        format!(
                            "unc:{}/{}",
                            folded_string(server, case_insensitive),
                            folded_string(share, case_insensitive)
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
    Some(RealPathForMatching {
        root,
        components,
        macos_data_volume_prefix: false,
        macos_data_volume_ancestor: None,
    })
}

#[cfg(not(windows))]
fn os_str_has_windows_shape(value: &OsStr) -> bool {
    bytes_have_windows_shape(value.as_encoded_bytes())
}

#[cfg(not(windows))]
fn bytes_have_windows_shape(bytes: &[u8]) -> bool {
    (bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':')
        || (bytes.len() >= 2 && bytes[0] == b'\\' && bytes[1] == b'\\')
}

/// True when `raw` begins with space or tab padding in front of a
/// Windows-shaped drive, UNC, or current-drive-rooted spelling.
///
/// Some sources report Win32 path normalization skips leading blanks before
/// its path classification, so `" C:\keys\id_rsa"` may open `C:\keys\id_rsa`
/// on Windows while this module's byte scan routes it to the native relative
/// branch — exactly the safe-looking non-match the fail-closed posture
/// forbids. The reported behavior could not be verified from a POSIX host
/// (Wine and ReactOS classify the raw spelling, blanks included), so the
/// rejection is deliberate fail-closed hardening rather than a confirmed
/// bypass: a leading-blank spelling whose trimmed form has drive, UNC, or
/// rooted shape is ambiguous, not representable. The rooted shape covers both
/// separators the parser treats as roots (`\x` and `/x`, so also the padded
/// forward-slash forms ` /etc/shadow` and ` //server/share`) — a padded
/// spelling must not slip past the class its unpadded twin belongs to.
/// Other whitespace kinds (`\n`, `\v`, NBSP, …) are NOT
/// trimmed here: no source reports them skipped, and both comparison
/// channels treat them as ordinary name bytes. An ordinary native relative
/// name (`" notes.md"`, no Windows shape after the blanks) is unaffected.
fn leading_whitespace_windows_shape(raw: &str) -> bool {
    let trimmed = raw.trim_start_matches([' ', '\t']);
    trimmed.len() != raw.len()
        && (has_windows_drive_prefix(trimmed) || trimmed.starts_with(['\\', '/']))
}

/// Byte-level twin of [`leading_whitespace_windows_shape`] for OsStr values
/// that are not valid UTF-8.
#[cfg(not(windows))]
fn os_str_leading_whitespace_windows_shape(value: &OsStr) -> bool {
    let bytes = value.as_encoded_bytes();
    let Some(offset) = bytes
        .iter()
        .position(|byte| *byte != b' ' && *byte != b'\t')
    else {
        return false;
    };
    offset > 0
        && (bytes_have_windows_shape(&bytes[offset..]) || matches!(bytes[offset], b'\\' | b'/'))
}

fn parse_real_path(path: &Path, case_insensitive: bool) -> Option<RealPathForMatching> {
    if path.as_os_str().is_empty() {
        return None;
    }
    let macos_firmlink_alias = cfg!(target_os = "macos");
    let Some(raw) = path.to_str() else {
        #[cfg(windows)]
        return parse_non_unicode_windows_path(path, case_insensitive);
        #[cfg(not(windows))]
        {
            // A Windows-shaped spelling whose bytes are not valid UTF-8 cannot
            // go through the Windows parser on a Unix host; reject it
            // fail-closed instead of silently reinterpreting it as a native
            // relative path.
            if os_str_has_windows_shape(path.as_os_str()) {
                return None;
            }
            if os_str_leading_whitespace_windows_shape(path.as_os_str()) {
                return None;
            }
            return parse_native_path(path, case_insensitive, macos_firmlink_alias);
        }
    };
    if leading_whitespace_windows_shape(raw) {
        return None;
    }
    if cfg!(windows) || has_windows_drive_prefix(raw) || raw.starts_with(r"\\") {
        parse_windows_path(raw, case_insensitive)
    } else {
        parse_native_path(path, case_insensitive, macos_firmlink_alias)
    }
}

fn contains_with_case(dir: &Path, candidate: &Path, case_insensitive: bool) -> Result<bool> {
    let parsed_dir = parse_containment_path_with_case(dir, case_insensitive);
    let parsed_candidate = parse_containment_path_with_case(candidate, case_insensitive);
    let (Some(parsed_dir), Some(parsed_candidate)) = (parsed_dir, parsed_candidate) else {
        // Name the arguments the caller already holds: an ingest-gate caller
        // of `contains` otherwise gets an anonymous error with no hint which
        // side failed to compare. (The privacy restraint in read_guard's
        // denial messages does not apply here — this error is a caller-side
        // comparison failure, and config-time validation names both values
        // anyway.)
        bail!(
            "cannot compare an ambiguous or unsupported path (dir: {}, candidate: {})",
            dir.display(),
            candidate.display()
        );
    };
    Ok(parsed_dir.contains(&parsed_candidate))
}

/// True when `path` crosses the generic credential component face.
///
/// This is the generic face of the ingest gate: it catches `~/keys/id_rsa`,
/// a nested `/srv/work/.ssh`, a `.env` component, a `production.env` suffix,
/// and directory-scoped tails such as `.config/gh/hosts.yml` that the
/// home-rooted spellings cannot express, wherever the home happens to be.
/// Windows separators fold for Windows spellings and case folds on platforms
/// whose filesystems fold it; native Unix backslashes stay literal.
/// Traversal, empty, drive-relative, current-drive-rooted, malformed
/// UNC/verbatim, and unsupported-namespace paths return an error so a deny
/// caller can reject the ambiguous path instead of allowing it as an ordinary
/// non-match (on non-Windows hosts, a spelling routed to the native parser
/// follows native rules). Windows alternate-data-stream suffixes are folded
/// to their underlying file component. Callers comparing real files should
/// canonicalize both sides first: this lexical check does not see Win32
/// trailing dots/spaces, 8.3 names, reserved device names (compared as
/// ordinary components — a device spelling cannot read a directory entry),
/// Unicode normalization, or compatibility
/// spellings that only full case folding equates (`ﬁ` to `fi`, `ß` to `ss` —
/// canonicalization returns the on-disk spelling), and non-Unicode components
/// fold only ASCII-insensitively byte-wise against the pure-ASCII prefix and
/// suffix faces (the inventory's `.env`/`.env.` entries; the crafted
/// non-Unicode `.ENV.` + invalid-UTF-8 spelling is NTFS-equal to its `.env.`
/// twin on a case-insensitive volume and must not escape the face). Known
/// macOS `/System/Volumes/Data` firmlink roots fold
/// the same way as [`contains`]. The component lists are a snapshot of the
/// embedder gate's generic face (see [`SENSITIVE_COMPONENT_NAMES`]); open
/// wildcard families and embedder-specific stores remain embedder policy.
/// One component-face member is deliberately NOT carved out at this
/// predicate: `~/.gitconfig` stays a match here even though the ruleset and
/// read deny-list keep it readable — policy carve-outs live at consumers, so
/// an embedder wanting that posture skips the name itself. This predicate
/// covers only the component/tail faces; absolute-prefix and
/// home-relative directory/file faces are checked with [`contains`] against
/// the corresponding inventory roots (e.g. iterate
/// [`SENSITIVE_ABSOLUTE_PREFIXES`] with [`contains`] for the system face).
pub fn has_sensitive_component(path: &Path) -> Result<bool> {
    has_sensitive_component_with_case(path, platform_paths_are_case_insensitive())
}

fn has_sensitive_component_with_case(path: &Path, case_insensitive: bool) -> Result<bool> {
    let Some(parsed) = parse_real_path(path, case_insensitive) else {
        bail!(
            "cannot inspect an ambiguous or unsupported path: {}",
            path.display()
        );
    };
    let component_face = parsed.components.iter().any(|component| {
        SENSITIVE_COMPONENT_NAMES
            .iter()
            .any(|name| component_matches(component, name, case_insensitive))
            || SENSITIVE_COMPONENT_PREFIXES
                .iter()
                .any(|prefix| component_starts_with(component, prefix, case_insensitive))
            || SENSITIVE_COMPONENT_SUFFIXES
                .iter()
                .any(|suffix| component_ends_with(component, suffix, case_insensitive))
    });
    let tail_face = SENSITIVE_PATH_TAILS.iter().any(|tail| {
        parsed.components.len() >= tail.len()
            && parsed.components[parsed.components.len() - tail.len()..]
                .iter()
                .zip(tail.iter())
                .all(|(component, expected)| {
                    component_matches(component, expected, case_insensitive)
                })
    });
    Ok(component_face || tail_face)
}

/// Faces the inventory carries as data but [`builtin_safety_ruleset`]
/// deliberately does NOT install: `~/.gitconfig` (component face).
///
/// Holds configuration, not credentials, and ordinary builds and tests read
/// it constantly — the same rationale for which the read deny-list keeps
/// `~/.gitconfig` readable. The credential-bearing git stores
/// (`.git-credentials`, `.gitcookies`, and the tail face
/// `~/.config/git/credentials`) are separate entries and stay denied.
/// The inventory itself remains a faithful snapshot; policy carve-outs live
/// at their consumers (`read_guard` skips entries the same way).
const RULESET_KEEP_READABLE_COMPONENTS: &[&str] = &[".gitconfig"];

/// Paths the two policy consumers keep readable: `~/.config/git/config`
/// (a tail face the inventory carries but [`builtin_safety_ruleset`]
/// deliberately does NOT install) and `~/.git/config`, which the read
/// deny-list carves back OUT of its installed `~/.git` directory default
/// (repo-local git configuration, not credentials — the same
/// configuration-not-credential posture as `~/.gitconfig`).
///
/// **Channel scope of the carve.** The carve lives in `read_guard`'s
/// in-process check loop, which subtracts the parsed carve path from
/// matching BUILT-IN rules (explicit user denies always win). It does NOT
/// reach the OS sandboxes: `subtree_paths()` still exports the whole
/// `~/.git` directory, so bubblewrap masks it with an empty tmpfs and
/// Seatbelt denies the whole subpath — a sandboxed shell cannot read
/// `~/.git/config` even though the in-process read tools can. On the exec
/// token channel the carve is vacuous: `* ~/.git/*` does not match
/// `~/.git/config` as an exact token, and the same exact-token limitation
/// means `~/.git` descendants (history, objects, refs, hooks) were never
/// token-denied there either (disclosed, as for `/etc/ssh/*`). A
/// relative-target symlink planted at the carved name
/// (`ln -s ../.ssh/id_rsa ~/.git/config`) is caught by the in-process
/// channel's resolved-face check but not by the exec channel. These faces
/// are disclosed in CONFIGURATION.md; full OS-sandbox propagation is a
/// specified follow-up.
///
/// Public because the read deny-list is the second consumer of the same
/// policy: [`crate::sensitive_paths`]'s builder and `read_guard`'s default
/// derivation skip the tail through this exact table, and `read_guard`'s
/// check loop subtracts the carved path from matching built-in rules
/// through it too, so the channels cannot drift apart the way duplicated
/// literals would. (The ruleset builder and the tails derivation skip
/// `~/.git/config` vacuously — no such TAIL face exists in the inventory,
/// so this table removes nothing there; the exec token channel separately
/// keeps denying `~/.git/*` by the exact-token rule, which includes
/// `~/.git/config` itself as a different exact token. The entry is carried
/// here so the posture lives in one table.)
pub const RULESET_KEEP_READABLE_TAILS: &[&[&str]] =
    &[&[".config", "git", "config"], &[".git", "config"]];

/// Builds the builtin-default safety ruleset from the inventory.
///
/// This is the first producer of [`crate::RulesetLayer::BuiltinDefault`] —
/// the layer existed so hosts could differentiate engine-provided policy from
/// their own agent/user layers, but nothing populated it. The returned
/// ruleset carries only hard denies: for every absolute, directory, and file
/// inventory entry it denies ANY command that names the path as a positional
/// token (`* <path>` uses the engine's middle wildcard to anchor on the tail)
/// — the read face (`cat /etc/shadow`), the destroy face (`rm -rf ~/.ssh`),
/// and the copy/upload faces that take the path as a bare positional argument
/// (`cp /etc/shadow /tmp/exfil`) alike. `cat /etc/shadow` and `rm -rf ~/.ssh`
/// (as literal token spellings) are denied under every approval mode,
/// including `Never`. The home-rooted component and tail faces
/// ([`SENSITIVE_COMPONENT_NAMES`] and [`SENSITIVE_PATH_TAILS`]) are emitted
/// at their `~/...` exact-token spellings (e.g. `cat ~/id_ed25519_sk`,
/// `cat ~/.m2/settings.xml`), and the home-rooted file faces
/// ([`SENSITIVE_FILE_NAMES`]) at their nested spellings
/// (`cat ~/.ssh/id_ed25519_sk`), except the configuration-not-credential
/// carve-out (`RULESET_KEEP_READABLE_COMPONENTS`: `~/.gitconfig`, and
/// `RULESET_KEEP_READABLE_TAILS`: `~/.config/git/config`, stay readable
/// here, matching the read deny-list); the
/// arbitrary-directory faces ([`SENSITIVE_COMPONENT_PREFIXES`],
/// [`SENSITIVE_COMPONENT_SUFFIXES`]) cannot be expressed on the token channel,
/// so callers with real paths use [`has_sensitive_component`] (component/tail
/// face) or [`contains`] with the inventory roots (containment face) instead.
///
/// Only exact-token faces are expressible on the token channel: directory
/// entries get their bare, trailing-slash (`rm -rf /etc/ssh/` is a different
/// token), and glob (`rm /etc/ssh/*` is a literal token a model writes)
/// spellings, but a descendant like `/etc/ssh/sshd_config` still needs the
/// generated-corpus enumeration embedders carry today — or [`contains`] at a
/// call site that holds real paths. Home-relative entries are emitted only in
/// the `~/` spelling (the `/root/` absolute prefix covers `/root` only, not
/// `/root/.ssh`-style expansions); `$HOME`-style, Windows, resolved-home, and
/// resolved-system spellings (`cat /private/etc/sudoers` on macOS, where
/// `/etc` is a symlink) are further enumeration the same containment gap
/// forces. Both enumerations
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
/// shell resolves it); command-side glob expansion (`cat /etc/shado[w]` — a
/// real shell glob-resolves before exec, the matcher does not);
/// brace expansion (`cat /etc/{shadow,gshadow}` — expanded by the shell
/// before exec; purely lexical and enumerable, unlike globs which
/// additionally need filesystem resolution. Modeled since round 13: the
/// expander emits every alternative of a top-level brace group, nested
/// groups, and `{1..5}`/`{a..e}` sequences, so the executed paths all reach
/// the deny scan; the cartesian product is budgeted and a range too large
/// to enumerate flips the truncation flag, which both deny channels enforce
/// as a refusal. Quoted or escaped braces are indistinguishable at that
/// layer and over-emit — the deny direction);
/// substitution-spliced fragments (a substitution whose output is a path
/// piece between literals, `cat $(echo /etc)/shadow` — the expander emits
/// the flanking words as separate tokens so whitespace-valued results like
/// `${IFS}` split correctly, emits the glued empty-value shape so unset or
/// empty results (`cat /etc/shado${W}w`) and operator-form literals still
/// match — the unquoted face (`cat ${x:-/etc/shadow}`), the double-quoted
/// face (`cat "${x:-/etc/shadow}"`), and the quote-removed literal spellings
/// (`cat ${x:-"/etc/shadow"}`, `cat ${x:-$'/etc/shadow'}`,
/// `cat ${x:-/etc/sha\/ow}`, a backslash-newline inside the literal, and
/// the `${x[0]:-…}`/`${10:-…}` twins) — with `${x:?…}` emitted although bash
/// never puts that literal in argv (the shell aborts; pure over-emission) —
/// and discloses the residual value-evaluation-dependent splice);
/// redirect-substitution reads
/// (`cat $(</etc/shadow)` — bash reads the file into the substitution
/// output); locale translation of `$"…"` strings (a `.mo` catalog can swap
/// the translated text into argv); second-parse payloads (`bash <<< 'cat
/// /etc/sha""dow'`, the `find -exec`/`-ok`/`-okdir` payload, and — since
/// round 13 — a pipe whose sink line is headed by a shell, where the left
/// side's decoded output is re-parsed because the sink folds the splice; a
/// sink that only NAMES a shell over-expands, the safe direction); alias
/// bodies are NOT followed (a definition is parse-time data; the folded
/// definition word is emitted as an over-emission step, but linking
/// definition to use needs alias simulation and stays a disclosed limit),
/// and `find`'s own `{}` substitution is NOT modeled: the payload tokens
/// keep the literal `{}` while real find substitutes the matched paths, so
/// `find ~ -name 'id_*' -exec cat {} +` emits only `cat {}` — the
/// data-dependent face (find must match a sensitive path for content to
/// flow) is a disclosed bypass family, like glob expansion;
/// quoted delimiters inside substitution bodies (`cat $(echo
/// "/etc/sha)dow")` — the delimiter scan tracks only the balanced
/// delimiter, not quoting, so the quoted `)` closes the region early and
/// no emitted candidate equals the line bash executes; no bypass construct
/// is known for the face — the quoted delimiter survives into the executed
/// argv where no inventory rule matches it, text before the fake close is
/// mention-denied by the rescan, and the tail is rescanned — but the
/// fidelity claim bends here, exactly as the expander module's header
/// documents); heredoc-body mentions (`cat <<EOF` with
/// `/etc/shadow` in the body — the body line is emitted as its own command
/// line and denied on mention, per the deny-on-mention posture above);
/// cwd-relative composition (`cd /etc && cat shadow`, `tar -C /etc -cf
/// x.tar shadow` — no token ever names an inventory spelling); and aliased
/// home spellings (`cat ~root/.bashrc`, and the `~+`/`~-` forms — their
/// expansions are inventory faces, but no rule names the alias). Command-native reads with no path
/// token at all (`getent shadow`) are outside a path inventory's scope
/// entirely. One former open family is now closed: the exec channel's
/// command normalization folds the same platform class the containment
/// channel folds (`folded_string` — Unicode simple lowercasing plus the
/// `ſ`/`ı`/final-sigma/micro compat folds) keyed on the same
/// platform-case flag, so a folding host can no longer read
/// `~/.ssh/ıd_rsa` past a `~/.ssh/id_rsa` rule while the read deny-list
/// denies it. The crate's path parsing folds the kernel-normalized members it
/// accepts (the `..` member is rejected instead of folded), so callers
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
    for component in SENSITIVE_COMPONENT_NAMES {
        if RULESET_KEEP_READABLE_COMPONENTS.contains(component) {
            continue;
        }
        denied_prefixes.push(format!("* ~/{component}"));
    }
    for tail in SENSITIVE_PATH_TAILS {
        if RULESET_KEEP_READABLE_TAILS.contains(tail) {
            continue;
        }
        denied_prefixes.push(format!("* ~/{}", tail.join("/")));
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
        // The component face is a dated 48-entry snapshot; pin the count so an
        // accidental drop cannot hide behind the spot vectors below.
        assert_eq!(
            SENSITIVE_COMPONENT_NAMES.len(),
            48,
            "component snapshot count changed; reconcile the source gate deliberately"
        );
        // Same discipline for the other four tables: the enumeration tests
        // iterate these same tables, so a dropped entry would shrink the
        // shipped ruleset and the read-guard defaults with everything green
        // (deletion probes confirmed the blind spot). A count change must be
        // a deliberate reconcile, not a drive-by edit.
        assert_eq!(
            SENSITIVE_DIRECTORY_NAMES.len(),
            14,
            "directory-inventory count changed; reconcile the source gate deliberately"
        );
        assert_eq!(
            SENSITIVE_FILE_NAMES.len(),
            31,
            "file-inventory count changed; reconcile the source gate deliberately"
        );
        assert_eq!(
            SENSITIVE_PATH_TAILS.len(),
            10,
            "tail-inventory count changed; reconcile the source gate deliberately"
        );
        assert_eq!(
            SENSITIVE_ABSOLUTE_PREFIXES.len(),
            21,
            "absolute-prefix count changed; reconcile the source gate deliberately"
        );
        // Spot vectors from the generic source inventories.
        assert!(SENSITIVE_DIRECTORY_NAMES.contains(&".ssh"));
        assert!(SENSITIVE_DIRECTORY_NAMES.contains(&".config/gcloud"));
        assert!(SENSITIVE_DIRECTORY_NAMES.contains(&"gcloud"));
        assert!(SENSITIVE_FILE_NAMES.contains(&".ssh/id_rsa"));
        assert!(SENSITIVE_FILE_NAMES.contains(&".env"));
        assert!(SENSITIVE_ABSOLUTE_PREFIXES.contains(&"/etc/shadow"));
        assert!(SENSITIVE_ABSOLUTE_PREFIXES.contains(&"/etc/shadow~"));
        assert!(SENSITIVE_ABSOLUTE_PREFIXES.contains(&"/etc/gshadow.bak"));
        assert!(SENSITIVE_ABSOLUTE_PREFIXES.contains(&"/etc/gshadow~"));
        assert!(SENSITIVE_ABSOLUTE_PREFIXES.contains(&"/etc/sudoers~"));
        assert!(SENSITIVE_ABSOLUTE_PREFIXES.contains(&"/proc/"));
        assert!(SENSITIVE_ABSOLUTE_PREFIXES.contains(&"/var/log/auth.log"));
        // The component face snapshots the ingest gate's component blocklist
        // (2026-12; see the const doc for the dated-snapshot caveat).
        assert!(SENSITIVE_COMPONENT_NAMES.contains(&"id_rsa"));
        assert!(SENSITIVE_COMPONENT_NAMES.contains(&".password-store"));
        assert!(SENSITIVE_COMPONENT_NAMES.contains(&".azure"));
        assert!(SENSITIVE_COMPONENT_NAMES.contains(&".yarnrc.yml"));
        assert!(SENSITIVE_COMPONENT_NAMES.contains(&"adbkey"));
        assert!(SENSITIVE_COMPONENT_NAMES.contains(&"gcloud"));
        assert!(SENSITIVE_DIRECTORY_NAMES.contains(&".git"));
        assert!(SENSITIVE_DIRECTORY_NAMES.contains(&".minikube"));
        assert!(SENSITIVE_COMPONENT_SUFFIXES.contains(&".env"));
        assert!(!SENSITIVE_COMPONENT_PREFIXES.is_empty());
        assert!(!SENSITIVE_COMPONENT_SUFFIXES.is_empty());
        assert!(!SENSITIVE_PATH_TAILS.is_empty());
        for (name, list) in [
            ("component suffixes", SENSITIVE_COMPONENT_SUFFIXES),
            ("component prefixes", SENSITIVE_COMPONENT_PREFIXES),
        ] {
            let mut sorted = list.to_vec();
            sorted.sort();
            sorted.dedup();
            assert_eq!(sorted.len(), list.len(), "{name} inventory has duplicates");
        }
        let mut tails: Vec<Vec<&str>> = SENSITIVE_PATH_TAILS
            .iter()
            .map(|tail| tail.to_vec())
            .collect();
        tails.sort();
        tails.dedup();
        assert_eq!(
            tails.len(),
            SENSITIVE_PATH_TAILS.len(),
            "path tails inventory has duplicates"
        );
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
            ("\\\\?\\unc\\server\\share", "\\\\server\\share\\x", true),
            // Volume-GUID canonical forms fold to a `vol:<guid>` root.
            (
                "\\\\?\\Volume{12345678-1234-1234-1234-123456789abc}\\secret",
                "\\\\?\\volume{12345678-1234-1234-1234-123456789abc}\\secret\\key",
                true,
            ),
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
        // UNC server/share folding follows the flag like components do.
        assert!(
            contains_with_case(
                Path::new(r"\\SERVER\Share"),
                Path::new(r"\\server\share\x"),
                true,
            )
            .unwrap()
        );
        assert!(
            !contains_with_case(
                Path::new(r"\\SERVER\Share"),
                Path::new(r"\\server\share\x"),
                false,
            )
            .unwrap()
        );
    }

    #[test]
    fn leading_whitespace_windows_spelling_fails_closed() {
        // Win32 normalization is REPORTED to skip leading blanks before its
        // path classification (unverified from a POSIX host; Wine and
        // ReactOS classify the raw spelling), so a blank-padded Windows
        // spelling must not compare as an innocuous relative name while the
        // OS may open the padded-into Windows path. The trimmed shape is
        // ambiguous, not representable — drive, drive-relative, UNC, and
        // current-drive-rooted shapes alike, under both separators (the
        // parser treats a leading `/` as a root separator outside verbatim
        // spellings, so the padded twins must fail closed too).
        for padded in [
            r" C:\keys\id_rsa",
            "\tC:\\keys\\id_rsa",
            r" C:keys",
            r" \\server\share\x",
            r" \\?\C:\Users\u",
            r" \keys\id_rsa",
            " \\.ssh/id_rsa",
            r" /etc/shadow",
            r" //server/share/x",
        ] {
            assert!(
                parse_containment_path(Path::new(padded)).is_err(),
                "blank-padded Windows spelling must fail closed: {padded:?}"
            );
        }
        // A blank-padded native relative name without Windows shape stays
        // representable — the rejection is about the padded Windows shape,
        // not about blanks.
        assert!(parse_containment_path(Path::new(" notes.md")).is_ok());
        // The documented trailing dots/spaces limit is unchanged: the padded
        // side here is the trailing component, and the spelling remains
        // representable.
        assert!(parse_containment_path(Path::new(r"C:\keys\id_rsa ")).is_ok());
    }

    #[test]
    fn share_less_unc_spelling_fails_closed() {
        // `\\`, `\\server`, and `\\server\` name no share; the UNC validator
        // requires a non-empty server and share, so all three are ambiguous
        // spellings rather than relative names that start with backslashes.
        for spelling in [r"\\", r"\\server", r"\\server\"] {
            assert!(
                parse_containment_path(Path::new(spelling)).is_err(),
                "share-less UNC spelling must fail closed: {spelling:?}"
            );
        }
    }

    /// The wide-char twin of `leading_whitespace_windows_spelling_fails_closed`:
    /// fork CI cannot compile or execute it (the Linux leg runs the whole
    /// workspace, the Windows leg runs only `codewhale-config --lib`, and
    /// no cross-target check is wired into CI yet — see the follow-up), so
    /// this only compiles when a developer runs the Windows cross-check
    /// locally (`cargo check -p codewhale-execpolicy --target
    /// x86_64-pc-windows-gnu --all-targets`, verified 2027-01) and only
    /// runs on a Windows host.
    #[cfg(windows)]
    fn wide(text: &str) -> std::path::PathBuf {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};

        // A lone surrogate makes the OsStr deliberately not UTF-8-valid, so
        // `parse_real_path` routes to the wide-char channel instead of the
        // UTF-8 one.
        let mut units: Vec<u16> = std::ffi::OsStr::new(text).encode_wide().collect();
        units.push(0xD800);
        std::ffi::OsString::from_wide(&units).into()
    }

    #[test]
    #[cfg(windows)]
    fn wide_char_blank_padded_windows_spelling_fails_closed() {
        for padded in [
            wide(r" C:\keys\id_rsa"),
            wide("\tC:\\keys\\id_rsa"),
            wide(r" C:keys"),
            wide(r" \\server\share\x"),
            wide(r" /etc/shadow"),
            wide(r" //server/share/x"),
            wide(r" \\?\C:\Users\u"),
            wide(r" \keys\id_rsa"),
        ] {
            assert!(
                parse_containment_path(&padded).is_err(),
                "blank-padded wide Windows spelling must fail closed"
            );
        }
        assert!(parse_containment_path(&wide(" notes.md")).is_ok());
    }

    /// The wide-char twin of the verbatim forward-slash rejection: `/` inside
    /// a `\\?\` spelling fails closed as a redundant over-block (std treats
    /// `/` as a literal inside verbatim paths, backslash-only separators, and
    /// the UTF-8 channel agrees; the raw span with `/` is simply not a
    /// supported spelling for the wide parser).
    #[test]
    #[cfg(windows)]
    fn wide_char_verbatim_forward_slash_fails_closed() {
        assert!(parse_containment_path(&wide(r"\\?\C:\Users\u\x")).is_ok());
        assert!(parse_containment_path(&wide(r"\\?\C:/Users/u")).is_err());
    }

    /// The containment parser is a deliberate fork of the rule channel's
    /// `parse_path_for_matching_with_case` (see the module docs): that one
    /// trims surrounding whitespace and folds every backslash, this module
    /// keeps spellings verbatim and fails closed on ambiguity. On the
    /// spelling subset that is unambiguous for both, root classification and
    /// component structure must agree under both case flags — hardening one
    /// parser should not silently strand the other. The deliberate
    /// divergences (trimming, backslash folding, UNC handling, blank-padded
    /// and `..` rejection) are out of scope; test inputs are ASCII-lowercase
    /// so the fold tables cannot diverge on them either.
    #[test]
    fn containment_fork_agrees_with_rule_parser_on_shared_spellings() {
        let base: &[(&str, Option<&str>, &[&str])] = &[
            ("foo/bar", None, &["foo", "bar"][..]),
            (
                "c:\\users\\u\\.ssh\\id_rsa",
                Some("c:"),
                &["users", "u", ".ssh", "id_rsa"][..],
            ),
            ("foo", None, &["foo"][..]),
        ];
        // POSIX-rooted spellings are only representable through the
        // containment parser on non-Windows hosts: Windows routes every path
        // through `parse_windows_path`, which refuses a leading separator.
        // The Windows arm below pins that routing explicitly instead.
        #[cfg(not(windows))]
        let posix: &[(&str, Option<&str>, &[&str])] = &[
            ("/etc/shadow", Some("/"), &["etc", "shadow"][..]),
            // Separator noise round out the shared grammar (round 6): empty
            // and `.` components collapse, and a trailing slash does not
            // change the structure.
            ("/etc//shadow", Some("/"), &["etc", "shadow"][..]),
            ("/etc/./shadow", Some("/"), &["etc", "shadow"][..]),
            ("/etc/shadow/", Some("/"), &["etc", "shadow"][..]),
        ];
        #[cfg(windows)]
        let posix: &[(&str, Option<&str>, &[&str])] = &[];
        for (spelling, root, components) in base.iter().chain(posix.iter()).copied() {
            for case_insensitive in [false, true] {
                let rule = crate::parse_path_for_matching_with_case(spelling, case_insensitive)
                    .unwrap_or_else(|| panic!("rule parser rejected {spelling:?}"));
                let contained =
                    parse_containment_path_with_case(Path::new(spelling), case_insensitive)
                        .unwrap_or_else(|| panic!("containment parser rejected {spelling:?}"));
                assert_eq!(
                    rule.root.as_deref(),
                    root,
                    "rule-parser root class for {spelling:?} (case_insensitive={case_insensitive})"
                );
                assert_eq!(
                    contained.inner.root.as_deref(),
                    root,
                    "containment root class for {spelling:?} (case_insensitive={case_insensitive})"
                );
                let contained_components: Vec<_> = contained
                    .inner
                    .components
                    .iter()
                    .map(|component| component.to_string_lossy().into_owned())
                    .collect();
                assert_eq!(
                    rule.components, components,
                    "rule-parser components for {spelling:?} (case_insensitive={case_insensitive})"
                );
                assert_eq!(
                    contained_components, components,
                    "containment components for {spelling:?} (case_insensitive={case_insensitive})"
                );
            }
        }
        // Windows routes POSIX-rooted spellings to the Windows parser, which
        // rejects a leading separator; pin both parsers' Windows behavior so
        // the divergence stays intentional.
        #[cfg(windows)]
        for spelling in [
            "/etc/shadow",
            "/etc//shadow",
            "/etc/./shadow",
            "/etc/shadow/",
        ] {
            assert!(
                crate::parse_path_for_matching_with_case(spelling, true).is_some(),
                "rule parser accepts POSIX-rooted spelling {spelling:?}"
            );
            assert!(
                parse_containment_path(Path::new(spelling)).is_err(),
                "containment parser rejects POSIX-rooted spelling {spelling:?} on Windows"
            );
        }
        // Shared rejection classes: both parsers refuse the empty spelling,
        // traversing components, and drive-relative Windows spellings.
        for rejected in ["", "../x", "a/../b", "C:foo"] {
            assert!(
                crate::parse_path_for_matching_with_case(rejected, true).is_none(),
                "rule parser must reject {rejected:?}"
            );
            assert!(
                parse_containment_path(Path::new(rejected)).is_err(),
                "containment parser must reject {rejected:?}"
            );
        }
    }

    #[test]
    fn macos_firmlink_alias_folds_known_roots() {
        // Pin the snapshot size so a macOS release adding a firmlink has to
        // update this table deliberately: the generic loop below derives both
        // sides from the table and cannot catch a missing entry by itself.
        assert_eq!(FIRMLINK_ROOTS.len(), 19);
        for (alias, plain) in [
            (
                "/System/Volumes/Data/private/etc/shadow",
                "/private/etc/shadow",
            ),
            ("/System/Volumes/Data/Users/u/.ssh", "/Users/u/.ssh"),
            (
                "/System/Volumes/Data/Library/Keychains",
                "/Library/Keychains",
            ),
            // The macOS 26.4 addition, named so its removal is a named
            // failure rather than silent coverage loss.
            ("/System/Volumes/Data/pkg/etc", "/pkg/etc"),
        ] {
            let with_alias = parse_native_path(Path::new(alias), false, true).unwrap();
            let expected = parse_native_path(Path::new(plain), false, true).unwrap();
            assert_eq!(with_alias, expected);
            let without_alias = parse_native_path(Path::new(alias), false, false).unwrap();
            assert_ne!(without_alias, expected);
        }
        // Every known firmlink root folds under both case flags.
        for root in FIRMLINK_ROOTS {
            let root = root.join("/");
            let alias = format!("/System/Volumes/Data/{root}/x");
            let plain = format!("/{root}/x");
            for case_insensitive in [false, true] {
                let with_alias =
                    parse_native_path(Path::new(&alias), case_insensitive, true).unwrap();
                let expected =
                    parse_native_path(Path::new(&plain), case_insensitive, true).unwrap();
                assert_eq!(with_alias, expected, "{alias:?} vs {plain:?}");
            }
        }
        // Nested system-library firmlinks fold too, not just top-level roots.
        for (alias, plain) in [
            (
                "/System/Volumes/Data/System/Library/Caches/foo",
                "/System/Library/Caches/foo",
            ),
            (
                "/System/Volumes/Data/usr/local/bin/tool",
                "/usr/local/bin/tool",
            ),
        ] {
            let with_alias = parse_native_path(Path::new(alias), false, true).unwrap();
            let expected = parse_native_path(Path::new(plain), false, true).unwrap();
            assert_eq!(with_alias, expected);
        }
        // An unknown top-level root under the data volume is not a firmlink alias.
        let non_alias =
            parse_native_path(Path::new("/System/Volumes/Data/System/foo"), false, true).unwrap();
        let plain = parse_native_path(Path::new("/System/foo"), false, true).unwrap();
        assert_ne!(non_alias, plain);
    }

    #[test]
    fn macos_firmlink_alias_preserves_containment_monotonicity() {
        let parsed = |path: &str, case_insensitive: bool| ParsedPath {
            inner: parse_native_path(Path::new(path), case_insensitive, true).unwrap(),
            case_insensitive,
        };
        for case_insensitive in [false, true] {
            let data_volume = parsed("/System/Volumes/Data", case_insensitive);
            let volumes = parsed("/System/Volumes", case_insensitive);
            let system = parsed("/System", case_insensitive);
            for candidate in [
                "/System/Volumes/Data/Users/u/.ssh",
                "/Users/u/.ssh",
                "/private/etc/shadow",
                "/System/Volumes/Data/Some/other",
            ] {
                let candidate = parsed(candidate, case_insensitive);
                assert!(data_volume.contains(&candidate));
                assert!(volumes.contains(&candidate));
                assert!(system.contains(&candidate));
            }
            assert!(data_volume.contains(&parsed("/System/Volumes/Data", case_insensitive)));
            // A non-data-volume system path is not folded under the data root.
            assert!(!data_volume.contains(&parsed("/System/Library/Frameworks", case_insensitive)));
            assert!(system.contains(&parsed("/System/Library/Frameworks", case_insensitive)));
            // Strict containment omits the alias-prefix fallback so subtractive
            // exemption matching cannot inherit it.
            assert!(!system.contains_strict(&parsed("/Users/u/.ssh", case_insensitive)));
            assert!(!volumes.contains_strict(&parsed("/Users/u/.ssh", case_insensitive)));
            assert!(!data_volume.contains_strict(&parsed("/Users/u/.ssh", case_insensitive)));
            assert!(
                system.contains_strict(&parsed("/System/Library/Frameworks", case_insensitive))
            );
        }
        // Case-insensitive mixed-case aliases fold identically.
        let alias = ParsedPath {
            inner: parse_native_path(Path::new("/system/volumes/data/users/u/.ssh"), true, true)
                .unwrap(),
            case_insensitive: true,
        };
        let plain = ParsedPath {
            inner: parse_native_path(Path::new("/Users/u/.ssh"), true, true).unwrap(),
            case_insensitive: true,
        };
        assert_eq!(alias, plain);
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
            r"\\?\Volume{not-a-guid}\secret",
            r"\\?\Volume{}\secret",
            r"\\?\Volume{-}\secret",
            r"\\?\Volume{deadbeef}\secret",
            r"\\?\Volume{12345678-1234-1234-1234-123456789abc}garbage",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\secret",
            r"\\?\C:relative",
            // An ADS suffix on a reserved name folds to a literal `..`/`.`
            // component the comparison cannot place — rejected rather than
            // installing a validated-but-dead rule.
            r"C:\keys\..:ads",
            r"C:\keys\.:ads",
            // UNC server validation: `.` names the device namespace, `..` is
            // not a server name; `?` and `/` are not valid UNC names either
            // (`\\??\UNC\...` was previously mis-parsed as a UNC root).
            r"\\.\pipe\x",
            r"\\..\share",
            r"\\??\UNC\server\share\keys\id_rsa",
            r"\\?\UNC\a/b\c",
            r"\\?\UNC\a\b/c",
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
        for path in [
            r"\Windows\System32",
            "/Windows/System32",
            "//?/Volume{12345678-1234-1234-1234-123456789abc}/secret",
            r"\\?\C:/Users/u",
        ] {
            assert!(
                parse_windows_path(path, true).is_none(),
                "current-drive-rooted or malformed Windows spellings must be ambiguous on every host: {path:?}"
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
    fn unicode_inventory_folding_covers_platform_folds() {
        assert_eq!(folded_string("\u{017f}\u{212a}\u{0131}ABC", true), "skiabc");
        assert_eq!(
            folded_string("\u{03a3} \u{03c2} \u{00b5}", true),
            "\u{03c3} \u{03c3} \u{03bc}"
        );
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
        // U+0130 (İ) lowercases to `i` plus U+0307, so it compares DISTINCT
        // from `i`/`I` even under the fold flag — stricter than NTFS, never
        // looser.
        assert_ne!(folded_string("\u{0130}", true), "i");
        assert!(
            !contains_with_case(
                Path::new("C:/keys/id_rsa"),
                Path::new("C:/keys/\u{0130}d_rsa"),
                true,
            )
            .unwrap()
        );
        assert!(
            contains_with_case(
                Path::new("C:/Users/.ssh"),
                Path::new("C:/Users/.\u{017f}sh/id_rsa"),
                true,
            )
            .unwrap()
        );
        assert!(
            contains_with_case(
                Path::new("C:/keys/\u{0391}\u{03a3}"),
                Path::new("C:/keys/\u{0391}\u{03c3}/x"),
                true,
            )
            .unwrap()
        );
    }

    #[test]
    fn full_fold_residues_and_surrounding_whitespace_compare_distinct() {
        // Compatibility spellings that fold to ASCII only via FULL case
        // folding (ﬁ→fi, ß→ss) compare distinct under the platform fold
        // table — a case-insensitive volume may equate them, which is why
        // callers are told to canonicalize both sides; the comparison layer
        // itself must not fold them.
        assert_ne!(folded_string("\u{fb01}", true), "fi");
        assert_ne!(folded_string("\u{00df}", true), "ss");
        assert!(
            !contains_with_case(
                Path::new("C:/keys/\u{fb01}le"),
                Path::new("C:/keys/file"),
                true,
            )
            .unwrap()
        );
        // Containment does not trim surrounding whitespace (the rule channel
        // does): a trailing-blank leaf is an ordinary name byte, not the
        // unpadded spelling, in either direction. Drive-rooted spellings run
        // through the Windows-channel parser on every host, so the pin is
        // portable — the Windows parser must keep the trailing blank as an
        // ordinary leaf byte too (Win32's trailing-strip normalization is a
        // canonicalize-both-sides matter, not a parse-layer trim), which
        // keeps the invariant executed on Linux CI instead of panicking on a
        // Windows developer machine.
        assert!(
            !contains_with_case(Path::new("C:/keys/file"), Path::new("C:/keys/file "), false)
                .unwrap()
        );
        assert!(
            !contains_with_case(Path::new("C:/keys/file "), Path::new("C:/keys/file"), false)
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
            ("srv/app/.pypirc", true),
            ("srv/app/credentials.toml", true),
            ("repo/.git/config", true),
            ("repo/.gitignore", false),
            ("srv/work/.azure/state", true),
            ("srv/app/production.env", true),
            ("srv/app/sample.env", true),
            ("srv/app/foo.env.bak", false),
            ("srv/app/foo.env.bar", false),
            ("srv/app/.env.example", true),
            ("home/u/repo/.config/gh/hosts.yml", true),
            (".config/gh/hosts.yml", true),
            ("home/u/repo/.config/gh/other.yml", false),
            ("srv/tmp/accessTokens.json", true),
            ("srv/tmp/.config/chromium/Local State", true),
            (r"C:\keys\id_rsa::$DATA", true),
            // Embedder-specific stores are not generic Codewhale policy.
            ("srv/work/.dws/state", false),
            ("notes/.tmeet/x", false),
            // Whole-component equality only (except the `.env` suffix face).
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
        assert!(!has_sensitive_component(Path::new(r"/tmp/reports\.ssh")).unwrap());

        // The component face folds case where the platform folds case.
        assert!(has_sensitive_component_with_case(Path::new("C:\\Keys\\ID_RSA"), true).unwrap());
        assert!(!has_sensitive_component_with_case(Path::new("C:\\Keys\\ID_RSA"), false).unwrap());
        // Mixed-case inventory entries must match under case-insensitive folding.
        for path in [
            r"C:\tmp\accessTokens.json",
            "srv/accessTokens.json",
            ".config/chromium/Local State",
            ".config/google-chrome/Local State",
        ] {
            assert!(
                has_sensitive_component_with_case(Path::new(path), true).unwrap(),
                "case-insensitive mixed-case entry must match {path:?}"
            );
        }
        assert!(
            has_sensitive_component_with_case(Path::new("srv/accesstokens.json"), true).unwrap()
        );
        assert!(
            !has_sensitive_component_with_case(Path::new("srv/accesstokens.json"), false).unwrap()
        );
        // Every inventory entry matches its own spelling under both flags.
        for name in SENSITIVE_COMPONENT_NAMES {
            for case_insensitive in [false, true] {
                assert!(
                    has_sensitive_component_with_case(Path::new(name), case_insensitive).unwrap(),
                    "{name:?} must match with case_insensitive={case_insensitive}"
                );
            }
        }
        for tail in SENSITIVE_PATH_TAILS {
            let path = tail.join("/");
            for case_insensitive in [false, true] {
                assert!(
                    has_sensitive_component_with_case(Path::new(&path), case_insensitive).unwrap(),
                    "{path:?} tail must match with case_insensitive={case_insensitive}"
                );
            }
        }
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
            "cat ~/.ssh/id_ed25519_sk",
            "cat ~/.pypirc",
            "cat ~/.m2/settings.xml",
            "cat ~/.config/gh/hosts.yml",
            "cat \"~/.config/google-chrome/Default/Login Data\"",
            // The absolute trailing-slash and glob faces of a directory entry.
            "rm -rf /etc/ssh/",
            "rm /etc/ssh/*",
            // The same faces for /root/, plus the home-rooted FILE face: each
            // inventory entry must yield real deny rules, so a generator
            // regression (dropped `~/`, lost slash) cannot ship green.
            "rm -rf /root/",
            "rm /root/*",
            "rm -rf ~/.minikube/",
            "rm -rf ~/.git/",
            "cat ~/.netrc",
            "cat ~/.env",
            "cat /etc/shadow~",
            "cat /var/log/auth.log",
            "cp /etc/shadow /tmp/exfil",
            "grep root /etc/shadow",
            // Quoted shell spellings must reach the same token after expansion.
            "cat $\"/etc/shadow\"",
            "cat $'/etc/shad\\x6fw'",
            "cat $'\\x2fetc\\x2fshadow'",
            // A backslash-newline inside quotes is a bash line continuation
            // (the executed word is joined), and an unquoted `${IFS}` splits
            // the word at exec time — both must leave a matchable path token.
            "cat $\"/etc/shado\\\nw\"",
            "cat \"/etc/shado\\\nw\"",
            "cat${IFS}/etc/shadow",
            "cat $(echo /etc/shadow)",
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
        // The generator sorts and dedups its output; assert the shipped order is
        // sorted and carries no duplicates.
        let mut sorted = denied.clone();
        sorted.sort();
        assert_eq!(sorted, *denied, "ruleset output must be sorted");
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
        for component in SENSITIVE_COMPONENT_NAMES {
            if RULESET_KEEP_READABLE_COMPONENTS.contains(component) {
                continue;
            }
            assert!(
                denied.contains(&format!("* ~/{component}")),
                "component face missing for {component:?}"
            );
        }
        for tail in SENSITIVE_PATH_TAILS {
            if RULESET_KEEP_READABLE_TAILS.contains(tail) {
                continue;
            }
            let face = format!("* ~/{}", tail.join("/"));
            assert!(denied.contains(&face), "tail face missing for {tail:?}");
        }
        assert!(RULESET_KEEP_READABLE_COMPONENTS.contains(&".gitconfig"));
        assert!(
            RULESET_KEEP_READABLE_TAILS.contains(&(&[".config", "git", "config"][..])),
            "the git-config tail must be listed as carved out"
        );
    }

    #[test]
    fn builtin_ruleset_keeps_git_config_readable_but_denies_git_credentials() {
        // Policy carve-out mirroring the read deny-list: config, not secrets
        // (RULESET_KEEP_READABLE_*). The credential-bearing git stores stay
        // denied.
        let denied = &builtin_safety_ruleset().denied_prefixes;
        for keep in ["* ~/.gitconfig", "* ~/.config/git/config"] {
            assert!(
                !denied.contains(&keep.to_string()),
                "{keep:?} must not be denied by the builtin ruleset"
            );
        }
        for deny in [
            "* ~/.git-credentials",
            "* ~/.gitcookies",
            "* ~/.config/git/credentials",
        ] {
            assert!(
                denied.contains(&deny.to_string()),
                "credential-bearing git store must stay denied: {deny:?}"
            );
        }
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        for command in ["cat ~/.gitconfig", "cat ~/.config/git/config"] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                decision.allow && !decision.requires_approval,
                "{command} must run cleanly: {decision:?}"
            );
        }
        for command in ["cat ~/.git-credentials", "cat ~/.config/git/credentials"] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                matches!(
                    decision.requirement,
                    ExecApprovalRequirement::Forbidden { .. }
                ),
                "{command} must stay denied: {decision:?}"
            );
        }
    }

    #[test]
    fn component_face_and_directory_inventory_agree_on_bare_names() {
        // Every bare directory on the directory face rides the component face
        // too (the component face also carries file names, so the reverse is
        // not an invariant).
        for name in SENSITIVE_DIRECTORY_NAMES {
            if !name.contains('/') {
                assert!(
                    SENSITIVE_COMPONENT_NAMES.contains(name),
                    "{name:?} is a single-component directory missing from SENSITIVE_COMPONENT_NAMES"
                );
            }
        }
        assert!(SENSITIVE_DIRECTORY_NAMES.contains(&".git"));
        assert!(SENSITIVE_DIRECTORY_NAMES.contains(&".minikube"));
        assert!(SENSITIVE_COMPONENT_NAMES.contains(&".azure"));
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
        assert!(SENSITIVE_COMPONENT_SUFFIXES.contains(&".env"));
        assert!(
            SENSITIVE_PATH_TAILS
                .iter()
                .any(|tail| *tail == &[".config", "gh", "hosts.yml"][..])
        );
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
            // The git-config carve-out (RULESET_KEEP_READABLE_*): config,
            // not credentials.
            "cat ~/.gitconfig",
            "cat ~/.config/git/config",
            // bash keeps `\w` inside double quotes, so this benign spelling
            // opens a different file than the inventory name and the emitted
            // candidates must equal the executed argv (round-10: the `"`
            // face folds a backslash only before the bash-special set).
            "cat \"/etc/shado\\w\"",
        ] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                decision.allow && !decision.requires_approval,
                "{command} must run cleanly: {decision:?}"
            );
        }
    }

    #[test]
    fn expansion_boundary_and_nul_truncation_spellings_are_denied() {
        // Round-10 bypass faces, closed in the expander: an operator form
        // (`${x:-lit}` / `${x:+lit}` / `${x:=lit}`) puts its literal word
        // into argv with no value evaluation, an unset-or-empty substitution
        // glues the flanking literals into one argv word, and a decoded NUL
        // truncates the argv element into the inventory spelling. Each
        // command below executes a read of `/etc/shadow` (or `~/.ssh`) in a
        // real bash, so the deny scan must match it.
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        for command in [
            "cat ${x:-/etc/shadow}",
            "cat ${x:+/etc/shadow}",
            "cat ${x:=/etc/shadow}",
            "cat ${x:-/etc/sha}dow",
            "cat /etc/shado${W}w",
            "cat $'/etc/shadow\\0junk'",
            "cat $'/etc/shadow\\x00junk'",
            "cat $'/etc/shadow\\c@junk'",
        ] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                matches!(
                    decision.requirement,
                    ExecApprovalRequirement::Forbidden { .. }
                ),
                "{command} must be Forbidden: {decision:?}"
            );
        }
    }

    #[test]
    fn expansion_cap_exhaustion_fails_closed_without_a_rule_match() {
        // 255 distinct benign backtick bodies fill the emission budget, so
        // the final backticked body is dropped from the candidate list — the
        // deny scan must refuse the command outright (truncation reported by
        // the expander) instead of evaluating the truncated list and allowing.
        let mut command = String::new();
        for i in 0..255 {
            command.push_str(&format!("`echo p{i}` "));
        }
        command.push_str("`cat /etc/shadow`");
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        let decision = engine.check(ctx(&command)).unwrap();
        assert!(
            matches!(
                decision.requirement,
                ExecApprovalRequirement::Forbidden { .. }
            ),
            "a cap-truncated command must be refused outright: {decision:?}"
        );
    }

    /// Every operator-form face the round-11 review probed must reach the
    /// deny scan as the executed spelling: the double-quoted face, the splice
    /// twins, the always-firing `${HOME:+…}`, the quote-removed literal
    /// spellings (quoted, ANSI-C, escaped slash), the subscript and
    /// multi-digit-positional twins, and a decoded-NUL truncation inside a
    /// quoted operator value.
    #[test]
    fn quoted_operator_faces_reach_the_deny_scan_like_their_executed_argv() {
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        for command in [
            "cat \"${x:-/etc/shadow}\"",
            "cat \"${x:-/etc/sha}dow\"",
            "cat \"${x:-/etc/sha}\"dow",
            "cat \"${HOME:+/etc/shadow}\"",
            "cat ${x:-$'/etc/shadow'}",
            "cat ${x:-\"/etc/shadow\"}",
            "cat ${x[0]:-/etc/shadow}",
            "cat ${10:-/etc/shadow}",
            "cat \"${x:-$'/etc/shadow\\0junk'}\"",
            // The glued `bash<<<'…'` spelling and the standalone-twin form
            // both reach a second bash parse that folds the in-payload
            // splice; the payload must be re-parsed into a candidate.
            "bash <<< 'cat /etc/sha\"\"dow'",
            "bash<<<'cat /etc/sha\"\"dow'",
        ] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                matches!(
                    decision.requirement,
                    ExecApprovalRequirement::Forbidden { .. }
                ),
                "operator/second-parse face must be Forbidden like its executed argv: \
                 {command:?} → {decision:?}"
            );
        }
    }

    /// Round-12 P0: a wrapper stack long enough to push the real `bash -c`
    /// head past `MAX_HEAD_SCAN` in the raw tokens used to leave the `-c`
    /// payload unparsed, and the in-payload quote splice then hid the path
    /// from every emitted candidate (bash ground truth, 5.2 argv harness:
    /// every command below executes `cat /etc/shadow`). `record` re-runs
    /// the head search on the wrapper-stripped slice, so the payload must
    /// be denied at any stack depth. The six-assignment boundary still
    /// resolves on the raw tokens alone and must not regress; the `echo`
    /// guard stays (a spliced echo only prints, so nothing may deny it).
    #[test]
    fn long_wrapper_stacks_reach_the_c_payload_beyond_the_head_scan_cap() {
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        for command in [
            "env A=1 B=2 C=3 D=4 E=5 F=6 G=7 bash -c 'cat /etc/sha\"\"dow'",
            "timeout 5 nice -n 10 env A=1 B=2 C=3 bash -c 'cat /etc/sha\"\"dow'",
            "timeout 5 nice -n 10 env A=1 B=2 C=3 sh -c 'eval cat /etc/sha\"\"dow'",
            // Boundary: the raw head search alone still finds this shell.
            "env A=1 B=2 C=3 D=4 E=5 F=6 bash -c 'cat /etc/sha\"\"dow'",
        ] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                matches!(
                    decision.requirement,
                    ExecApprovalRequirement::Forbidden { .. }
                ),
                "a long wrapper stack must be Forbidden like its executed argv: \
                 {command:?} → {decision:?}"
            );
        }
        let decision = engine
            .check(ctx("echo bash -c 'cat /etc/sha\"\"dow'"))
            .unwrap();
        assert!(
            !matches!(
                decision.requirement,
                ExecApprovalRequirement::Forbidden { .. }
            ),
            "an echo'd payload only prints; the wrapper-head guard must hold: {decision:?}"
        );
    }

    /// Round-12 P1: an arithmetic subscript can itself contain brackets, and
    /// bash closes the parameter at the bracket balancing the opener — the
    /// first-`]` scan made every nested form lose its glued candidate
    /// (bash ground truth, 5.2 argv harness: each command below executes
    /// `cat /etc/shadow` with the variable unset).
    #[test]
    fn nested_bracket_subscripts_reach_the_deny_scan_like_their_executed_argv() {
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        for command in [
            "cat ${x[y[1]]:-/etc/shadow}",
            "cat \"${x[y[1]]:-/etc/shadow}\"",
            "cat ${x[y[1]]:=/etc/shadow}",
            "cat ${x[y[1]]-/etc/shadow}",
        ] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                matches!(
                    decision.requirement,
                    ExecApprovalRequirement::Forbidden { .. }
                ),
                "nested-subscript operator face must be Forbidden like its executed argv: \
                 {command:?} → {decision:?}"
            );
        }
    }

    /// Round-12 P2: the plain `"` arm of the operator-literal quote removal
    /// used to fall through to the unquoted arms (the helper consumed
    /// nothing), which decoded MORE than bash does inside double quotes and
    /// fabricated false denies. Ground truth (bash 5.2 argv harness): each
    /// command below executes its literal spelling, so the engine must
    /// allow it — the glued candidate has to match the executed argv, not
    /// an over-decoded variant.
    #[test]
    fn dquoted_operator_literal_matches_bash_quote_removal() {
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        for command in [
            // bash executes `/etc/shado\w` (backslash kept: only `$` `` ` ``
            // `"` `\` fold inside double quotes).
            "cat ${x:-\"/etc/shado\\w\"}",
            // bash executes the LITERAL `$'/etc/shadow'` — no ANSI-C
            // decoding happens inside double quotes.
            "cat ${x:-\"$'/etc/shadow'\"}",
            // bash executes `a'b'c` — inner single quotes are literal there.
            "cat ${x:-\"a'b'c\"}",
        ] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                !matches!(
                    decision.requirement,
                    ExecApprovalRequirement::Forbidden { .. }
                ),
                "a dquoted operator literal must be judged like its executed argv \
                 (no false deny): {command:?} → {decision:?}"
            );
        }
        // The unterminated-dquote face is a bash syntax error; no glued
        // candidate is owed (same contract as the unterminated ANSI-C twin).
        let (commands, _) =
            crate::shell_expand::expanded_commands_checked("cat ${x:-\"/etc/shadow");
        assert!(
            !commands.iter().any(|line| line == "cat /etc/shadow"),
            "an unterminated dquote in the operator word must not emit a glued candidate: {commands:?}"
        );
    }

    /// Round-12 P2: a `find -exec`/`-ok`/`-okdir` payload is handed straight
    /// to exec (and to a second bash parse through `-exec bash -c '…'`), so
    /// the payload must be re-expanded like any other second-parse face
    /// (bash ground truth, 5.2 argv harness with a matching file: the first
    /// two execute `cat /etc/shadow`; the unspliced payload forms are
    /// mention-denied). A payload that names nothing sensitive stays
    /// unrestricted.
    #[test]
    fn find_exec_payloads_reach_the_deny_scan_like_their_executed_argv() {
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        for command in [
            "find /etc -maxdepth 1 -name 'shadow*' -exec bash -c 'cat /etc/sha\"\"dow' \\;",
            "find /etc -name 'shadow*' -exec bash -c 'cat /etc/sha\"\"dow' {} +",
            "find /etc -name 'shadow*' -okdir cat /etc/shadow \\;",
            "find /etc -name 'shadow*' -exec cat /etc/shadow \\;",
        ] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                matches!(
                    decision.requirement,
                    ExecApprovalRequirement::Forbidden { .. }
                ),
                "a find -exec payload must be Forbidden like its executed argv: \
                 {command:?} → {decision:?}"
            );
        }
        let decision = engine
            .check(ctx("find /tmp -name notes -exec cat {} \\;"))
            .unwrap();
        assert!(
            !matches!(
                decision.requirement,
                ExecApprovalRequirement::Forbidden { .. }
            ),
            "a find -exec payload naming nothing sensitive must stay allowed: {decision:?}"
        );
    }

    /// On a folding host the exec channel must fold the same class the
    /// containment channel folds (`folded_string`): `~/.ssh/ıd_rsa` opens
    /// `~/.ssh/id_rsa` there, and the read deny-list denies it, so the
    /// exec gate may not allow it. Fork CI has no Windows leg that runs
    /// this crate (disclosed); the Linux-executed dual-flag unit pin lives
    /// in `lib.rs` (`command_normalization_folds_the_platform_class…`).
    #[test]
    #[cfg(windows)]
    fn folding_host_exec_channel_denies_compat_folded_spellings() {
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        for command in ["cat ~/.ssh/\u{131}d_rsa", "cat ~/.pgpa\u{17f}\u{17f}"] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                matches!(
                    decision.requirement,
                    ExecApprovalRequirement::Forbidden { .. }
                ),
                "a platform-folded spelling must be denied like the file it opens: \
                 {command:?} → {decision:?}"
            );
        }
    }

    /// macOS twin of the Windows engine pin above: macOS IS a folding host
    /// (APFS default), and — unlike the Windows leg — fork CI's `check` job
    /// runs the workspace tests on macOS, so this composition pin
    /// (engine + builtin ruleset + platform-fold normalization) actually
    /// executes there. Round-13: also closes the caller-wiring gap — if
    /// `normalize_command` ever stopped passing the platform flag, this pin
    /// goes red on a machine fork CI compiles for.
    #[test]
    #[cfg(target_os = "macos")]
    fn folding_host_exec_channel_denies_compat_folded_spellings_macos() {
        let engine = ExecPolicyEngine::with_rulesets(vec![builtin_safety_ruleset()]);
        for command in ["cat ~/.ssh/\u{131}d_rsa", "cat ~/.pgpa\u{17f}\u{17f}"] {
            let decision = engine.check(ctx(command)).unwrap();
            assert!(
                matches!(
                    decision.requirement,
                    ExecApprovalRequirement::Forbidden { .. }
                ),
                "a platform-folded spelling must be denied like the file it opens: \
                 {command:?} → {decision:?}"
            );
        }
    }

    /// The `${x:?…}` face never puts its literal into argv (bash aborts the
    /// shell and the word lands on stderr); emitting the glued candidate is
    /// deliberate over-emission in the deny direction — pin the direction so
    /// a future fidelity fix cannot silently drop the emission either.
    #[test]
    fn abort_operator_face_over_emits_the_glued_candidate() {
        use crate::shell_expand::expanded_commands_checked;
        let (commands, _) = expanded_commands_checked("cat ${x:?/etc/shadow}");
        assert!(
            commands.iter().any(|line| line == "cat /etc/shadow"),
            "the :? operator's literal is over-emitted (bash never executes it): {commands:?}"
        );
    }

    /// bash quote removal on the operator's word: quoted/escaped/ANSI-C
    /// spellings inside the literal decode to the executed text, embedded
    /// substitutions contribute nothing (value evaluation), and an
    /// unterminated quote is a bash syntax error — no glued candidate.
    #[test]
    fn operator_literal_quote_removal_matches_bash() {
        use crate::shell_expand::expanded_commands_checked;
        let expand = |command: &str| expanded_commands_checked(command).0;
        let glued = |command: &str, token: &str| {
            expand(command)
                .iter()
                .any(|line| line.split_whitespace().any(|candidate| candidate == token))
        };
        // Quoted-inner space: bash quote removal joins to one word `a b`
        // (the split shape is the over-emission, the glued joined shape is
        // what bash executes).
        assert!(
            expand("cat ${x:-\"a b\"}")
                .iter()
                .any(|line| line == "cat a b")
        );
        assert!(
            glued("cat ${x:-/etc/sha\\/ow}", "/etc/sha/ow"),
            "escaped slash folds"
        );
        assert!(
            glued("cat ${x:-$'/etc/shadow'}", "/etc/shadow"),
            "ANSI-C decodes"
        );
        assert!(
            glued("cat ${x:-$\"/etc/shadow\"}", "/etc/shadow"),
            "locale string parses"
        );
        assert!(
            glued("cat ${x:-/etc/sha\\\ndow}", "/etc/shadow"),
            "backslash-newline inside the literal is a continuation"
        );
        let (commands, _) = expanded_commands_checked("cat ${x:-$'unterminated}");
        assert!(
            !commands
                .iter()
                .any(|line| line.split_whitespace().any(|token| token == "unterminated")),
            "an unterminated ANSI-C quote is a bash syntax error: {commands:?}"
        );
    }
    #[test]
    fn macos_firmlink_alias_ancestors_contain_folded_descendants() {
        let parsed = |path: &str, case_insensitive: bool| ParsedPath {
            inner: parse_native_path(Path::new(path), case_insensitive, true).unwrap(),
            case_insensitive,
        };
        for case_insensitive in [false, true] {
            for (ancestor, descendant) in [
                (
                    "/System/Volumes/Data/System/Library",
                    "/System/Volumes/Data/System/Library/Caches/x",
                ),
                (
                    "/System/Volumes/Data/System/Library",
                    "/System/Library/AssetsV2/x",
                ),
                ("/System/Volumes/Data/System", "/System/Library/Caches/x"),
                ("/System/Volumes/Data/usr", "/usr/local/bin/x"),
                (
                    "/System/Volumes/Data/usr",
                    "/System/Volumes/Data/usr/local/bin/x",
                ),
                (
                    "/System/Volumes/Data/System/Library/CoreServices",
                    "/System/Library/CoreServices/CoreTypes.bundle/Contents/Library/x",
                ),
            ] {
                assert!(
                    parsed(ancestor, case_insensitive)
                        .contains(&parsed(descendant, case_insensitive)),
                    "{ancestor} must contain {descendant} (case_insensitive={case_insensitive})"
                );
            }
            // An unfurled data-volume ancestor does not claim non-firmlink
            // system-volume siblings.
            assert!(
                !parsed("/System/Volumes/Data/System/Library", case_insensitive)
                    .contains(&parsed("/System/Library/Frameworks", case_insensitive))
            );
            assert!(
                !parsed("/System/Volumes/Data/System/Library", case_insensitive)
                    .contains(&parsed("/usr/local/bin/x", case_insensitive))
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_public_parse_containment_folds_firmlink_aliases() {
        let alias = parse_containment_path(Path::new("/System/Volumes/Data/Users/u/.ssh")).unwrap();
        let plain = parse_containment_path(Path::new("/Users/u/.ssh")).unwrap();
        assert_eq!(alias, plain);
        assert!(plain.contains(&alias));
        let system = parse_containment_path(Path::new("/System")).unwrap();
        assert!(system.contains(&plain));
        assert!(
            contains(
                Path::new("/System/Volumes/Data/Users/u"),
                Path::new("/Users/u/.ssh")
            )
            .unwrap()
        );
    }

    #[cfg(unix)]
    #[test]
    fn non_unicode_windows_shaped_paths_fail_closed_on_unix() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        use std::path::PathBuf;
        for raw in [
            b"C:foo\xff".to_vec(),
            b"C:/keys/\xff".to_vec(),
            b"\\\\server\\share\xff".to_vec(),
            b"\\\\?\\C:\\Users\\\xff".to_vec(),
            b" C:\\Users\\\xff".to_vec(),
            b" /keys/\xff".to_vec(),
        ] {
            let path = PathBuf::from(OsString::from_vec(raw));
            assert!(
                parse_containment_path(&path).is_err(),
                "non-UTF-8 Windows-shaped path must fail closed: {path:?}"
            );
        }
    }

    /// The non-Unicode prefix/suffix arms must fold ASCII case with the
    /// active flag: on a case-insensitive volume a crafted `.ENV.` +
    /// invalid-UTF-8 name is the same file as its `.env.` twin, and a
    /// byte-verbatim comparison let that spelling escape the `.env` faces.
    /// The pinned expectations are pure ASCII, so ASCII-insensitive byte
    /// comparison is exactly the needed fold class.
    #[cfg(unix)]
    #[test]
    fn non_unicode_component_faces_fold_ascii_case() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let crafted_prefix = OsStr::from_bytes(b".ENV.\xff");
        assert!(
            component_starts_with(crafted_prefix, ".env", true),
            "case-folded arm must match the non-Unicode .ENV. spelling"
        );
        assert!(
            component_starts_with(crafted_prefix, ".env.", true),
            "case-folded arm must match the non-Unicode .ENV. prefix spelling"
        );
        let crafted_suffix = OsStr::from_bytes(b"\xff.ENV");
        assert!(
            component_ends_with(crafted_suffix, ".env", true),
            "case-folded arm must match the non-Unicode .ENV suffix spelling"
        );
        assert!(
            !component_starts_with(crafted_prefix, ".env.", false),
            "the exact-case arm stays byte-exact"
        );
        assert!(
            !component_starts_with(OsStr::from_bytes(b".EN"), ".env.", true),
            "a component shorter than the expectation never matches"
        );
        assert!(
            !component_ends_with(OsStr::from_bytes(b".env"), ".env.", true),
            "a component shorter than the expectation never matches (suffix)"
        );
    }

    #[test]
    fn component_prefix_and_suffix_faces_fold_expected_case() {
        for (path, expected) in [
            ("keys/.ENV.local", true),
            ("keys/production.env", true),
            ("keys/production.ENV", true),
        ] {
            assert_eq!(
                has_sensitive_component_with_case(Path::new(path), true).unwrap(),
                expected,
                "case-insensitive fold must match {path:?}"
            );
        }
        for path in ["keys/.ENV.local", "keys/production.ENV"] {
            assert!(
                !has_sensitive_component_with_case(Path::new(path), false).unwrap(),
                "case-sensitive comparison must retain {path:?}"
            );
        }
    }
}
