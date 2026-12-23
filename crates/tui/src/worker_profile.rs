//! Worker runtime profile — the per-role capability contract for a CodeWhale
//! worker (#3217, #3211, #3213, and the child-permission-intersection issues
//! #414 / #426 / #1186).
//!
//! This is the **Workflow substrate**: every detached worker — whether launched
//! as an `agent` sub-agent or a Fleet worker — should run under a profile
//! that bounds what it may do (permissions, shell access, tool scope, model
//! route, recursion budget, foreground/background). A child profile is always
//! **derived** from its parent and can never escalate beyond it.
//!
//! Scope: this module defines the contract and the parent→child derivation with
//! tests. `agent` and Fleet worker records now build and persist these
//! profiles so parent-visible worker projections have a single capability
//! contract. Runtime enforcement of every declared field remains incremental
//! follow-up work (#3217).

#![allow(dead_code)] // foundation: consumers are wired in a follow-up (#3217).

use crate::fleet::role::FleetRole;
use serde::{Deserialize, Serialize};

/// Coarse capability classes a worker may exercise, beyond read access (reads
/// are always permitted). A child may only ever hold a *subset* of its parent's
/// capabilities.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct PermissionSet {
    /// May modify the workspace (`write_file` / `edit_file` / `apply_patch`).
    pub write: bool,
    /// May use network-capable tools (web search/fetch, networked MCP servers).
    pub network: bool,
}

impl PermissionSet {
    /// Full capabilities (write + network).
    pub const fn full() -> Self {
        Self {
            write: true,
            network: true,
        }
    }

    /// Read-only: no write, no network.
    pub const fn read_only() -> Self {
        Self {
            write: false,
            network: false,
        }
    }

    /// Read-only inspection: read-only on the workspace, but network-capable.
    ///
    /// The read-only investigator posture (scout/reviewer): it must not
    /// mutate the workspace, but real read-only inspection needs
    /// `git`/`gh`/web reach — the old `read_only()` default left such lanes
    /// with no way to run any command or reach any remote, which made default
    /// scout lanes useless for the inspection they exist for.
    pub const fn read_only_with_network() -> Self {
        Self {
            write: false,
            network: true,
        }
    }

    /// Intersection: a capability is granted only if **both** sets grant it.
    /// This is the core non-escalation primitive — `parent.intersect(child)`
    /// can never produce a capability the parent lacks.
    #[must_use]
    pub fn intersect(self, other: Self) -> Self {
        Self {
            write: self.write && other.write,
            network: self.network && other.network,
        }
    }
}

/// Shell access policy — the replacement for the legacy per-worker shell boolean
/// (#3217). Ordered from most to least restrictive so `min` yields the safer of
/// two policies.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum ShellPolicy {
    /// No shell access.
    None,
    /// Read-only / non-mutating commands only (the policy enforcement lives in
    /// the exec/sandbox layer; this is the declared intent).
    ReadOnly,
    /// Full shell access.
    Full,
}

impl ShellPolicy {
    /// Convert the legacy top-level shell opt-in into the typed shell policy.
    #[must_use]
    pub const fn from_legacy_allow_shell(allow_shell: bool) -> Self {
        if allow_shell { Self::Full } else { Self::None }
    }

    /// Whether any shell tools should be exposed under this policy.
    #[must_use]
    pub const fn allows_shell(self) -> bool {
        !matches!(self, Self::None)
    }

    /// The more restrictive (safer) of two policies. A child can never exceed
    /// its parent's shell policy.
    #[must_use]
    pub fn min_with(self, other: Self) -> Self {
        if self <= other { self } else { other }
    }
}

/// Which tools a worker may call. Mirrors the existing `AgentWorkerToolProfile`
/// (`Inherited` / `Explicit`) so the two can be reconciled when this is wired in.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolScope {
    /// Inherit the parent's tool surface.
    Inherit,
    /// Only the explicitly listed tool names.
    Explicit(Vec<String>),
}

/// How a worker's model is selected. New model-facing spawns default to the
/// parent/session model; a child only takes a smaller/faster family sibling when
/// the parent explicitly asks for that route.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelRoute {
    /// Same model as the parent / session.
    Inherit,
    /// Explicitly request a smaller/faster same-family sibling when known.
    Faster,
    /// Legacy persisted route from the old hidden auto-router. New spawns do
    /// not emit this; runtime treats it like `Faster` for compatibility.
    Auto,
    /// An explicit model id, validated against the active provider at spawn time.
    Fixed(String),
}

