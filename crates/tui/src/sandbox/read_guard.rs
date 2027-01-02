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
//! - **Windows alternate-volume spellings.** A home rule rooted at `C:\…` does
//!   not match the same file via an admin-share, UNC, or mapped-drive alias
//!   (`\\localhost\c$\Users\…`, `\\?\UNC\localhost\c$\…`, a `subst`/mapped
//!   drive letter, or a `\\?\Volume{guid}\…` volume-GUID spelling of a
//!   drive-lettered volume): the alias parses to a different root, so
//!   containment never matches while the OS opens the same file.
//!   Pre-existing, and shared with the containment parser's documented
//!   lexical limits.
//! - **Win32 trailing dots/spaces and 8.3 aliases (Windows).** A component
//!   spelled with trailing dots or blanks (`C:\Users\u\.ssh.\x`) or an
//!   8.3 short name lexically differs from the denied component, while
//!   Win32 normalization opens the same file — the containment parser's
//!   documented lexical limits apply here too.
//! - **A check-then-open race.** The tool layer checks the requested and
//!   resolved paths and then opens with plain `std::fs::File::open`; a local
//!   writer swapping a workspace symlink between the check and the open can
//!   point the open at a denied file. Closing it needs an open that refuses
//!   to follow the final symlink (`O_NOFOLLOW` — which the truncate tool
//!   already uses) or a post-open re-verification of what was actually
//!   opened. The window is microseconds, but it is a real face of
//!   check-then-open designs and is disclosed here for completeness.
//!
//! Treat it as a seatbelt, and keep the real controls (least-privilege
//! credentials, short-lived tokens, approval prompts) doing the real work.
//!
//! # Matching rules
//!
//! - **Deny wins.** A path matching any deny rule is refused; the only
//!   built-in exception is the carve below, and there is no user-facing allow
//!   rule that can override one. Exemptions (`sandbox_read_denylist_exempt`)
//!   subtract from the *built-in defaults* only, before matching — a path the
//!   user explicitly listed in `sandbox_denied_read_paths` can never be
//!   exempted back open.
//! - **Built-in carve.** `~/.git/config` is kept readable inside the
//!   installed `~/.git` default through the shared
//!   `RULESET_KEEP_READABLE_TAILS` table — repository configuration, not
//!   credentials, the same posture that keeps `~/.gitconfig` and
//!   `~/.config/git/config` readable. The rest of `~/.git` stays denied
//!   (committed history, objects, refs, and hooks can retain former
//!   secrets), so a sandboxed git session against a `$HOME` workspace
//!   remains restricted by design; point the workspace at the project
//!   directory, whose `.git` is ordinary workspace content. A
//!   user-configured `sandbox_denied_read_paths` entry is never carved and
//!   still denies `~/.git/config`. **The carve is enforced in-process
//!   only**: Codewhale's own read tools honor it, but the OS sandboxes
//!   cannot express a per-file exception yet — Seatbelt denies the whole
//!   `~/.git` subpath and bubblewrap masks the whole directory, so a shell
//!   command under those sandboxes still cannot read `~/.git/config` (the
//!   same in-process-only gap the `.env` filename rule has; full
//!   propagation is a specified follow-up, and `sandbox_denied_read_paths`
//!   keeps its OS-layer effect).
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
//!   rule it resolves from. Rules are resolved once, when the list is built
//!   (the single install point is engine construction); a symlink
//!   retargeted afterwards is seen through the literal candidate only until
//!   the list is rebuilt, which is within the defense-in-depth posture
//!   above.
//! - **`..` and relative paths.** Two candidates are tested. The literal one is
//!   lexically normalized (`.`/`..` folded without touching the disk), which
//!   catches traversal into a denied tree even when nothing on the path exists
//!   yet. The resolved one keeps `..` components raw and lets the OS apply
//!   them *after* resolving each symlink component — the secure order — because
//!   with `pub/link -> denied/sub`, the path `pub/link/../secret` really reads
//!   `denied/secret`; folding `..` first would hide that. When the path does
//!   not exist, the deepest existing ancestor is canonicalized (with the same
//!   raw order) and the remainder re-appended. A resolved candidate whose `..`
//!   survives all of that (every ancestor missing or unresolvable, so the
//!   comparison cannot represent it) is refused as its own `Unverifiable`
//!   denial instead of compared lexically — the one spelling class the previous
//!   matcher allowed and this matcher denies.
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

#[cfg(not(windows))]
use codewhale_execpolicy::sensitive_paths::SENSITIVE_ABSOLUTE_PREFIXES;
use codewhale_execpolicy::sensitive_paths::{
    ParsedPath, RULESET_KEEP_READABLE_TAILS, SENSITIVE_DIRECTORY_NAMES, SENSITIVE_FILE_NAMES,
    SENSITIVE_PATH_TAILS, parse_containment_path,
};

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
            // The comparison could not be made at all (either the requested
            // path's spelling or a rule built without validation could not be
            // represented). No rule produced a usable match, so the exempt
            // advice below would send the user to relax a rule that never
            // fired; the honest answer is to use an ordinary absolute spelling
            // and fix any unrepresentable configured entry.
            return format!(
                "{tool} refused to read {}{via}: a path spelling involved in this \
                 check is ambiguous or unsupported on this platform, and the \
                 sandbox read deny-list treats a comparison it cannot represent as \
                 a denial rather than guess. Read the path in its ordinary absolute \
                 form, and fix any configured deny/exempt entry that uses an \
                 unsupported spelling.",
                self.requested.display(),
            );
        }
        let guidance = if self.rule.can_exempt() {
            "This path is treated as a credential store. If it is genuinely needed, \
             add it to `sandbox_read_denylist_exempt` in your Codewhale config."
        } else {
            "This restriction applies to standard file tools. Use an authorized host tool if available."
        };
        format!(
            "{tool} refused to read {}{via}: the sandbox read deny-list blocks {}. {guidance}",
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
        /// The parsed literal spelling, cached at build time. `check` compares
        /// parsed forms instead of re-folding both sides of every
        /// (candidate × rule × spelling) pair — the base folded inside that
        /// loop, hundreds of small allocations per read across the default
        /// rule set. The parse is pure, so a
        /// spelling that parses here parses identically later. Boxed to keep
        /// `ReadDenial` (which embeds a rule) under clippy's
        /// `result_large_err` threshold; the Box is allocated once at build
        /// and comparisons stay allocation-free. `None` is a belt for callers
        /// that skipped config-time validation and keeps the fail-closed
        /// direction: an unrepresentable rule denies whatever it is consulted
        /// against.
        parsed: Option<Box<ParsedPath>>,
        /// The parsed `resolved` spelling (symlink target), when it differs
        /// from `path` and the comparison can represent it. A read is matched
        /// against both spellings: the literal one catches `/etc/sudoers` as
        /// written, this one catches `/private/etc/sudoers` — the same file,
        /// reached by the name the OS actually uses. An unrepresentable
        /// resolved spelling is dropped — rather than installed — because a
        /// dropped spelling only narrows this one rule, while an installed one
        /// would fail closed into a process-wide deny.
        parsed_resolved: Option<Box<ParsedPath>>,
        /// Human label, e.g. "SSH keys (~/.ssh)".
        label: &'static str,
        /// Whether a built-in exemption can apply to this rule.
        exemptible: bool,
    },
    /// Any file whose *name* matches, anywhere on disk. Used for `.env`, which
    /// has no fixed location.
    FileName {
        /// Human label.
        label: &'static str,
    },
    /// The comparison could not be made at all — the requested path's
    /// spelling (or, for a rule built without configuration validation, the
    /// rule's spelling) is ambiguous or unsupported on this platform (a
    /// Windows device namespace, a drive-relative form). The read is refused
    /// because an unrepresentable comparison must not be read as a safe
    /// non-match. Carries no label: it is no rule's doing.
    Unverifiable,
}

impl DenyRule {
    /// A subtree rule that also remembers where its path really leads.
    fn subtree(path: PathBuf, label: &'static str, exemptible: bool) -> Self {
        let parsed = parse_containment_path(&path).ok().map(Box::new);
        let parsed_resolved = resolved_spelling(&path)
            .and_then(|resolved| parse_containment_path(&resolved).ok())
            .map(Box::new);
        DenyRule::Subtree {
            parsed,
            parsed_resolved,
            path,
            label,
            exemptible,
        }
    }

    fn can_exempt(&self) -> bool {
        match self {
            Self::Subtree { exemptible, .. } => *exemptible,
            Self::FileName { .. } => true,
            Self::Unverifiable => false,
        }
    }