/// The capability contract a single worker runs under.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkerRuntimeProfile {
    pub role: FleetRole,
    pub permissions: PermissionSet,
    pub shell: ShellPolicy,
    pub tools: ToolScope,
    pub model: ModelRoute,
    /// Explicit provider override; `None` inherits the parent/session provider.
    pub provider: Option<String>,
    /// Explicit reasoning/thinking tier; `None` inherits the parent/session tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    /// Tool deny-list inherited from the parent session's `--disallowed-tools`
    /// (#4042). Deny always wins over allow, even over the explicit allowlist
    /// and the role posture. Entries support wildcard matching: an exact name
    /// (`exec_shell`) or a `prefix*` glob (`mcp_*`), compared case-insensitively.
    ///
    /// A child can only ever *add* entries — `derive_child()` takes the union of
    /// the parent's and the child's deny lists, so a descendant can never drop a
    /// restriction an ancestor imposed. The only way to start without the
    /// parent's list is an explicit `inherit_disallowed_tools: false` at spawn,
    /// which clears the cloned runtime's list before the registry reads it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denied_tools: Vec<String>,
    /// The subset of `denied_tools` that an **operator or spawn caller asked
    /// for by name** (the session's `--disallowed-tools` preferences and the
    /// spawn request's explicit `disallowed_tools`), as opposed to the rules a
    /// role clamp installs automatically (the raw-shell, network, and
    /// verification-surface lists). The strings of the two sources overlap, so
    /// the distinction must be carried, not re-derived: the bounded read-only
    /// bash lane exists to override the clamp's automatic denial, and must
    /// never override one of these.
    ///
    /// A child can only ever *add* entries — `derive_child()` unions this list
    /// the same way it unions `denied_tools`. The two deliberate resets are the
    /// ones `denied_tools` has: `inherit_disallowed_tools: false` at spawn
    /// drops the inherited preference entries (posture-shaped rules stay, in
    /// both ledgers, so their provenance stays with them), and
    /// `seed_operator_denies` replaces both ledgers when a parent runtime is
    /// constructed from the session's deny list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explicit_denied_tools: Vec<String>,
    /// Whether `explicit_denied_tools` was persisted together with this
    /// record by the dual-ledger save. Schema-1 records never serialized the
    /// explicit ledger, so a deserialized empty set proves nothing about
    /// provenance and a resume must treat every deny as potentially
    /// operator-asked (the conservative migration). Records stamped by the
    /// current save carry `true`: their empty explicit set is **meaningful
    /// provenance** — every `denied_tools` entry is a clamp or
    /// authority-derived rule the bounded carve-outs may lift (review
    /// 6033553944: promoting it on resume removed a bash surface the child
    /// had before the save). Old payloads deserialize `false`, so the
    /// legacy migration keeps its conservative behavior.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub explicit_denies_persisted: bool,
    /// Remaining nested-delegation budget. A worker may spawn children while
    /// `max_spawn_depth > 0`; each level decrements it. Clamped to the workspace
    /// ceiling.
    pub max_spawn_depth: u32,
    /// Optional model-turn cap. Zero means unbounded, matching the normal
    /// Codex and GrokBuild agent loop; an operator may still set a cap.
    #[serde(default = "default_general_max_steps")]
    pub max_steps: u32,
    /// Whether the worker runs detached (background) or inline (foreground).
    pub background: bool,
}

impl WorkerRuntimeProfile {
    /// Default model turns for every role: unbounded unless explicitly capped.
    pub const READ_ONLY_MAX_STEPS: u32 = 0;
    pub const GENERAL_MAX_STEPS: u32 = 0;

    /// Return the default model-turn cap for this role (zero = unbounded).
    #[must_use]
    pub const fn default_max_steps(role: FleetRole) -> u32 {
        match role {
            FleetRole::Scout
            | FleetRole::Reviewer
            | FleetRole::Planner
            | FleetRole::Verifier
            | FleetRole::Consultant => Self::READ_ONLY_MAX_STEPS,
            FleetRole::Builder | FleetRole::Worker | FleetRole::Custom => Self::GENERAL_MAX_STEPS,
        }
    }

    /// The default profile for a role — the per-role posture. Mirrors the role
    /// stances documented in `docs/SUBAGENTS.md` (explore/plan/review are
    /// read-only; verifier runs tests; implementer/general write).
    #[must_use]
    pub fn for_role(role: FleetRole) -> Self {
        // A role's default is what the role *intends*, expressed as the widest
        // posture the role can be given; the parent's effective posture is the
        // ceiling (`derive_child` intersects, never widens). Read-only roles
        // stay read-only on the workspace by intent. Nothing else is taken
        // away by default: network reach is a read, and a worker cut off from
        // the network or from shell for no role reason cannot do its job.
        let (permissions, shell) = match role {
            // Read-only investigators: no workspace writes, but network reach
            // so a scout/reviewer lane can run git/gh/web inspection. Raw
            // shell stays denied by the registry clamp (read-only
            // classifier), so this widens capability without widening
            // mutation authority; the bounded verification surface is the
            // Verifier's own arm below, not a scout/reviewer tool.
            FleetRole::Scout | FleetRole::Reviewer => {
                (PermissionSet::read_only_with_network(), ShellPolicy::Full)
            }
            // Planner: analysis only. Reads the workspace and the web and may
            // run read-only shell probes (`git log`, `rg`) under the read-only
            // classifier; never mutates.
            FleetRole::Planner => (
                PermissionSet::read_only_with_network(),
                ShellPolicy::ReadOnly,
            ),
            // Consultant: counsel only. Reads (workspace and web) to ground
            // its advice; never acts on the workspace, so no shell (#4752).
            FleetRole::Consultant => (PermissionSet::read_only_with_network(), ShellPolicy::None),
            // Verifier: doesn't modify code, but runs the bounded built-in
            // verification surface (test/check selections) under a full shell
            // ceiling clamped by ChildAuthority: writes are denied and
            // unbounded shell forms are refused (#5186). The old wording
            // promised "runs the test suite" without saying the surface is
            // bounded. See the roster description and VERIFIER_AGENT_INTRO.
            FleetRole::Verifier => (PermissionSet::read_only_with_network(), ShellPolicy::Full),
            // Doers, and Custom: inherit the parent's effective posture. A
            // custom worker is narrowed by its explicit tool list and by the
            // spawning call, not by a silent locked-down default.
            FleetRole::Builder | FleetRole::Worker | FleetRole::Custom => {
                (PermissionSet::full(), ShellPolicy::Full)
            }
        };
        Self {
            role: role.clone(),
            permissions,
            shell,
            tools: ToolScope::Inherit,
            model: ModelRoute::Inherit,
            provider: None,
            // A Consultant is asked for judgement, so it defaults to the highest
            // reasoning tier rather than inheriting the session's (#4752).
            // Still only a default: an explicit spawn-time or profile value
            // wins via `derive_child`, same as every other role.
            reasoning_effort: matches!(role, FleetRole::Consultant).then(|| "high".to_string()),
            denied_tools: Vec::new(),
            // A freshly constructed role posture has no persisted-ledger
            // provenance yet; the save site stamps it.
            explicit_denies_persisted: false,
            explicit_denied_tools: Vec::new(),
            max_spawn_depth: codewhale_config::DEFAULT_SPAWN_DEPTH,
            max_steps: Self::default_max_steps(role.clone()),
            background: true,
        }
    }

    /// Conservative migration for a preserved legacy record: schema-1
    /// persistence carried no explicit-origin field, so a saved profile
    /// whose `explicit_denied_tools` deserialized to the default empty set
    /// proves nothing about where its `denied_tools` entries came from.
    /// When such a profile replaces a freshly stamped runtime on resume,
    /// every ambiguous entry is treated as operator-explicit — the bounded
    /// read-only bash carve-out may override the automatic role clamps,
    /// never an untraceable restriction.
    ///
    /// A record written by the intermediate base (`a4ece58d9e`) already
    /// booked operator denies into `explicit_denied_tools` but never stamped
    /// the ledger, so an unstamped non-empty explicit set is treated as
    /// recorded provenance: it is preserved verbatim (never widened with
    /// clamp-owned `denied_tools`) and stamped so later resumes trust it.
    /// A record without the stamp and with both ledgers empty stays
    /// unstamped.
    ///
    /// A record stamped `explicit_denies_persisted` (saved by the dual-ledger
    /// code) skips the migration entirely: its empty explicit set is
    /// meaningful provenance — clamp/authority rules stay liftable by the
    /// carve-outs exactly as they were before the save (review 6033553944).
    #[must_use]
    pub fn with_ambiguous_denies_treated_explicit(mut self) -> Self {
        self.treat_ambiguous_denies_as_explicit();
        self
    }

    /// In-place form of [`Self::with_ambiguous_denies_treated_explicit`] for
    /// callers that already own a mutable profile.
    pub fn treat_ambiguous_denies_as_explicit(&mut self) {
        if self.explicit_denies_persisted {
            return;
        }
        if self.explicit_denied_tools.is_empty() && !self.denied_tools.is_empty() {
            self.explicit_denied_tools = self.denied_tools.clone();
        }
        if !self.explicit_denied_tools.is_empty() {
            // The ledger (promoted, or already recorded by the base format)
            // is now known provenance; stamp it so later resumes do not treat
            // it as ambiguous.
            self.explicit_denies_persisted = true;
        }
    }

    /// Stamp this profile as carrying a persisted explicit ledger. Applied
    /// at the save site for every profile the dual-ledger code constructed.
    #[must_use]
    pub fn with_persisted_explicit_denies(mut self) -> Self {
        self.explicit_denies_persisted = true;
        self
    }

    /// Seed both deny ledgers from the operator's session deny list
    /// (#4042). The twin must land in BOTH books: `denied_tools` enforces,
    /// and `explicit_denied_tools` carries the operator provenance the
    /// bounded read-only lane consults — dropping the explicit half reopens
    /// the lane over a deny the operator is still enforcing.
    pub fn seed_operator_denies(&mut self, operator_denies: Option<&[String]>) {
        let denies = operator_denies.unwrap_or(&[]).to_vec();
        self.denied_tools = denies.clone();
        self.explicit_denied_tools = denies;
    }