    /// True when this rule, under either spelling, lies at or below one of the
    /// pre-parsed `roots`. Exemptions subtract whole rules, so both spellings
    /// count; an exemption the comparison cannot represent subtracts nothing
    /// (the deny stays armed — fail closed). Roots are parsed once by the
    /// caller (`build`, `intersects_subtree`) instead of once per rule, per
    /// the shared module's own parse-once guidance. `alias_aware` selects
    /// non-strict [`ParsedPath::contains`] for subtree-intersection queries
    /// (macOS alias-prefix roots); exemptions pass `false` so strict
    /// containment governs subtraction.
    fn is_within_any(&self, roots: &[ParsedPath], alias_aware: bool) -> bool {
        let DenyRule::Subtree {
            parsed,
            parsed_resolved,
            ..
        } = self
        else {
            return false;
        };
        roots.iter().any(|root_parsed| {
            let contains = |rule: &ParsedPath| {
                if alias_aware {
                    root_parsed.contains(rule)
                } else {
                    root_parsed.contains_strict(rule)
                }
            };
            parsed.as_deref().is_some_and(contains)
                || parsed_resolved.as_deref().is_some_and(contains)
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
    /// Paths inside an installed built-in default that the posture keeps
    /// readable (`~/.git/config` inside the `~/.git` default — repository
    /// configuration, not credentials; git history, objects, refs, and
    /// hooks stay denied because committed history can retain former
    /// secrets). Parsed once at build; consulted by `check` only for
    /// exemptible (built-in) rules, so a user-configured deny still wins
    /// over the carve. Empty when the defaults are off.
    carved_subtrees: Vec<ParsedPath>,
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
    /// * `include_defaults` — apply the built-in credential-store set. The
    ///   built-in carve faces (the shared `RULESET_KEEP_READABLE_TAILS`
    ///   table — currently `~/.git/config` inside the `~/.git` default) are
    ///   compiled from the same switch.
    /// * `extra` — user-configured `sandbox_denied_read_paths`; these are
    ///   absolute (or `~`-prefixed) paths and are never exemptable or
    ///   carved.
    /// * `exempt` — user-configured `sandbox_read_denylist_exempt`; subtracts
    ///   from the built-in defaults only.
    #[must_use]
    pub fn build(include_defaults: bool, extra: &[PathBuf], exempt: &[PathBuf]) -> Self {
        // Each exemption is kept in both spellings too, so exempting the path a
        // denial named (`/private/etc/sudoers` on macOS) reopens the rule it
        // resolved from (`/etc/sudoers`), and vice versa. Exemptions compare
        // with strict containment (`is_within_any(..., false)`): the exact
        // alias prefixes (`/System`, `/System/Volumes`, `/System/Volumes/Data`)
        // do not subtract unrelated defaults, while a firmlink-rooted spelling
        // such as `/System/Volumes/Data/<root>/...` parses folded to the plain
        // spelling and does subtract the matching plain rule (same directory).
        let exempt_normalized: Vec<PathBuf> = exempt
            .iter()
            .filter_map(|raw| configured_root(raw))
            .flat_map(|path| {
                let resolved = resolved_spelling(&path);
                std::iter::once(path).chain(resolved)
            })
            .collect();

        let mut subtrees = Vec::new();
        let mut deny_env_files = false;

        // Parsed once for the whole subtraction loop instead of once per
        // rule; an entry the comparison cannot represent is dropped here, so
        // it subtracts nothing (same fail-closed shape as before).
        let exempt_parsed: Vec<ParsedPath> = exempt_normalized
            .iter()
            .filter_map(|root| parse_containment_path(root).ok())
            .collect();

        if include_defaults {
            // The `.env` rule has no fixed location, so its exemption is
            // name-shaped: any exempt entry whose FILE NAME is `.env` — bare
            // `.env`, `~/.env`, `some/project/.env` — disables the whole
            // filename rule. Comparing the raw string could never match: the
            // entries above were normalized to absolute paths. The name
            // comparison is case-folded on platforms whose filesystem folds
            // case, so an entry spelled `.ENV` disarms the rule there too,
            // matching the rule's own case-folded matching.
            deny_env_files = !exempt_normalized.iter().any(|p| {
                parse_containment_path(p).is_ok()
                    && p.file_name()
                        .is_some_and(|name| env_file_exact_name(&name.to_string_lossy()))
            });
            for (raw, label) in default_denied_subtrees() {
                let rule = DenyRule::subtree(normalize_lexically(&raw), label, true);
                if rule.is_within_any(&exempt_parsed, false) {
                    continue;
                }
                subtrees.push(rule);
            }
        }

        // User-listed denies are appended last and are NOT filtered by the
        // exempt list: deny wins over allow, without exception.
        for raw in extra {
            if let Some(path) = configured_root(raw) {
                subtrees.push(DenyRule::subtree(
                    path,
                    "a path in `sandbox_denied_read_paths`",
                    false,
                ));
            }
        }

        // Built-in carve faces: paths inside an installed default that the
        // posture keeps readable (see `RULESET_KEEP_READABLE_TAILS` — one
        // shared table across the ruleset builder and this guard). Only
        // meaningful when the defaults are installed; the table carries
        // home-relative component tails, so each is rooted under the active
        // home and parsed once here so `check` stays allocation-free. A
        // spelling the comparison cannot represent subtracts nothing (fail
        // closed); a homeless environment installs no carve (and no home
        // defaults either).
        let carved_subtrees = if include_defaults {
            match dirs::home_dir() {
                Some(home) => RULESET_KEEP_READABLE_TAILS
                    .iter()
                    .filter_map(|tail| {
                        configured_root(&home.join(tail.iter().collect::<PathBuf>()))
                    })
                    .filter_map(|path| parse_containment_path(&path).ok())
                    .collect(),
                None => Vec::new(),
            }
        } else {
            Vec::new()
        };

        Self {
            subtrees,
            deny_env_files,
            carved_subtrees,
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

    /// Whether this root could reach a denied subtree by walking descendants.
    pub(crate) fn intersects_subtree(&self, root: &Path) -> bool {
        let root = normalize_lexically(root);
        let resolved = canonicalize_best_effort(&root);
        if self.check(&root).is_err() {
            return true;
        }
        // Parsed once for the whole rule scan instead of once per rule.
        let roots_parsed: Vec<ParsedPath> = [&root, &resolved]
            .iter()
            .filter_map(|path| parse_containment_path(path).ok())
            .collect();
        self.subtrees
            .iter()
            .any(|rule| rule.is_within_any(&roots_parsed, true))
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

        let mut default_denial = None;
        let mut comparison_unverifiable = false;
        let mut unverifiable_via_symlink = false;
        // Without a symlink the two candidates are identical; scanning the
        // second spelling would duplicate the whole rule loop for nothing.
        let resolved_candidate = via_symlink.then_some((&resolved, &resolved_parsed));
        for (candidate_path, candidate_parsed) in
            std::iter::once((&literal, &literal_parsed)).chain(resolved_candidate)
        {
            let candidate_via_symlink = via_symlink && candidate_path == &resolved;
            if default_denial.is_none() && self.deny_env_files && is_env_file(candidate_path) {
                default_denial = Some(ReadDenial {
                    requested: requested.to_path_buf(),
                    rule: DenyRule::FileName {
                        label: "environment files (`.env`, `.env.<name>`)",
                    },
                    via_symlink: candidate_via_symlink,
                });
            }
            let Some(candidate) = candidate_parsed.as_ref() else {
                // The candidate spelling cannot be compared at all. Keep
                // scanning the other candidate and rules so a real configured
                // match can still win attribution, but fail closed below if
                // nothing matched.
                comparison_unverifiable = true;
                unverifiable_via_symlink |= candidate_via_symlink;
                continue;
            };
            for rule in &self.subtrees {
                let DenyRule::Subtree {
                    parsed: rule_parsed,
                    parsed_resolved,
                    ..
                } = rule
                else {
                    continue;
                };
                let Some(rule_parsed) = rule_parsed.as_deref() else {
                    // A rule spelling that cannot be compared likewise fails
                    // closed below; keep looking for a concrete match first.
                    comparison_unverifiable = true;
                    unverifiable_via_symlink |= candidate_via_symlink;
                    continue;
                };
                let hit = rule_parsed.contains(candidate)
                    || parsed_resolved
                        .as_deref()
                        .is_some_and(|real| real.contains(candidate));
                if hit {
                    // A built-in carve (`~/.git/config` inside the installed
                    // `~/.git` default) reopens exactly that subpath for the
                    // built-in rule set: the matching exemptible rule does
                    // not win attribution, and later rules still scan. A
                    // user-configured deny (`can_exempt() == false`) is
                    // never carved — deny wins over allow, without
                    // exception, for paths the user listed themselves.
                    if rule.can_exempt()
                        && self
                            .carved_subtrees
                            .iter()
                            .any(|carve| carve.contains(candidate))
                    {
                        continue;
                    }
                    let denial = ReadDenial {
                        requested: requested.to_path_buf(),
                        rule: rule.clone(),
                        via_symlink: candidate_via_symlink,
                    };
                    // A configured match controls the guidance even when a
                    // built-in rule also covers one spelling of the path.
                    if !rule.can_exempt() {
                        return Err(denial);
                    }
                    default_denial.get_or_insert(denial);
                }
            }
        }

        if let Some(denial) = default_denial {
            return Err(denial);
        }
        if comparison_unverifiable {
            return Err(ReadDenial {
                requested: requested.to_path_buf(),
                rule: DenyRule::Unverifiable,
                via_symlink: unverifiable_via_symlink,
            });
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
    } else {
        // A poisoned lock means some earlier panic happened while the list
        // was being swapped. The stale (or fallback) list stays in force —
        // fail-safe, not fail-open — but config was accepted without being
        // applied, which must stay visible.
        eprintln!(
            "sandbox read deny-list lock poisoned; the freshly resolved deny-list was NOT installed"
        );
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
/// `.env.example`, `.env.sample`, `.env.template`, `.env.defaults`,
/// `.env.dist`, or `.env.schema`. Those are committed placeholders that a
/// coding agent has a legitimate, routine reason to read (they document
/// which variables a project needs), and denying them would break ordinary
/// development for no security gain — they contain no secrets by
/// construction.
///
/// A non-UTF-8 filename compares through its raw bytes instead of returning
/// false: on a case-insensitive volume a name spelled `.ENV.` + invalid
/// UTF-8 is the same file as its `.env.` twin, and a plain non-Unicode
/// `.env.` + junk suffix is the `.env.*` face everywhere — either spelling
/// must deny. The pinned prefix is pure ASCII, so ASCII-only case-
/// insensitive byte comparison is exactly the needed fold class.
/// The exact-name face of the `.env` filename rule — the face both the rule
/// itself and the exemption disarm in `build` test against, so the `.env`
/// literal is decided in one place (the byte-level twin keeps its own
/// channel-appropriate comparison).
fn env_file_exact_name(name: &str) -> bool {
    fold_case_str(name) == ".env"
}

fn is_env_file(path: &Path) -> bool {
    let Some(name) = path.file_name() else {
        return false;
    };
    let Some(text) = name.to_str() else {
        return is_env_file_bytes(name.as_encoded_bytes());
    };
    if env_file_exact_name(text) {
        return true;
    }
    let name = fold_case_str(text);
    let Some(suffix) = name.strip_prefix(".env.") else {
        return false;
    };
    const PLACEHOLDER_SUFFIXES: &[&str] = &[
        "example", "sample", "template", "defaults", "dist", "schema",
    ];
    !PLACEHOLDER_SUFFIXES.contains(&suffix)
}

/// Byte-level twin of [`is_env_file`] for non-UTF-8 filenames. The exact
/// and prefix faces are pure ASCII, so on a case-folding platform the byte
/// comparison folds ASCII-insensitively; on a case-sensitive one it is
/// exact. A non-UTF-8 name cannot BE one of the placeholder files (their
/// names are pure ASCII), so every `.env.`-prefixed match here denies —
/// including a name whose tail merely starts with a placeholder word, such
/// as `.env.example` + invalid bytes, where the broken tail means the file
/// cannot be the committed placeholder. Deny direction throughout.
fn is_env_file_bytes(bytes: &[u8]) -> bool {
    let case_folds = codewhale_execpolicy::platform_paths_are_case_insensitive();
    let eq = |expected: &[u8]| {
        bytes.len() == expected.len()
            && bytes.iter().zip(expected).all(|(a, b)| {
                if case_folds {
                    a.eq_ignore_ascii_case(b)
                } else {
                    a == b
                }
            })
    };
    let starts_with = |expected: &[u8]| {
        bytes.len() > expected.len()
            && bytes[..expected.len()].iter().zip(expected).all(|(a, b)| {
                if case_folds {
                    a.eq_ignore_ascii_case(b)
                } else {
                    a == b
                }
            })
    };
    if eq(b".env") {
        return true;
    }
    // The suffix is non-UTF-8 by construction in this arm (the UTF-8 arm
    // handled every valid spelling), so the placeholder carve-outs — all
    // valid ASCII — cannot match: deny.
    starts_with(b".env.")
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
/// - `~/.git` as a tree is DENIED — committed history (objects, packs) can
///   retain secrets that were added and later removed — but `~/.git/config`
///   is carved back open through the shared `RULESET_KEEP_READABLE_TAILS`
///   table: repo-local configuration, not credentials, the same posture as
///   `~/.gitconfig`. A sandboxed git session against a `$HOME` workspace
///   therefore stays restricted by design; point the workspace at the
///   project directory instead.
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
    default_denied_subtrees_for_home(dirs::home_dir())
}

fn default_denied_subtrees_for_home(home: Option<PathBuf>) -> Vec<(PathBuf, &'static str)> {
    let Some(home) = home else {
        // No home directory: only the machine-wide entries are meaningful.
        return machine_wide_denied_subtrees();
    };
    let h = |rel: &str| home.join(rel);

    // Home-rooted generic extras not expressed by the shared inventory
    // constants, and read-guard-specific credential stores. Declared before
    // the tail derivation so the covered-by-face check can see their
    // installed faces: a tail under an extras face (`.config/chromium/Local
    // State` under the Chromium profile rule) must not install ahead of the
    // specific face and steal its label with the generic one.
    const EXTRA_FACES: &[(&str, &str)] = &[
        // --- Cloud provider credentials ---
        (".oci", "Oracle Cloud credentials (~/.oci)"),
        (
            ".config/doctl",
            "DigitalOcean credentials (~/.config/doctl)",
        ),
        (".config/fly", "Fly.io credentials (~/.config/fly)"),
        (".vercel", "Vercel credentials (~/.vercel)"),
        (
            ".wrangler/config",
            "Cloudflare credentials (~/.wrangler/config)",
        ),
        (".config/glab-cli", "GitLab CLI tokens (~/.config/glab-cli)"),
        // --- Package-registry and network credential files ---
        ("_netrc", "netrc credentials (~/_netrc)"),
        (".my.cnf", "MySQL credentials (~/.my.cnf)"),
        (".pypirc", "PyPI auth tokens (~/.pypirc)"),
        (
            ".cargo/credentials",
            "crates.io token (~/.cargo/credentials)",
        ),
        (
            ".cargo/credentials.toml",
            "crates.io token (~/.cargo/credentials.toml)",
        ),
        (".m2/settings-security.xml", "Maven master password (~/.m2)"),
        // --- Codewhale's own credential stores ---
        // Duplicated with `tools::file::is_codewhale_credential_path` on
        // purpose: that guard is scoped to the *active* config, this one is
        // unconditional, and neither should depend on the other still
        // existing.
        (
            ".codewhale/secrets",
            "Codewhale secret store (~/.codewhale/secrets)",
        ),
        (
            ".deepseek/secrets",
            "Codewhale secret store (~/.deepseek/secrets)",
        ),
        // --- Browser profiles (cookies, saved passwords, session tokens) ---
        (".mozilla", "Firefox profile (~/.mozilla)"),
        (".config/chromium", "Chromium profile (~/.config/chromium)"),
        (
            ".config/BraveSoftware",
            "Brave profile (~/.config/BraveSoftware)",
        ),
    ];

    // The generic directory/file/tail inventory is the single source for the
    // shared home faces; the extras above complete the home defaults.
    let mut out = Vec::new();
    // Carve-out note: this derivation special-cases `.docker` and `.env`
    // inline while the tail face goes through the shared
    // `RULESET_KEEP_READABLE_TAILS` table. Two mechanisms coexist because
    // the inline skips predate the shared table; promote them if a third
    // skip ever appears. The ruleset builder's `~/.gitconfig` carve-out
    // lives at that builder (`RULESET_KEEP_READABLE_COMPONENTS` is private
    // to it — read_guard never installs the component face).
    for dir in SENSITIVE_DIRECTORY_NAMES {
        // read_guard deliberately denies only `~/.docker/config.json`, not
        // the whole `~/.docker` tree that docker build reads.
        if *dir == ".docker" {
            continue;
        }
        out.push((h(dir), shared_home_label(dir)));
    }
    // Dirs install before files, so a per-file face that sits under an
    // installed directory face (`.ssh/id_rsa` under `~/.ssh`,
    // `.aws/credentials` under `~/.aws`) can never win attribution — the
    // parent rule already matched and `get_or_insert` keeps the first
    // match. They are harmless duplication kept for label clarity and the
    // inventory-is-the-source posture, not reachable deny faces.
    for file in SENSITIVE_FILE_NAMES {
        // `.env` is enforced by the filename rule below (and its exemption is
        // name-shaped), so it does not need a home-rooted subtree rule.
        if *file == ".env" {
            continue;
        }
        out.push((h(file), shared_home_label(file)));
    }
    for tail in SENSITIVE_PATH_TAILS {
        // The keep-readable configuration carve-out is the shared
        // `RULESET_KEEP_READABLE_TAILS` table: the ruleset builder and this
        // derivation skip the same tail through one source of truth (git
        // reads its config constantly, and this is configuration, not
        // credentials).
        if RULESET_KEEP_READABLE_TAILS.contains(tail) {
            continue;
        }
        let rel = tail.join("/");
        // A tail already covered by an installed directory/file face —
        // shared-inventory (`.config/google-chrome/Local State` under the
        // chrome directory rule) or extras (`.config/chromium/Local State`
        // under the Chromium profile rule) — does not need its own rule; the
        // first matching default wins attribution either way.
        let covered_by_face = SENSITIVE_DIRECTORY_NAMES
            .iter()
            .filter(|dir| **dir != ".docker")
            .any(|dir| {
                rel.len() > dir.len() && rel.starts_with(dir) && rel[dir.len()..].starts_with('/')
            })
            || SENSITIVE_FILE_NAMES.contains(&rel.as_str())
            || EXTRA_FACES.iter().any(|(dir, _)| {
                rel.len() > dir.len() && rel.starts_with(dir) && rel[dir.len()..].starts_with('/')
            });
        if covered_by_face {
            continue;
        }
        out.push((h(&rel), shared_home_label(&rel)));
    }

    out.extend(EXTRA_FACES.iter().map(|(rel, label)| (h(rel), *label)));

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

    for (path, label) in machine_wide_denied_subtrees() {
        // When the process runs as root (containers, CI), `/root` (Linux) or
        // `/var/root` (macOS) is the active home. Installing that machine-wide
        // rule would deny the entire workspace. Compare both literal and
        // canonicalized spellings: on macOS `/var/root` canonicalizes to
        // `/private/var/root`, and an active home spelled canonically must
        // still skip the rule (and its resolved spelling).
        if machine_rule_contains_home(&path, &home) {
            continue;
        }
        out.push((path, label));
    }
    out
}

// User-facing labels parallel the shared inventory: an entry not listed in
// these maps falls back to the generic "sensitive credential path" label
// (and `system_credential_label` does the same for machine rules) — the
// denial still fires, only the message is generic. Note the fallback is not
// just for future entries: most of SENSITIVE_FILE_NAMES (the per-file faces
// under `.ssh`/`.kube`/`.aws`/browser profiles and friends) deliberately
// uses the generic label today, since the covering directory rule already
// names the store. Extend the label maps whenever the shared inventory grows
// a face the read guard installs and whose store deserves its own message.
fn shared_home_label(rel: &str) -> &'static str {
    match rel {
        ".ssh" => "SSH keys and known-hosts (~/.ssh)",
        ".gnupg" => "GnuPG keyring (~/.gnupg)",
        ".gnupg/private-keys-v1.d" => "GnuPG private keys (~/.gnupg/private-keys-v1.d)",
        ".aws" => "AWS credentials (~/.aws)",
        ".config/gcloud" => "Google Cloud credentials (~/.config/gcloud)",
        "gcloud" => "Google Cloud credentials (~/gcloud)",
        ".azure" => "Azure credentials (~/.azure)",
        ".kube" => "Kubernetes credentials (~/.kube)",
        ".config/google-chrome" => "Chrome profile (~/.config/google-chrome)",
        ".mozilla/firefox" => "Firefox profile (~/.mozilla/firefox)",
        ".password-store" => "pass password store (~/.password-store)",
        ".git" => "Git metadata (~/.git)",
        ".minikube" => "minikube credentials (~/.minikube)",
        ".pgp" => "PGP keys (~/.pgp)",
        ".gpg" => "GnuPG legacy keyring (~/.gpg)",
        "credentials" => "home credential file (~/credentials)",
        "secrets" => "home secrets file (~/secrets)",
        "credentials.json" => "home credential file (~/credentials.json)",
        ".netrc" => "netrc credentials (~/.netrc)",
        ".git-credentials" => "stored git credentials (~/.git-credentials)",
        ".envrc" => "direnv credentials (~/.envrc)",
        ".pgpass" => "PostgreSQL password file (~/.pgpass)",
        ".npmrc" => "npm auth tokens (~/.npmrc)",
        // Inventory tail faces installed by `default_denied_subtrees_for_home`
        // (the bare `.docker` directory deliberately has no entry: only
        // `~/.docker/config.json` is denied, and the derivation skips the
        // directory before labeling).
        ".config/gh/hosts.yml" => "GitHub CLI tokens (~/.config/gh/hosts.yml)",
        ".gradle/gradle.properties" => "Gradle credentials (~/.gradle/gradle.properties)",
        ".config/sops/age/keys.txt" => "SOPS age private key (~/.config/sops/age)",
        ".m2/settings.xml" => "Maven settings credentials (~/.m2/settings.xml)",
        ".config/git/credentials" => "stored git credentials (~/.config/git/credentials)",
        ".config/containers/auth.json" => {
            "container registry auth (~/.config/containers/auth.json)"
        }
        ".android/debug.keystore" => "Android debug keystore (~/.android/debug.keystore)",
        ".docker/config.json" => "Docker registry auth (~/.docker/config.json)",
        _ => "sensitive credential path",
    }
}

// One function per target instead of cfg-gated `extend`/`push` arms: with the
// arms compiled out, a shared `let mut` binding ends up mutated nowhere and
// `unused_mut` (denied workspace-wide) breaks the build — on Windows for the
// whole list, and on Linux for a macOS-only push. The lists are per-host on
// purpose: the POSIX machine paths below are not Windows system paths.
// (`normalize_lexically` on Windows rewrites `/etc/shadow` to a
// current-drive-rooted `C:\etc\shadow` rule, so the old Windows list only
// guarded accidental drive-root paths; Windows now relies on the home defaults
// instead — this crate carries no Windows-native AppData credential inventory.)
/// Shared-inventory absolute prefixes the read guard deliberately does NOT
/// install as machine-wide rules: hiding virtual filesystems would break
/// ordinary shell/tool use. Kept next to the machine-rule derivation (and
/// reused by the coverage test) so a new exclusion lands in exactly one
/// place. (The shared component/tail faces cover names, not absolute
/// prefixes; `/proc/` and `/sys/` stay readable under the default rule set.)
const EXCLUDED_MACHINE_PREFIXES: [&str; 2] = ["/proc/", "/sys/"];

#[cfg(not(windows))]
fn posix_machine_wide_denied_subtrees() -> Vec<(PathBuf, &'static str)> {
    SENSITIVE_ABSOLUTE_PREFIXES
        .iter()
        .filter(|prefix| !EXCLUDED_MACHINE_PREFIXES.contains(&**prefix))
        .map(|prefix| (PathBuf::from(prefix), system_credential_label(prefix)))
        .collect()
}

#[cfg(not(windows))]
fn system_credential_label(prefix: &str) -> &'static str {
    match prefix {
        "/etc/shadow" => "system password hashes (/etc/shadow)",
        "/etc/shadow-" => "system password hashes backup (/etc/shadow-)",
        "/etc/shadow.bak" => "system password hashes backup (/etc/shadow.bak)",
        "/etc/shadow~" => "system password hashes editor backup (/etc/shadow~)",
        "/etc/gshadow" => "group password hashes (/etc/gshadow)",
        "/etc/gshadow-" => "group password hashes backup (/etc/gshadow-)",
        "/etc/gshadow.bak" => "group password hashes backup (/etc/gshadow.bak)",
        "/etc/gshadow~" => "group password hashes editor backup (/etc/gshadow~)",
        "/etc/sudoers" => "sudoers policy (/etc/sudoers)",
        "/etc/sudoers-" => "sudoers policy backup (/etc/sudoers-)",
        "/etc/sudoers.bak" => "sudoers policy backup (/etc/sudoers.bak)",
        "/etc/sudoers~" => "sudoers policy editor backup (/etc/sudoers~)",
        "/etc/sudoers.d/" => "sudoers fragments directory (/etc/sudoers.d/)",
        "/etc/ssh/" => "system SSH host keys (/etc/ssh)",
        "/root/" => "root account home (/root/)",
        "/var/root/" => "root account home (/var/root/)",
        "/etc/security/opasswd" => "pam_unix password history (/etc/security/opasswd)",
        "/var/log/auth" => "system authentication log (/var/log/auth)",
        "/var/log/auth.log" => "system authentication log (/var/log/auth.log)",
        _ => "system credential path",
    }
}

#[cfg(target_os = "macos")]
fn machine_wide_denied_subtrees() -> Vec<(PathBuf, &'static str)> {
    let mut out = posix_machine_wide_denied_subtrees();
    out.push((
        PathBuf::from("/Library/Keychains"),
        "system keychain (/Library/Keychains)",
    ));
    out
}

#[cfg(not(any(windows, target_os = "macos")))]
fn machine_wide_denied_subtrees() -> Vec<(PathBuf, &'static str)> {
    posix_machine_wide_denied_subtrees()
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
/// (each surviving `..` included) to the deepest ancestor that still
/// canonicalizes — an existing ancestor whose canonicalization fails
/// (`EACCES`, `ELOOP`) is skipped the same way, leaving the unverified rest
/// verbatim, which can only under-match within the same privilege the caller
/// already has — and re-append the remaining components verbatim, in original
/// order. The re-appended suffix comes from `components()`, not
/// `file_name()`: `file_name()` returns `None` for a `..`-terminated path, so
/// a `file_name()` walk would silently drop a surviving `..` and fabricate a
/// sibling of the resolved ancestor. A surviving `..` instead fails
/// `parse_containment_path` and the read is denied as `Unverifiable` — the
/// spelling cannot be resolved, so nothing about it is compared. The old
/// lexical-first fold popped symlinks out of existence instead.
fn canonicalize_best_effort(path: &Path) -> PathBuf {
    let absolute = absolutize_raw(path);
    if let Ok(resolved) = std::fs::canonicalize(&absolute) {
        return resolved;
    }

    let components: Vec<_> = absolute.components().collect();
    // The walk visits ancestors leaf-first, so the remainder accumulates in
    // reverse; the re-append below reverses it back into original order (a
    // surviving `..` is order-insensitive — it is refused by the parser
    // either way). Round 6: dropping that reversal scrambled every
    // multi-component missing tail and mis-installed resolved spellings.
    let mut suffix: Vec<OsString> = Vec::new();
    for take in (1..components.len()).rev() {
        suffix.push(components[take].as_os_str().to_os_string());
        let parent: PathBuf = components[..take].iter().collect();
        if let Ok(resolved) = std::fs::canonicalize(&parent) {
            let mut out = resolved;
            for name in suffix.iter().rev() {
                out.push(name);
            }
            return out;
        }
    }
    absolute
}

/// Case-fold when — and only when — the platform's default filesystem is
/// case-insensitive, keyed off the shared execpolicy predicate so the two
/// crates cannot drift apart. Folding on Linux would deny `~/.SSH` on a
/// system where that is a genuinely different directory. Note this fold is
/// deliberately plain `to_lowercase()`: the containment parser's richer
/// fold table (compat folds for U+017F/U+0131/U+03C2/U+00B5) is applied on
/// the parsed side, so this channel is stricter-than-inventory for ſ-style
/// names. The divergence from `execpolicy::sensitive_paths::folded_string`
/// is safe HERE because this channel's needles (`.env`, `.env.<name>`, and
/// the placeholder suffixes) are pure ASCII: plain lowercasing and the
/// compat fold produce identical needles, so the fold classes coincide and
/// only the candidate side can differ — which can only over-block
/// (fail-closed), never open a deny path.
fn fold_case_str(text: &str) -> String {
    if codewhale_execpolicy::platform_paths_are_case_insensitive() {
        text.to_lowercase()
    } else {
        text.to_string()
    }
}

/// True when a machine-wide rule path contains the active home under any
/// literal or canonicalized spelling. Used to keep the active root home (and
/// any home beneath `/root` or `/var/root`) readable; comparing resolved
/// spellings handles macOS `/private/var/root` and symlinked homes. The skip
/// keys on the configured home directory, not the process euid: a non-root
/// process with `HOME=/root` also skips those rules, and the OS's own
/// permissions are what actually guard `/root` there.
///
/// The `HOME=/` extreme is benign by the same comparison direction: the
/// empty home-component list is a prefix of nothing except a bare-`/` rule,
/// and no built-in machine rule is `/` (the inventory never installs one),
/// so in that environment every machine rule still installs. Only homes
/// set at or beneath an actual rule root (`/root`, `/var/root`,
/// `/root/.ssh`) skip rules.
///
/// Containment includes equality, so a home set *inside* a machine-rule path
/// (`HOME=/root/.ssh`) also skips that rule and lands the home-derived faces
/// one level too deep. Controlling the harness process's environment already
/// exceeds this module's threat model ("What this is NOT" above), but the
/// face is worth knowing when diagnosing a suspiciously permissive root
/// sandbox.
fn machine_rule_contains_home(rule: &Path, home: &Path) -> bool {
    let home_literal = normalize_lexically(home);
    let mut homes = vec![home_literal.clone()];
    if let Some(resolved) = resolved_spelling(&home_literal) {
        homes.push(resolved);
    }
    let rule_literal = normalize_lexically(rule);
    let mut rules = vec![rule_literal.clone()];
    if let Some(resolved) = resolved_spelling(&rule_literal) {
        rules.push(resolved);
    }
    rules.iter().any(|rule| {
        let Ok(rule_parsed) = parse_containment_path(rule) else {
            return false;
        };
        homes.iter().any(|home| {
            parse_containment_path(home).is_ok_and(|home_parsed| {
                // Non-strict `contains` on purpose: a rule containing an
                // alias-prefix of the home (macOS firmlink spelling) masks
                // the same workspace the plain spelling would, so the skip
                // must fire for the alias too.
                rule_parsed.contains(&home_parsed)
            })
        })
    })
}

/// The literal spelling a configured deny-root or exemption entry installs as:
/// `~` expanded, lexically normalized, with raw-empty entries skipped
/// (`build`'s extra/exempt loops and both validators consume this, so
/// validation sees exactly the installed spelling).
fn configured_root(raw: &Path) -> Option<PathBuf> {
    if raw.as_os_str().is_empty() {
        return None;
    }
    Some(normalize_lexically(&expand_home_prefix(raw.to_path_buf())))
}

/// The best-effort resolved spelling when it differs and the comparison can
/// represent it — the single drop condition mirrored by
/// [`DenyRule::subtree`], `build`'s exempt loop, and both validators. An
/// unparseable literal is not canonicalized: there is nothing representable
/// to resolve for validation, and configuration validation rejects it first.
///
/// A rule configured against a *dangling* symlink alias (the alias itself
/// missing or pointing at nothing) captures no resolved spelling: the
/// best-effort walk bottoms out at the deepest existing ancestor and
/// re-appends the literal remainder, which equals the installed spelling.
/// When the target appears later, the literal candidate still matches only
/// if its spelling matches — the alias-resolved face is picked up at the
/// next list rebuild, the same rebuild-timing window the module doc
/// discloses above.
fn resolved_spelling(installed: &Path) -> Option<PathBuf> {
    if parse_containment_path(installed).is_err() {
        return None;
    }
    let resolved = canonicalize_best_effort(installed);
    (resolved != installed && parse_containment_path(&resolved).is_ok()).then_some(resolved)
}

/// Both spellings validation checks for an entry: the literal install form
/// and the best-effort resolved form, kept only when it differs AND the
/// comparison can represent it — shared with [`DenyRule::subtree`] and
/// `build`'s exempt loop through [`resolved_spelling`]. The literal spelling
/// is validated separately, so an unrepresentable symlink target does not
/// reject a valid literal configuration.
fn install_spellings(installed: &Path) -> Vec<PathBuf> {
    let mut spellings = vec![installed.to_path_buf()];
    if let Some(resolved) = resolved_spelling(installed) {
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

/// Validate user-configured `sandbox_denied_read_paths` entries before the
/// policy installs.
///
/// A configured root the path comparison cannot represent — a Windows
/// device-namespace path such as `\\.\PhysicalDrive0` or
/// `\\?\GLOBALROOT\...` on Windows (on Unix those spellings normalize into
/// ordinary native paths — cwd-joined absolute — and are representable) —
/// parses no further than the
/// comparison layer, and `check`'s fail-closed comparison turns every such
/// error into a matching denial: one unsupported entry would refuse
/// otherwise-permitted reads for the whole process. Reject the entry at
/// configuration time instead, naming the offending raw and installed value.
/// The transform mirrors [`ReadDenylist::build`]'s extra-list loop (`~`
/// expansion, lexical normalization, raw-empty entries skipped); relative
/// entries resolve against the process cwd at validation and again at build,
/// so absolute or `~` paths are recommended. If the cwd changes between the
/// two, an entry can install a spelling that fails to parse — the runtime
/// backstop is fail-closed (such a rule denies as `Unverifiable` rather than
/// silently passing reads).
pub fn validate_configured_deny_roots(extra: &[PathBuf]) -> std::result::Result<(), String> {
    validate_configured_entries(extra, "deny root")
}

/// Validate user-configured `sandbox_read_denylist_exempt` entries before the
/// policy installs.
///
/// The deny list gets the loud error because an unrepresentable root denies
/// everything; an unrepresentable *exemption* is quieter — it silently fails
/// to subtract its rule, so a user exemption can quietly do nothing while
/// every read it meant to allow stays denied. It shares the literal/resolved
/// transform and raw-empty skip with [`ReadDenylist::build`]'s exempt loop
/// ([`configured_root`], [`resolved_spelling`]), so the operator hears about
/// an unrepresentable entry at configuration time instead.
pub fn validate_configured_denylist_exempt(exempt: &[PathBuf]) -> std::result::Result<(), String> {
    validate_configured_entries(exempt, "exempt entry")
}

/// Shared loop behind both validators — the bodies were line-for-line
/// identical except for the entry kind named in the error.
fn validate_configured_entries(entries: &[PathBuf], kind: &str) -> std::result::Result<(), String> {
    for raw in entries {
        let Some(path) = configured_root(raw) else {
            continue;
        };
        for spelling in install_spellings(&path) {
            require_representable(&spelling, kind)
                .map_err(|reason| format!("{reason} (configured entry: {})", raw.display()))?;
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
        let unsupported = Path::new(r"\\.\PhysicalDrive0");
        // The comparison cannot represent this spelling on any host: the
        // string routes to the Windows parser everywhere, and a device
        // namespace parses no further than the comparison layer.
        assert!(parse_containment_path(unsupported).is_err());

        let rule = DenyRule::subtree(
            PathBuf::from(r"C:\credential-store"),
            "test credential store",
            false,
        );
        // `build`/`intersects_subtree` pre-parse the roots and drop the
        // unrepresentable ones, so the rule sees an empty root list.
        let roots_parsed: Vec<ParsedPath> = [unsupported]
            .iter()
            .filter_map(|root| parse_containment_path(root).ok())
            .collect();
        assert!(roots_parsed.is_empty());
        assert!(!rule.is_within_any(&roots_parsed, false));
    }

    #[test]
    fn unparseable_rule_fails_closed_with_unverifiable() {
        let list = ReadDenylist {
            subtrees: vec![DenyRule::Subtree {
                path: PathBuf::from(r"C:\credential-store"),
                parsed: None,
                parsed_resolved: None,
                label: "test credential store",
                exemptible: true,
            }],
            deny_env_files: false,
            carved_subtrees: Vec::new(),
        };
        let denial = list
            .check(Path::new("/tmp/ordinary.txt"))
            .expect_err("an unparseable rule must fail closed");
        assert!(matches!(denial.rule, DenyRule::Unverifiable));
        let message = denial.message("read_file");
        assert!(message.contains("ambiguous"), "{message}");
        assert!(message.contains("ordinary absolute form"), "{message}");
        assert!(!message.contains("test credential store"), "{message}");
        assert!(
            !message.contains("sandbox_read_denylist_exempt"),
            "{message}"
        );
        assert!(
            !message.contains("Use an authorized host tool"),
            "{message}"
        );
        assert!(!DenyRule::Unverifiable.can_exempt());
    }

    #[test]
    fn unparseable_rule_does_not_mask_a_later_configured_match() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("secret");
        let unparseable = DenyRule::Subtree {
            path: PathBuf::from(r"C:\credential-store"),
            parsed: None,
            parsed_resolved: None,
            label: "unparseable test rule",
            exemptible: true,
        };
        let configured = DenyRule::subtree(root.clone(), "configured secret tree", false);
        let list = ReadDenylist {
            subtrees: vec![unparseable, configured],
            deny_env_files: false,
            carved_subtrees: Vec::new(),
        };
        let denial = list
            .check(&root.join("file.txt"))
            .expect_err("the configured rule must still deny");
        assert_eq!(denial.rule.describe(), "configured secret tree");
    }

    #[cfg(windows)]
    #[test]
    fn zero_subtree_unrepresentable_candidate_still_fails_closed() {
        let list = ReadDenylist {
            subtrees: Vec::new(),
            deny_env_files: true,
            carved_subtrees: Vec::new(),
        };
        let denial = list
            .check(Path::new(r"\\.\PhysicalDrive0"))
            .expect_err("an unrepresentable candidate must fail closed even with no rules");
        assert!(matches!(denial.rule, DenyRule::Unverifiable));
    }

    // The end-to-end face of the fail-closed comparison above: a requested
    // path the comparison cannot represent is denied through check() itself,
    // and the denial is honest about the cause instead of blaming whichever
    // rule was consulted first. Windows-only by reachability: the spelling is
    // verbatim-absolute only where the platform sees it as absolute — on a
    // POSIX host it cwd-joins into a representable relative path (see the
    // unix counterpart of the configured-root pin). The fork's PR CI does not
    // run this crate on Windows and its Windows leg only exercises
    // `codewhale-config`, so this pin currently executes only where a broader
    // Windows test job runs; the portable arms live in
    // `unparseable_rule_fails_closed_with_unverifiable` and
    // `invalid_containment_fails_closed_without_applying_an_exemption`.
    #[cfg(windows)]
    #[test]
    fn unrepresentable_requested_path_is_denied_without_blaming_a_rule() {
        let list = ReadDenylist::build(true, &[], &[]);
        let denial = list
            .check(Path::new(r"\\.\PhysicalDrive0"))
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
    // matching denial. The hazard is Windows-native: the
    // spelling stays verbatim only where the platform sees it as absolute.
    #[cfg(windows)]
    #[test]
    fn unrepresentable_configured_deny_roots_are_rejected_with_the_value_named() {
        for unsupported in [
            r"\\.\PhysicalDrive0",
            r"\\?\GLOBALROOT\Device\HarddiskVolume1\secret",
        ] {
            let error = validate_configured_deny_roots(&[PathBuf::from(unsupported)])
                .expect_err("an unrepresentable deny root must be rejected");
            assert!(
                error.contains("deny root"),
                "the error must name the field: {error}"
            );
            assert!(
                error.contains("PhysicalDrive0") || error.contains("GLOBALROOT"),
                "the error must name the offending value: {error}"
            );
        }
        // A mixed list fails as a whole, naming the bad entry rather than a
        // sibling.
        let error = validate_configured_deny_roots(&[
            PathBuf::from("/etc/ssh"),
            PathBuf::from(r"\\.\PhysicalDrive0"),
        ])
        .expect_err("the bad entry must reject the list");
        assert!(
            error.contains("PhysicalDrive0"),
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
        validate_configured_deny_roots(&[PathBuf::from(r"\\.\PhysicalDrive0")])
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
            // Empty entries are skipped by both loops.
            PathBuf::from(""),
        ];
        validate_configured_denylist_exempt(&exempt)
            .expect("every representable exempt entry must pass");
    }

    #[cfg(windows)]
    #[test]
    fn unrepresentable_configured_exempt_entries_are_rejected_with_the_value_named() {
        let error = validate_configured_denylist_exempt(&[PathBuf::from(r"\\.\PhysicalDrive0")])
            .expect_err("an unrepresentable exempt entry must be rejected");
        assert!(
            error.contains("exempt entry"),
            "the error must name the kind: {error}"
        );
        assert!(
            error.contains("PhysicalDrive0"),
            "the error must name the offending value: {error}"
        );
    }

    #[test]
    fn empty_configured_entries_are_skipped() {
        assert!(configured_root(Path::new("")).is_none());
        assert!(resolved_spelling(Path::new(r"\\.\PhysicalDrive0")).is_none());
        validate_configured_deny_roots(&[PathBuf::from("")]).expect("empty deny entry is skipped");
        validate_configured_denylist_exempt(&[PathBuf::from("")])
            .expect("empty exempt entry is skipped");

        let tmp = tempfile::tempdir().expect("tempdir");
        let ordinary = tmp.path().join("notes.txt");
        std::fs::write(&ordinary, "ok").expect("write");
        let list = ReadDenylist::build(false, &[PathBuf::from("")], &[]);
        assert!(
            list.is_empty(),
            "empty deny entry must not install a cwd rule"
        );
        assert!(list.check(&ordinary).is_ok());

        // An empty exempt entry must not disarm the `.env` filename rule.
        let defaults = ReadDenylist::build(true, &[], &[PathBuf::from("")]);
        assert!(
            defaults.check(&tmp.path().join(".env")).is_err(),
            "empty exempt entry must not disarm defaults"
        );
    }

    #[test]
    fn require_representable_rejects_unsupported_spelling_portably() {
        assert!(require_representable(Path::new(r"\\.\PhysicalDrive0"), "deny root").is_err());
        assert!(require_representable(Path::new("C:/etc/ssh"), "deny root").is_ok());
        #[cfg(not(windows))]
        assert!(require_representable(Path::new("/etc/ssh"), "deny root").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn install_spellings_include_the_resolved_symlink_target() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real = tmp.path().join("real-store");
        std::fs::create_dir_all(&real).expect("mkdir");
        let link = tmp.path().join("alias-store");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        let spellings = install_spellings(&link);
        assert_eq!(
            spellings.len(),
            2,
            "literal and resolved spellings installed"
        );
        assert_eq!(spellings[0], normalize_lexically(&link));
        assert_eq!(
            spellings[1],
            std::fs::canonicalize(&real).expect("canonical real store")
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

    /// A `..` spelling whose popped ancestor is missing survives best-effort
    /// canonicalization verbatim — the raw-ancestor walk re-appends the `..`
    /// component — so the containment parser refuses it and the read is
    /// denied as `Unverifiable` instead of comparing a fabricated sibling of
    /// the resolved ancestor (the walk must collect the
    /// suffix via `components()`, not `file_name()`, which returns `None`
    /// for a `..`-terminated path and would have allowed exactly this
    /// spelling as the fabricated `…/missing1/x`).
    #[test]
    fn dot_dot_surviving_canonicalization_is_refused_as_unverifiable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let list = ReadDenylist::build(true, &[], &[]);
        let unresolvable = tmp.path().join("missing1").join("..").join("x");
        let denial = list
            .check(&unresolvable)
            .expect_err("an unresolvable `..` spelling must be refused, not allowed");
        assert!(
            matches!(denial.rule, DenyRule::Unverifiable),
            "expected an Unverifiable denial, got {:?}",
            denial.rule
        );
        // Ordinary traversal through an existing directory still resolves
        // cleanly (`existing/..` pops to the temp dir), so the refusal is
        // scoped to spellings whose `..` cannot pop.
        let resolvable = tmp.path().join("existing").join("..").join("leaf");
        std::fs::create_dir_all(tmp.path().join("existing")).expect("mkdir");
        assert!(
            list.check(&resolvable).is_ok(),
            "resolvable `..` through an existing directory must stay readable"
        );
    }

    /// The fail-closed `Unverifiable` tracking must live outside the rule loop:
    /// a deny-list with zero subtree rules still refuses an unrepresentable
    /// candidate. Portable twin of the Windows-gated zero-subtree pin.
    #[test]
    fn zero_subtree_list_and_unverifiable_candidate_reports_unverifiable() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let list = ReadDenylist {
            subtrees: Vec::new(),
            deny_env_files: true,
            carved_subtrees: Vec::new(),
        };
        let unresolvable = tmp.path().join("missing1").join("..").join("x");
        let denial = list
            .check(&unresolvable)
            .expect_err("an unrepresentable candidate must fail closed with no subtree rules");
        assert!(
            matches!(denial.rule, DenyRule::Unverifiable),
            "expected an Unverifiable denial, got {:?}",
            denial.rule
        );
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

    /// Round-6 regression pin: the raw-ancestor walk visits ancestors
    /// leaf-first, so the re-append must reverse the accumulated remainder
    /// back into original order. A multi-component missing tail resolved to
    /// the scrambled reverse (`…/leaf/ccc/bb`) would mis-install a rule's
    /// `parsed_resolved` spelling and mis-compare every candidate below it.
    #[test]
    fn canonicalize_best_effort_reappends_multi_component_tails_in_order() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().join("a");
        std::fs::create_dir_all(&base).expect("mkdir");
        let expected_base = std::fs::canonicalize(&base).expect("canonicalize base");

        let missing_tail = base.join("bb").join("ccc").join("leaf");
        let resolved = canonicalize_best_effort(&missing_tail);
        assert_eq!(
            resolved,
            expected_base.join("bb").join("ccc").join("leaf"),
            "a multi-component missing tail must be re-appended in original order, got {resolved:?}"
        );
        // The single-component tail is trivially order-stable; pin it too so
        // a future rewrite keeps both shapes correct.
        let single = base.join("only");
        assert_eq!(
            canonicalize_best_effort(&single),
            expected_base.join("only")
        );
    }

    /// End-to-end round-6 pin: a rule configured before its target exists,
    /// spelled through a symlink alias, must still deny a direct read of the
    /// true location once the tree appears. The rule's resolved spelling is
    /// what carries the alias resolution — scrambled, it points somewhere
    /// else and the read slips through (the literal spellings differ, so
    /// nothing else catches it).
    #[test]
    #[cfg(unix)]
    fn symlink_aliased_preconfigured_rule_with_missing_tail_still_denies() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let vault = tmp.path().join("vault");
        std::fs::create_dir_all(&vault).expect("mkdir");
        let link = tmp.path().join("mylink");
        std::os::unix::fs::symlink(&vault, &link).expect("symlink");

        // Pre-configure the rule against the alias while `new/keys` does not
        // exist yet — the deny list snapshots the rule's spellings here.
        let rule = link.join("new").join("keys");
        let list = denylist_for(std::slice::from_ref(&rule));

        // The tree appears under the real location afterwards.
        let seeded = vault.join("new").join("keys");
        std::fs::create_dir_all(&seeded).expect("mkdir");
        std::fs::write(seeded.join("id_ed25519"), "KEY").expect("write");

        list.check(&seeded.join("id_ed25519"))
            .expect_err("the pre-configured aliased rule must deny the true location");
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

    #[cfg(not(windows))]
    #[test]
    fn root_home_is_not_denied_by_machine_wide_defaults() {
        // When the process runs as root (containers/CI), the active home is
        // /root (Linux) or /var/root (macOS); machine-wide rules must not
        // contain it or every workspace read would be refused. This harness
        // mirrors the skip predicate (home-extends-rule containment)
        // instead of calling `machine_rule_contains_home` directly; the
        // production function is exercised end-to-end by
        // `defaults_cover_generic_inventory_entries`, which runs the real
        // derivation under the ambient home.
        for root_home in ["/root", "/var/root"] {
            let home = PathBuf::from(root_home);
            let entries = default_denied_subtrees_for_home(Some(home.clone()));
            assert!(
                entries
                    .iter()
                    .all(|(path, _)| !home.starts_with(normalize_lexically(path))),
                "machine-wide rule must not deny the active root home {root_home}: {entries:?}"
            );
        }
        // A normal home still receives the machine-wide rules.
        let entries = default_denied_subtrees_for_home(Some(PathBuf::from("/home/u")));
        assert!(
            entries
                .iter()
                .any(|(path, _)| normalize_lexically(path) == Path::new("/root"))
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_alias_prefix_exemption_does_not_disarm_defaults() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        // On macOS /System lexically contains the firmlinked data volume; a
        // subtract-only exemption must use strict containment so it does not
        // subtract unrelated defaults such as ~/.ssh or ~/.aws.
        let list = ReadDenylist::build(true, &[], &[PathBuf::from("/System")]);
        assert!(
            list.check(&home.join(".ssh/id_rsa")).is_err(),
            "exempting /System must not reopen ~/.ssh"
        );
        assert!(
            list.check(&home.join(".aws/credentials")).is_err(),
            "exempting /System must not reopen ~/.aws"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_alias_prefix_configured_deny_covers_folded_firmlink_roots() {
        // Configuration-time deny roots compare with the alias-aware
        // containment relation: denying /System also denies the data-volume
        // files it contains (the same files under /System/Volumes/Data).
        let list = ReadDenylist::build(false, &[PathBuf::from("/System")], &[]);
        list.check(Path::new("/Users/alice/project/notes.md"))
            .unwrap_err_or_panic("denying /System also denies folded /Users paths");
        list.check(Path::new("/Library/Keychains/login.keychain-db"))
            .unwrap_err_or_panic("denying /System also denies folded /Library paths");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_alias_prefix_intersects_firmlink_root_denied_subtree() {
        let list = ReadDenylist::build(false, &[PathBuf::from("/Users/alice/.ssh")], &[]);
        assert!(
            list.intersects_subtree(Path::new("/System")),
            "an alias-prefix root must intersect a folded denied subtree"
        );
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn uppercase_env_exemption_disarms_env_rule_on_case_folding_platforms() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let exempt = tmp.path().join(".ENV");
        let list = ReadDenylist::build(true, &[], &[exempt]);
        assert!(
            list.check(&tmp.path().join(".env")).is_ok(),
            "a .ENV exemption must disarm the case-folded .env filename rule"
        );
    }

    #[cfg(windows)]
    #[test]
    fn unparseable_env_exemption_does_not_disarm_env_rule() {
        let list = ReadDenylist::build(true, &[], &[PathBuf::from(r"\\.\PhysicalDrive0\.env")]);
        list.check(Path::new(r"C:\project\.env"))
            .unwrap_err_or_panic("an unrepresentable exemption must not disarm the .env rule");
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
    fn defaults_cover_generic_inventory_entries() {
        let Some(home) = dirs::home_dir() else {
            // Homeless environment: the derivation needs a home to derive
            // the faces against, so this harness reports success without
            // executing — the same disclosed skip philosophy as the
            // macOS-gated firmlink fixtures.
            return;
        };
        let list = ReadDenylist::build(true, &[], &[]);
        for dir in codewhale_execpolicy::sensitive_paths::SENSITIVE_DIRECTORY_NAMES {
            // read_guard deliberately denies only `~/.docker/config.json`,
            // not the whole `~/.docker` tree that docker build reads.
            if *dir == ".docker" {
                continue;
            }
            assert!(
                list.check(&home.join(dir)).is_err(),
                "read_guard defaults must cover generic inventory directory {dir:?}"
            );
        }
        for file in codewhale_execpolicy::sensitive_paths::SENSITIVE_FILE_NAMES {
            assert!(
                list.check(&home.join(file)).is_err(),
                "read_guard defaults must cover generic inventory file {file:?}"
            );
        }
        // POSIX machine-wide prefixes are covered on Unix/macOS; `/proc/` and
        // `/sys/` are deliberately left outside the OS-workspace masks because
        // hiding virtual filesystems would break ordinary shell/tool use.
        // (The shared component/tail faces cover names, not absolute
        // prefixes, and are not installed as read-guard defaults.)
        #[cfg(not(windows))]
        for prefix in codewhale_execpolicy::sensitive_paths::SENSITIVE_ABSOLUTE_PREFIXES {
            if EXCLUDED_MACHINE_PREFIXES.contains(prefix) {
                continue;
            }
            // Production skips a machine-wide rule that would contain the
            // active home (e.g. `/root` when tests run as root); the home
            // entries still cover its credential stores.
            if machine_rule_contains_home(Path::new(prefix), &home) {
                continue;
            }
            assert!(
                list.check(Path::new(prefix)).is_err(),
                "read_guard defaults must cover generic inventory absolute prefix {prefix:?}"
            );
        }
    }

    /// The home-rooted extras that ALSO exist as inventory component faces
    /// (`_netrc`, `.my.cnf`, `.pypirc`) are hand-maintained in both files on
    /// purpose: the guard installs the `~/`-subtree face, the inventory
    /// carries the component-anywhere face for its own callers, and neither
    /// list can derive the other (different match semantics). This pin fails
    /// when either side is renamed or dropped without reconciling the other,
    /// so the live drift this consolidation exists to close cannot silently
    /// reopen between the two files. The tail faces are NOT in this set:
    /// they are derived in `default_denied_subtrees_for_home` and pinned by
    /// [`sensitive_path_tails_install_as_home_defaults`].
    #[test]
    fn home_extras_with_inventory_counterparts_stay_in_sync() {
        let Some(home) = dirs::home_dir() else {
            // Homeless environment: nothing to derive against; disclosed
            // skip like the other home-coverage harnesses.
            return;
        };
        let defaults = default_denied_subtrees_for_home(Some(home));
        for (extra, face) in [
            ("_netrc", "component"),
            (".my.cnf", "component"),
            (".pypirc", "component"),
        ] {
            let rel = Path::new(extra);
            assert!(
                defaults.iter().any(|(path, _)| path.ends_with(rel)),
                "read-guard extra {extra:?} vanished from the defaults; \
                 reconcile the inventory {face} face"
            );
            let components: Vec<&str> = extra.split('/').collect();
            let carried = match face {
                "tail" => codewhale_execpolicy::sensitive_paths::SENSITIVE_PATH_TAILS
                    .contains(&components.as_slice()),
                _ => {
                    components.len() == 1
                        && codewhale_execpolicy::sensitive_paths::SENSITIVE_COMPONENT_NAMES
                            .contains(&components[0])
                }
            };
            assert!(
                carried,
                "inventory {face} face for {extra:?} vanished; reconcile the read-guard extra"
            );
        }
    }

    /// Every shared tail face installs as a home-rooted default (so the
    /// credential files the opt-in exec token channel denies are not
    /// readable in-process), except the tails covered by an installed
    /// directory/file face and the keep-readable `~/.config/git/config`
    /// configuration carve-out. A tail that drifts out of the defaults —
    /// the cross-channel gap the round-9 review flagged — fails here.
    #[test]
    fn sensitive_path_tails_install_as_home_defaults() {
        let Some(home) = dirs::home_dir() else {
            // Homeless environment: disclosed skip like the other
            // home-coverage harnesses.
            return;
        };
        let defaults = default_denied_subtrees_for_home(Some(home.clone()));
        // The carve-out table itself is pinned to its exact documented
        // members: the trichotomy below trusts a carve-out entry blindly
        // (derivation and pin would agree on any wrongful add), so the two
        // keep-readable entries are asserted literally here — the git
        // config tail (carved on both channels) and the repo-local
        // `~/.git/config` path the check loop subtracts from the installed
        // `~/.git` default.
        assert_eq!(
            codewhale_execpolicy::sensitive_paths::RULESET_KEEP_READABLE_TAILS,
            &[&[".config", "git", "config"][..], &[".git", "config"][..]][..]
        );
        for tail in codewhale_execpolicy::sensitive_paths::SENSITIVE_PATH_TAILS {
            let rel = PathBuf::from(tail.join("/"));
            if codewhale_execpolicy::sensitive_paths::RULESET_KEEP_READABLE_TAILS.contains(tail) {
                assert!(
                    !defaults.iter().any(|(path, _)| path.ends_with(&rel)),
                    "the ~/.config/git/config keep-readable carve-out must not install"
                );
                continue;
            }
            // A tail is satisfied when its own rule installs, or when an
            // installed face (a shared-inventory directory/file rule or an
            // extras face) already covers it as a component prefix — the
            // file is denied either way, and the covering face keeps its
            // specific refusal label. `Path::starts_with` is component-wise,
            // so a sibling directory (`~/.config/chromium-extra`) never
            // counts as coverage.
            let absolute = home.join(&rel);
            let installed = defaults.iter().any(|(path, _)| path.ends_with(&rel));
            let covered = defaults
                .iter()
                .any(|(path, _)| absolute != *path && absolute.starts_with(path));
            assert!(
                installed || covered,
                "inventory tail {rel:?} is not denied by the read-guard defaults; \
                 the exec token channel denies what the read guard must too"
            );
        }
        // End-to-end on the files the round-9 review named: the SOPS age
        // key, the Maven settings credentials, and the XDG git credential
        // store are denied; the git *config* twin stays readable.
        let list = ReadDenylist::build(true, &[], &[]);
        for rel in [
            ".config/sops/age/keys.txt",
            ".m2/settings.xml",
            ".config/git/credentials",
            ".config/containers/auth.json",
            ".android/debug.keystore",
        ] {
            list.check(&home.join(rel))
                .unwrap_err_or_panic(&format!("~/{rel} should be denied by default"));
        }
        list.check(&home.join(".config/git/config"))
            .expect("~/.config/git/config must stay readable (configuration carve-out)");
    }

    /// The extras-covered tail (`.config/chromium/Local State`) must keep the
    /// covering face's specific refusal label: removing the `covered_by_face`
    /// skip would re-install the tail with the generic label while the
    /// trichotomy pin still passes (installed counts either way) — only the
    /// label distinguishes the regression.
    #[test]
    fn extras_covered_tail_keeps_the_specific_face_label() {
        let Some(home) = dirs::home_dir() else {
            // Homeless environment: disclosed skip like the other
            // home-coverage harnesses.
            return;
        };
        let list = ReadDenylist::build(true, &[], &[]);
        let denial = list
            .check(&home.join(".config/chromium/Local State"))
            .expect_err("chromium Local State must be denied by the defaults");
        let DenyRule::Subtree { label, .. } = &denial.rule else {
            panic!("expected a subtree rule, got {:?}", denial.rule);
        };
        assert!(
            label.contains("Chromium"),
            "extras-covered tail must keep the specific face label, got {label:?}"
        );
    }

    /// The `.env` filename rule must see non-UTF-8 filenames through their
    /// raw bytes: on a case-folding platform a crafted `.ENV.` + invalid
    /// UTF-8 name is the same file as its `.env.` twin (NTFS folds the case),
    /// and a plain non-Unicode `.env.` + junk suffix is the `.env.*` face
    /// everywhere — a `to_str()`-gated check lets both escape.
    #[cfg(unix)]
    #[test]
    fn env_filename_rule_sees_non_utf8_names() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        // The crafted-case face follows the platform predicate: it denies on
        // a folding filesystem, stays a genuinely different file where the
        // filesystem is case-sensitive.
        let crafted = OsStr::from_bytes(b".ENV.\xff");
        assert_eq!(
            is_env_file(Path::new(crafted)),
            codewhale_execpolicy::platform_paths_are_case_insensitive(),
            "the non-Unicode .ENV. spelling must follow the platform fold"
        );
        let junk = OsStr::from_bytes(b".env.\xff");
        assert!(
            is_env_file(Path::new(junk)),
            "non-Unicode .env.<junk> suffix must deny on every platform"
        );
        let placeholder_twin = OsStr::from_bytes(b".env.example");
        assert!(
            !is_env_file(Path::new(placeholder_twin)),
            "valid UTF-8 placeholder spellings stay readable"
        );
    }

    /// Negative pin for the exact-case arm of the fold predicate: where the
    /// filesystem is case-sensitive, `.SSH` is a genuinely different
    /// directory and must not fold into the `.ssh` default.
    #[cfg(all(not(target_os = "macos"), not(target_os = "windows")))]
    #[test]
    fn case_comparison_is_exact_where_the_filesystem_is() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let list = ReadDenylist::build(true, &[], &[]);
        list.check(&home.join(".SSH/id_rsa"))
            .expect("exact-case platforms must not fold .SSH into .ssh");
    }

    /// Composition pin for the build()-doc claim that a firmlink-spelled
    /// exemption subtracts the matching plain default: on macOS the
    /// data-volume alias spelling of the home parses folded to the plain
    /// spelling, so strict (equality-inclusive) containment subtracts the
    /// `~/.ssh` default — and nothing else. The two halves (fold equality,
    /// equal-spelling subtraction) are pinned separately in execpolicy and
    /// above; this pins the composition.
    ///
    /// The alias must be built from RELATIVE components joined onto the
    /// alias prefix: `PathBuf::join` with an absolute argument REPLACES the
    /// receiver, so joining the absolute `home` directly would silently
    /// build the plain `/Users/<u>/.ssh` spelling and the test would pass
    /// vacuously (round-10 fixture fix; the precondition assert below makes
    /// any such drift fail loudly instead).
    #[cfg(target_os = "macos")]
    #[test]
    fn firmlink_spelled_exemption_subtracts_the_matching_plain_default() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let alias = PathBuf::from("/System/Volumes/Data")
            .join(home.strip_prefix("/").expect("home is absolute"))
            .join(".ssh");
        assert!(
            alias.starts_with("/System/Volumes/Data"),
            "fixture drift: the exemption must keep the firmlink alias prefix, got {alias:?}"
        );
        let list = ReadDenylist::build(true, &[], &[alias]);
        list.check(&home.join(".ssh/id_rsa"))
            .expect("a firmlink-spelled exemption of ~/.ssh must subtract the plain default");
        list.check(&home.join(".aws/credentials"))
            .unwrap_err_or_panic("the firmlink-spelled exemption must not reach ~/.aws");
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
            "gcloud/credentials.db",
            ".oci/config",
            ".password-store/example.gpg",
            ".pgp/pubring.gpg",
            ".gpg/secring.gpg",
            "credentials",
            "secrets",
            "credentials.json",
            ".envrc",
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
    fn default_subtree_paths_include_git_and_omit_env_filename_rule() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let list = ReadDenylist::build(true, &[], &[]);
        let paths = list.subtree_paths();
        assert!(
            paths
                .iter()
                .any(|path| path == &normalize_lexically(&home.join(".git"))),
            "~/.git must reach the OS wrappers through subtree_paths()"
        );
        assert!(
            !paths
                .iter()
                .any(|path| path.file_name().is_some_and(|name| name == ".env")),
            "the .env filename rule has no subtree path"
        );
    }

    /// Round-12 P2 posture fix: `~/.git/config` is carved back open inside
    /// the installed `~/.git` default (repository configuration, not
    /// credentials — the same posture that keeps `~/.gitconfig` readable),
    /// while the rest of `~/.git` stays denied: committed history, objects,
    /// refs, and hooks can retain secrets that were added and later
    /// removed. A user-configured deny is never carved.
    #[test]
    fn git_config_carve_reopens_config_only_inside_the_git_default() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let list = ReadDenylist::build(true, &[], &[]);
        assert!(
            list.check(&home.join(".git").join("config")).is_ok(),
            "~/.git/config must be carved back open: repository configuration, not credentials"
        );
        for denied in [
            home.join(".git").join("HEAD"),
            home.join(".git").join("objects").join("ab").join("cdef"),
            home.join(".git").join("refs").join("heads").join("main"),
            home.join(".git").join("hooks").join("pre-commit"),
            // The carve is the exact `~/.git/config` subtree; a sibling
            // file that shares the prefix stays denied.
            home.join(".git").join("config.worktree"),
        ] {
            assert!(
                list.check(&denied).is_err(),
                "{:?} must stay denied inside the ~/.git default",
                denied.display()
            );
        }
    }

    /// A user-configured deny wins over the built-in carve: deny wins over
    /// allow, without exception, for paths the user listed themselves.
    #[test]
    fn user_deny_rule_overrides_the_git_config_carve() {
        let Some(home) = dirs::home_dir() else {
            return;
        };
        let list = ReadDenylist::build(true, &[home.join(".git")], &[]);
        let denial = list
            .check(&home.join(".git").join("config"))
            .expect_err("a user-configured ~/.git deny must override the carve");
        assert!(
            !denial.rule.can_exempt(),
            "the winning rule must be the user-configured one: {:?}",
            denial.rule
        );
    }

    #[test]
    fn forkguard_read_denial_guidance_prefers_configured_rules() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let requested = tmp.path().join(".env");
        let defaults = ReadDenylist::build(true, &[], &[]);
        let default_message = defaults
            .check(&requested)
            .expect_err("deny")
            .message("read");
        assert!(default_message.contains("sandbox_read_denylist_exempt"));

        let configured = ReadDenylist::build(true, &[tmp.path().to_path_buf()], &[]);
        let configured_message = configured
            .check(&requested)
            .expect_err("deny")
            .message("read");
        assert!(configured_message.contains("Use an authorized host tool"));
        assert!(!configured_message.contains("sandbox_read_denylist_exempt"));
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
        assert!(message.contains("Use an authorized host tool"), "{message}");
        assert!(
            !message.contains("sandbox_read_denylist_exempt"),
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
    #[cfg(unix)]
    #[test]
    fn machine_rule_skip_matches_symlinked_home() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let real_root = tmp.path().join("root");
        let work = real_root.join("work");
        std::fs::create_dir_all(&work).expect("create root/work");
        let alias = tmp.path().join("alias");
        std::os::unix::fs::symlink(&real_root, &alias).expect("symlink");
        assert!(machine_rule_contains_home(&real_root, &work));
        assert!(machine_rule_contains_home(&real_root, &real_root));
        assert!(machine_rule_contains_home(&real_root, &alias.join("work")));
        let other = tmp.path().join("other");
        std::fs::create_dir_all(&other).expect("create other");
        assert!(!machine_rule_contains_home(&other, &work));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn machine_rule_skip_matches_canonical_var_root_home() {
        assert!(machine_rule_contains_home(
            Path::new("/var/root/"),
            Path::new("/private/var/root")
        ));
        assert!(machine_rule_contains_home(
            Path::new("/var/root/"),
            Path::new("/var/root")
        ));
    }
}