    /// Derive a child profile from this (parent) profile and a `requested` child
    /// profile. The result is the **intersection** of the two — it can never
    /// grant the child something the parent lacks (#414 / #426 / #1186):
    ///
    /// - permissions are AND-ed,
    /// - shell takes the more restrictive policy,
    /// - an explicit parent tool set bounds the child's tool set,
    /// - the spawn-depth budget decrements by one level and clamps to the ceiling,
    /// - the tool deny-list is the **union** of the two — a child may add
    ///   restrictions but never drop one an ancestor imposed (#4042) — and
    ///   the operator/caller subset (`explicit_denied_tools`) unions the
    ///   same way.
    ///
    /// The child keeps its own requested role, model route, and
    /// foreground/background preference (these don't grant capability), but its
    /// provider falls back to the parent's when unset.
    #[must_use]
    pub fn derive_child(&self, requested: &WorkerRuntimeProfile) -> WorkerRuntimeProfile {
        let permissions = self.permissions.intersect(requested.permissions);
        let shell = self.shell.min_with(requested.shell);
        // Deny-lists union: a child can never drop a restriction an ancestor
        // imposed. Wildcard entries are merged verbatim (no expansion).
        let mut denied_tools = self.denied_tools.clone();
        for rule in &requested.denied_tools {
            push_if_absent(&mut denied_tools, rule);
        }
        // Same union for the operator/caller subset: a descendant cannot drop
        // an explicit restriction an ancestor carries, and only
        // `inherit_disallowed_tools: false` may clear the inherited half.
        let mut explicit_denied_tools = self.explicit_denied_tools.clone();
        for rule in &requested.explicit_denied_tools {
            push_if_absent(&mut explicit_denied_tools, rule);
        }
        let tools = match (&self.tools, &requested.tools) {
            // Parent restricts to a set → the child can only narrow within it.
            (ToolScope::Explicit(parent), ToolScope::Explicit(child)) => ToolScope::Explicit(
                child
                    .iter()
                    .filter(|name| parent.contains(name))
                    .cloned()
                    .collect(),
            ),
            (ToolScope::Explicit(parent), ToolScope::Inherit) => {
                ToolScope::Explicit(parent.clone())
            }
            // Parent inherits the full surface → the child's request stands.
            (ToolScope::Inherit, child) => child.clone(),
        };
        // The child gets at most one level less budget than the parent, and never
        // more than it requested, clamped to the hard ceiling.
        let max_spawn_depth = requested
            .max_spawn_depth
            .min(self.max_spawn_depth.saturating_sub(1))
            .min(codewhale_config::MAX_SPAWN_DEPTH_CEILING);
        WorkerRuntimeProfile {
            role: requested.role.clone(),
            permissions,
            shell,
            tools,
            model: requested.model.clone(),
            provider: requested.provider.clone().or_else(|| self.provider.clone()),
            reasoning_effort: requested
                .reasoning_effort
                .clone()
                .or_else(|| self.reasoning_effort.clone()),
            denied_tools,
            explicit_denied_tools,
            explicit_denies_persisted: self.explicit_denies_persisted
                || requested.explicit_denies_persisted,
            max_spawn_depth,
            max_steps: requested.max_steps,
            background: requested.background,
        }
    }

    /// Whether this worker may still spawn a child (budget remaining).
    #[must_use]
    pub fn can_spawn_child(&self) -> bool {
        self.max_spawn_depth > 0
    }
}

const fn default_general_max_steps() -> u32 {
    WorkerRuntimeProfile::GENERAL_MAX_STEPS
}

impl Default for WorkerRuntimeProfile {
    fn default() -> Self {
        Self::for_role(FleetRole::Worker)
    }
}

/// Unified pre-launch manifest for a child agent (#414).
///
/// Everything needed to provision, launch, and resume a child — prompt, role,
/// model, tools, permissions, workspace boundary, budget, and identity — comes
/// from this single persisted record. No field is derived ad-hoc at launch time.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChildLaunchManifest {
    pub owner_session: String,
    pub child_id: String,
    pub profile: WorkerRuntimeProfile,
    pub prompt: String,
    pub cwd: Option<String>,
    pub worktree: bool,
    pub writable_roots: Vec<String>,
    #[serde(default)]
    pub writable_files: Vec<String>,
    #[serde(default)]
    pub coordination_contracts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_artifact: Option<String>,
    pub token_budget: Option<u64>,
    pub resume_identity: Option<String>,
    #[serde(default)]
    pub generation: u32,
    /// Agent id this child was resumed from via `resume_from`, if any.
    /// Carries provenance across continuation chains so receipts can trace
    /// the lineage without inspecting the transcript.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_from_agent_id: Option<String>,
    /// Durable serialization key for an isolated worktree child: the
    /// canonical worktree root its write claim registers under. The ledger
    /// row can be swept or evicted while the child is parked (or never
    /// exist for a claim-less worktree child), and a cwd-narrowed child
    /// must not re-key on its own subdirectory when the row is gone —
    /// resume and descendant spawns fall back to this root to stay in the
    /// worktree's serialization domain. `None` predates serialization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_root: Option<String>,
}

/// Append `rule` to a deny ledger unless an identical rule is already
/// present. The deny ledgers are parallel books (enforcement and operator
/// provenance) that several spawn paths maintain by hand; the
/// contains-guard is the drift surface the round-4 opt-out bug lived in,
/// so the guard lives here instead of being re-spelled at each site.
pub(crate) fn push_if_absent(list: &mut Vec<String>, rule: &str) {
    if !list.iter().any(|existing| existing == rule) {
        list.push(rule.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_intersection_never_escalates() {
        let parent = PermissionSet::read_only();
        let greedy_child = PermissionSet::full();
        // Even though the child asks for everything, the read-only parent wins.
        let got = parent.intersect(greedy_child);
        assert_eq!(got, PermissionSet::read_only());
    }

    /// The conservative migration for preserved legacy records: a schema
    /// without the explicit-origin field leaves `explicit_denied_tools`
    /// empty while the operator's rules still sit in the mixed
    /// `denied_tools`, and the bounded read-only bash carve-out consults
    /// exactly that explicit set — so an ambiguous profile migrates every
    /// entry to explicit, and a fresh dual-stamped record passes through
    /// untouched.
    #[test]
    fn ambiguous_legacy_denies_migrate_to_explicit() {
        let mut legacy = WorkerRuntimeProfile::for_role(FleetRole::Verifier);
        legacy.denied_tools = vec!["exec_shell".to_string(), "bash".to_string()];
        legacy.explicit_denied_tools.clear();
        let migrated = legacy.with_ambiguous_denies_treated_explicit();
        assert!(
            migrated
                .explicit_denied_tools
                .contains(&"exec_shell".to_string())
                && migrated.explicit_denied_tools.contains(&"bash".to_string()),
            "every ambiguous entry must land in the explicit set: {:?}",
            migrated.explicit_denied_tools
        );
        assert!(
            migrated.explicit_denies_persisted,
            "the promoted ledger must be stamped as recorded provenance"
        );

        // A profile with no denies and no explicit ledger has nothing to
        // promote and stays unstamped.
        let fresh = WorkerRuntimeProfile::for_role(FleetRole::Verifier);
        let untouched = fresh.clone().with_ambiguous_denies_treated_explicit();
        assert_eq!(untouched, fresh);
    }

    /// Base format (`a4ece58d9e`) persisted non-empty `explicit_denied_tools`
    /// without the ledger stamp: the migration must trust the recorded explicit
    /// ledger, stamp it, and never widen it with clamp-owned `denied_tools`.
    /// A stamped empty ledger is intentional provenance and must stay empty.
    #[test]
    fn base_format_explicit_ledger_restamps_and_stamped_empty_is_preserved() {
        let mut base_format = WorkerRuntimeProfile::for_role(FleetRole::Verifier);
        base_format.denied_tools = vec!["exec_shell".to_string(), "bash".to_string()];
        base_format.explicit_denied_tools = vec!["exec_shell".to_string()];
        base_format.explicit_denies_persisted = false;

        let migrated = base_format.with_ambiguous_denies_treated_explicit();
        assert!(
            migrated.explicit_denies_persisted,
            "an existing explicit ledger must be stamped as recorded provenance"
        );
        assert_eq!(
            migrated.explicit_denied_tools,
            vec!["exec_shell".to_string()],
            "the base-format explicit ledger must not absorb clamp-owned denies"
        );
        assert_eq!(
            migrated.denied_tools,
            vec!["exec_shell".to_string(), "bash".to_string()],
            "migration must never remove an enforced deny"
        );

        // Stamped empty ledger: clamp-owned denies stay liftable and are
        // never re-promoted on resume.
        let mut stamped_empty =
            WorkerRuntimeProfile::for_role(FleetRole::Verifier).with_persisted_explicit_denies();
        stamped_empty.denied_tools = vec!["bash".to_string()];
        stamped_empty.explicit_denied_tools.clear();
        let preserved = stamped_empty
            .clone()
            .with_ambiguous_denies_treated_explicit();
        assert_eq!(preserved, stamped_empty);
        assert!(
            preserved.explicit_denied_tools.is_empty(),
            "a stamped empty explicit ledger must not be re-promoted"
        );
        assert!(preserved.explicit_denies_persisted);
    }

    /// (review 6033553944: resuming an ordinary workflow removed a
    /// capability that was available before the save) The exact-Fleet
    /// workflow path installs its derived authority clamp in `denied_tools`
    /// WITHOUT operator bookkeeping — the bounded surfaces the authority
    /// deliberately kept must stay liftable by the carve-outs. A record
    /// saved by the dual-ledger code carries that provenance in its empty
    /// explicit set; the full save → deserialize → resume lifecycle must
    /// preserve it, while a genuine schema-1 payload (field absent) still
    /// promotes.
    #[test]
    fn stamped_resume_preserves_the_liftable_clamp_across_save_and_reopen() {
        // The exact-Fleet authority clamp shape: `bash` denied as a clamp,
        // explicit ledger empty (the authority bypass is why it is empty).
        let saved =
            WorkerRuntimeProfile::for_role(FleetRole::Verifier).with_persisted_explicit_denies();
        let mut saved = saved;
        saved.denied_tools = vec!["bash".to_string()];
        saved.explicit_denied_tools.clear();

        // Full lifecycle: persist → load (serde round trip is the storage
        // contract) → the resume-side migration sees the stamp and must NOT
        // promote the clamp into the operator ledger.
        let json = serde_json::to_string(&saved).expect("persist the spec profile");
        let reloaded: WorkerRuntimeProfile =
            serde_json::from_str(&json).expect("reload the spec profile");
        assert!(
            reloaded.explicit_denies_persisted,
            "the stamp must survive the storage round trip"
        );
        let resumed = reloaded.with_ambiguous_denies_treated_explicit();
        assert!(
            !resumed.explicit_denied_tools.contains(&"bash".to_string()),
            "a stamped record's clamp stays liftable across save and resume: \
             {:?}",
            resumed.explicit_denied_tools
        );

        // The same shape WITHOUT the stamp — a schema-1 payload (field
        // absent) deserializes unstamped, and its genuinely ambiguous deny
        // must still promote (the conservative migration is unchanged).
        let mut legacy_json = serde_json::to_value(&saved).expect("legacy shape");
        // A schema-1 payload omits the ledger-stamp field entirely (the
        // serde default is what a missing field deserializes to).
        legacy_json
            .as_object_mut()
            .expect("object payload")
            .remove("explicit_denies_persisted");
        let legacy: WorkerRuntimeProfile =
            serde_json::from_value(legacy_json).expect("reload a schema-1 payload");
        assert!(!legacy.explicit_denies_persisted);
        let migrated = legacy.with_ambiguous_denies_treated_explicit();
        assert!(
            migrated.explicit_denied_tools.contains(&"bash".to_string()),
            "a schema-1 payload's ambiguous deny still promotes: {:?}",
            migrated.explicit_denied_tools
        );

        // The promotion itself re-stamps: its ledger is now recorded, so a
        // later resume cycle cannot re-open the ambiguity.
        assert!(
            migrated.explicit_denies_persisted,
            "a promoted ledger is a recorded ledger"
        );
    }

    #[test]
    fn shell_policy_min_takes_the_safer() {
        assert_eq!(
            ShellPolicy::ReadOnly.min_with(ShellPolicy::Full),
            ShellPolicy::ReadOnly
        );
        assert_eq!(
            ShellPolicy::None.min_with(ShellPolicy::ReadOnly),
            ShellPolicy::None
        );
        assert_eq!(
            ShellPolicy::Full.min_with(ShellPolicy::Full),
            ShellPolicy::Full
        );
    }

    #[test]
    fn for_role_postures_match_role_stances() {
        let explore = WorkerRuntimeProfile::for_role(FleetRole::Scout);
        assert!(!explore.permissions.write, "explore must not write");
        assert!(
            explore.permissions.network,
            "explore/read-only inspection lanes keep network reach"
        );
        assert_eq!(
            explore.shell,
            ShellPolicy::Full,
            "explore/read-only inspection lanes hold shell authority so the bounded              verification surface survives the clamp (raw shell still              requires write)"
        );
        assert_eq!(
            explore.model,
            ModelRoute::Inherit,
            "explore should not silently downgrade the child model"
        );

        let implementer = WorkerRuntimeProfile::for_role(FleetRole::Builder);
        assert!(implementer.permissions.write, "implementer writes");
        assert_eq!(implementer.shell, ShellPolicy::Full);

        let verifier = WorkerRuntimeProfile::for_role(FleetRole::Verifier);
        assert!(
            !verifier.permissions.write,
            "verifier reports, does not patch"
        );
        assert_eq!(
            verifier.shell,
            ShellPolicy::Full,
            "verifier holds shell authority for the bounded verification surface (unbounded forms are refused by the policy seam)"
        );
    }

    #[test]
    fn role_step_budgets_are_unbounded_by_default_and_profile_owned() {
        for role in [
            FleetRole::Scout,
            FleetRole::Reviewer,
            FleetRole::Planner,
            FleetRole::Verifier,
            FleetRole::Builder,
            FleetRole::Worker,
            FleetRole::Custom,
        ] {
            assert_eq!(WorkerRuntimeProfile::for_role(role.clone()).max_steps, 0);
            assert_eq!(
                WorkerRuntimeProfile::for_role(role.clone()).max_steps,
                WorkerRuntimeProfile::default_max_steps(role)
            );
        }
    }

    /// #4752: Consultant is counsel, not labour. Its posture has to be read-only
    /// and shell-less by construction, not by the caller remembering to pass
    /// `write_authority: read-only`.
    #[test]
    fn consultant_is_read_only_shell_less_and_high_reasoning_by_default() {
        let consultant = WorkerRuntimeProfile::for_role(FleetRole::Consultant);

        assert!(
            !consultant.permissions.write,
            "a consultant advises, it never writes"
        );
        assert_eq!(
            consultant.shell,
            ShellPolicy::None,
            "a consultant has no reason to run commands"
        );
        assert_eq!(
            consultant.reasoning_effort.as_deref(),
            Some("high"),
            "the point of asking a consultant is the reasoning tier"
        );
        assert_eq!(
            consultant.model,
            ModelRoute::Inherit,
            "tier is a reasoning-effort default, not a hardcoded model"
        );
        assert_eq!(
            consultant.max_steps,
            WorkerRuntimeProfile::READ_ONLY_MAX_STEPS,
            "consultants are unbounded by default like every other role"
        );
    }

    /// The reasoning default must not become a ceiling: an explicit request
    /// still wins, exactly as it does for every other role.
    #[test]
    fn an_explicit_reasoning_tier_overrides_the_consultant_default() {
        let parent = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        let mut requested = WorkerRuntimeProfile::for_role(FleetRole::Consultant);
        requested.reasoning_effort = Some("max".to_string());

        let child = parent.derive_child(&requested);

        assert_eq!(child.reasoning_effort.as_deref(), Some("max"));
        assert!(!child.permissions.write, "still read-only");
    }

    #[test]
    fn child_cannot_escalate_beyond_a_readonly_parent() {
        // Scout now carries the read-only inspection posture: no writes, but network reach
        // and full shell authority (bounded verification surface; raw shell
        // still requires write at the clamp).
        let parent = WorkerRuntimeProfile::for_role(FleetRole::Scout); // read-only inspection
        let greedy = WorkerRuntimeProfile::for_role(FleetRole::Builder); // wants write + full shell
        let child = parent.derive_child(&greedy);
        assert!(
            !child.permissions.write,
            "a read-only parent cannot bear a writing child"
        );
        assert!(
            child.permissions.network,
            "child inherits the read-only inspection parent's network reach"
        );
        assert_eq!(
            child.shell,
            ShellPolicy::Full,
            "child shell clamped to parent's read-only inspection posture"
        );
    }

    #[test]
    fn child_explicit_tools_are_bounded_by_parent() {
        let mut parent = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        parent.tools = ToolScope::Explicit(vec!["read_file".into(), "grep_files".into()]);
        let mut requested = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        requested.tools = ToolScope::Explicit(vec!["read_file".into(), "write_file".into()]);
        let child = parent.derive_child(&requested);
        match child.tools {
            ToolScope::Explicit(names) => {
                assert_eq!(
                    names,
                    vec!["read_file".to_string()],
                    "write_file not in parent set is dropped"
                );
            }
            ToolScope::Inherit => panic!("expected explicit tool scope"),
        }
    }

    #[test]
    fn spawn_depth_decrements_and_clamps() {
        let mut parent = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        parent.max_spawn_depth = 2;
        let mut requested = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        requested.max_spawn_depth = 99; // tries to grab more than the parent has
        let child = parent.derive_child(&requested);
        assert_eq!(
            child.max_spawn_depth, 1,
            "child budget is at most parent-1, never the requested 99"
        );
        assert!(child.can_spawn_child());

        let mut leaf_parent = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        leaf_parent.max_spawn_depth = 1;
        let grandchild = leaf_parent.derive_child(&requested);
        assert_eq!(grandchild.max_spawn_depth, 0);
        assert!(
            !grandchild.can_spawn_child(),
            "budget exhausted at the leaf"
        );
    }

    #[test]
    fn child_provider_falls_back_to_parent() {
        let mut parent = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        parent.provider = Some("moonshot".to_string());
        let requested = WorkerRuntimeProfile::for_role(FleetRole::Scout); // provider None
        let child = parent.derive_child(&requested);
        assert_eq!(child.provider.as_deref(), Some("moonshot"));
    }

    #[test]
    fn child_reasoning_effort_uses_requested_then_parent() {
        let mut parent = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        parent.reasoning_effort = Some("low".to_string());

        let requested = WorkerRuntimeProfile::for_role(FleetRole::Scout);
        let inherited = parent.derive_child(&requested);
        assert_eq!(inherited.reasoning_effort.as_deref(), Some("low"));

        let mut requested = WorkerRuntimeProfile::for_role(FleetRole::Scout);
        requested.reasoning_effort = Some("max".to_string());
        let overridden = parent.derive_child(&requested);
        assert_eq!(overridden.reasoning_effort.as_deref(), Some("max"));
    }

    #[test]
    fn child_denied_tools_union_never_drops_parent_restriction() {
        // A child may only *add* deny entries; it can never drop a restriction
        // an ancestor imposed (#4042 non-escalation invariant).
        let mut parent = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        parent.denied_tools = vec!["exec_shell".into(), "mcp_*".into()];

        // Child asks for its own deny list and (tryingly) tries to omit the
        // parent's exec_shell — the union keeps both.
        let mut requested = WorkerRuntimeProfile::for_role(FleetRole::Builder);
        requested.denied_tools = vec!["write_file".into()];

        let child = parent.derive_child(&requested);
        assert!(child.denied_tools.contains(&"exec_shell".to_string()));
        assert!(child.denied_tools.contains(&"mcp_*".to_string()));
        assert!(child.denied_tools.contains(&"write_file".to_string()));
    }

    /// The operator/caller subset of the deny list unions the same way: a
    /// descendant cannot drop an explicit restriction an ancestor carries.
    /// The registry reads this list to keep role carve-outs (the bounded
    /// read-only bash lane) from overriding operator rules whose strings are
    /// identical to the clamp's own.
    #[test]
    fn child_explicit_denied_tools_union_never_drops_parent_rule() {
        let mut parent = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        parent.explicit_denied_tools = vec!["bash".into()];
        let requested = WorkerRuntimeProfile::for_role(FleetRole::Builder);

        let child = parent.derive_child(&requested);
        assert_eq!(child.explicit_denied_tools, vec!["bash".to_string()]);

        let mut parent_with_both = parent.clone();
        parent_with_both.explicit_denied_tools = vec!["bash".into(), "mcp_*".into()];
        let mut requesting_child = WorkerRuntimeProfile::for_role(FleetRole::Builder);
        requesting_child.explicit_denied_tools = vec!["write_file".into()];
        let merged = parent_with_both.derive_child(&requesting_child);
        for rule in ["bash", "mcp_*", "write_file"] {
            assert!(
                merged.explicit_denied_tools.contains(&rule.to_string()),
                "explicit operator rule `{rule}` must survive derive_child: {:?}",
                merged.explicit_denied_tools
            );
        }
    }

    /// Every built-in role keeps network reads by default: a worker cut off
    /// from the network for no role reason cannot do its job. Only workspace
    /// mutation is a role intent.
    #[test]
    fn every_role_default_keeps_network_reads_and_only_read_only_roles_withhold_writes() {
        for role in [
            FleetRole::Scout,
            FleetRole::Reviewer,
            FleetRole::Planner,
            FleetRole::Verifier,
            FleetRole::Consultant,
            FleetRole::Builder,
            FleetRole::Worker,
            FleetRole::Custom,
        ] {
            let profile = WorkerRuntimeProfile::for_role(role.clone());
            assert!(
                profile.permissions.network,
                "{role:?} must keep network reads"
            );
            let read_only_by_intent = matches!(
                role,
                FleetRole::Scout
                    | FleetRole::Reviewer
                    | FleetRole::Planner
                    | FleetRole::Verifier
                    | FleetRole::Consultant
            );
            assert_eq!(
                profile.permissions.write, !read_only_by_intent,
                "{role:?} write default"
            );
        }
        // Custom inherits (full ceiling); Planner probes read-only shell;
        // Consultant never acts on the workspace.
        assert_eq!(
            WorkerRuntimeProfile::for_role(FleetRole::Custom).shell,
            ShellPolicy::Full
        );
        assert_eq!(
            WorkerRuntimeProfile::for_role(FleetRole::Planner).shell,
            ShellPolicy::ReadOnly
        );
        assert_eq!(
            WorkerRuntimeProfile::for_role(FleetRole::Consultant).shell,
            ShellPolicy::None
        );
    }

    /// The parent's effective posture is the ceiling: a full-default child role
    /// under a read-only, no-network, read-only-shell parent inherits exactly
    /// that, never more.
    #[test]
    fn derive_child_inherits_the_parent_ceiling_and_never_widens() {
        let mut parent = WorkerRuntimeProfile::for_role(FleetRole::Worker);
        parent.permissions = PermissionSet::read_only();
        parent.shell = ShellPolicy::ReadOnly;
        for role in [FleetRole::Custom, FleetRole::Builder, FleetRole::Worker] {
            let child = parent.derive_child(&WorkerRuntimeProfile::for_role(role.clone()));
            assert!(!child.permissions.write, "{role:?} widened write");
            assert!(!child.permissions.network, "{role:?} widened network");
            assert_eq!(child.shell, ShellPolicy::ReadOnly, "{role:?} widened shell");
        }
        // And a full parent hands a doer its full posture.
        let full = WorkerRuntimeProfile::for_role(FleetRole::Worker)
            .derive_child(&WorkerRuntimeProfile::for_role(FleetRole::Custom));
        assert!(full.permissions.write && full.permissions.network);
        assert_eq!(full.shell, ShellPolicy::Full);
    }
}
