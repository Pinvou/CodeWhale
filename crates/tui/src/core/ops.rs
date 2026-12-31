//! Operations submitted by the UI to the core engine.
//!
//! These operations flow from the TUI to the engine via a channel,
//! allowing the UI to remain responsive while the engine processes requests.

use crate::compaction::CompactionConfig;
use crate::config::ApiProvider;
use crate::models::{Message, SystemPrompt};
use crate::route_runtime::ResolvedRuntimeRoute;
use crate::tools::goal::GoalStatus;
use crate::tui::app::AppMode;
use crate::tui::approval::ApprovalMode;
use codewhale_protocol::runtime::DynamicToolSpec;
use std::path::PathBuf;
use std::sync::Arc;

/// Prefix used for tool-call ids created by local composer shell shortcuts.
pub const USER_SHELL_TOOL_ID_PREFIX: &str = "user_shell_";

/// Process-local exact tool authority for an embedded turn. It is
/// intentionally non-serializable so transcripts and wire clients cannot
/// mint execution authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExactToolDispatchPolicy {
    allowed: Arc<[String]>,
}

impl ExactToolDispatchPolicy {
    pub fn try_new(names: impl IntoIterator<Item = String>) -> Result<Self, String> {
        let mut allowed = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for name in names {
            if name.is_empty() || name.trim() != name || name.contains('*') || name.contains('?') {
                return Err("invalid exact tool name".to_string());
            }
            if name == "agent"
                || name == "start_mcp_server"
                || crate::mcp::McpPool::is_mcp_tool(&name)
            {
                return Err(
                    "control-plane and MCP tools are not valid exact dispatch names".to_string(),
                );
            }
            if !seen.insert(name.clone()) {
                return Err("duplicate exact tool name".to_string());
            }
            allowed.push(name);
        }
        Ok(Self {
            allowed: allowed.into(),
        })
    }

    pub fn allowed_tools(&self) -> &[String] {
        &self.allowed
    }

    pub fn allows(&self, canonical_name: &str) -> bool {
        self.allowed.iter().any(|allowed| allowed == canonical_name)
    }
}

/// Optional process-local hardening supplied by an embedding host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnToolSecurityPolicy {
    trusted_external_paths_override: Option<Arc<[PathBuf]>>,
    exact_dispatch: Option<ExactToolDispatchPolicy>,
    require_read_only_dispatch: bool,
    allow_hooks: bool,
    #[cfg(feature = "benchmark-eval-controls")]
    final_only_after_tool_budget: bool,
    #[cfg(feature = "benchmark-eval-controls")]
    repair_missing_read_actions: bool,
}

impl TurnToolSecurityPolicy {
    pub fn new(
        trusted_external_paths_override: Option<Vec<PathBuf>>,
        exact_dispatch: Option<ExactToolDispatchPolicy>,
    ) -> Self {
        Self {
            trusted_external_paths_override: trusted_external_paths_override.map(Into::into),
            exact_dispatch,
            require_read_only_dispatch: false,
            allow_hooks: false,
            #[cfg(feature = "benchmark-eval-controls")]
            final_only_after_tool_budget: false,
            #[cfg(feature = "benchmark-eval-controls")]
            repair_missing_read_actions: false,
        }
    }

    /// Once the hard tool budget is exhausted, remove tools from subsequent
    /// provider requests and require the model to finish from existing evidence.
    /// This control is compiled only for isolated benchmark hosts.
    #[cfg(feature = "benchmark-eval-controls")]
    pub fn with_final_only_after_tool_budget(mut self) -> Self {
        self.final_only_after_tool_budget = true;
        self
    }

    #[cfg(feature = "benchmark-eval-controls")]
    pub(crate) fn final_only_after_tool_budget(&self) -> bool {
        self.final_only_after_tool_budget
    }

    /// Enable deterministic repair of omitted action discriminators for the
    /// benchmark host's read-only File/Web surface. This remains separate from
    /// the schemas and execution behavior used by Desktop.
    #[cfg(feature = "benchmark-eval-controls")]
    #[must_use]
    pub fn with_missing_read_action_repair(mut self) -> Self {
        self.repair_missing_read_actions = true;
        self
    }

    #[cfg(feature = "benchmark-eval-controls")]
    pub(crate) fn repairs_missing_read_actions(&self) -> bool {
        self.repair_missing_read_actions
    }

    pub fn trusted_external_paths_override(&self) -> Option<&[PathBuf]> {
        self.trusted_external_paths_override.as_deref()
    }

    pub fn exact_dispatch(&self) -> Option<&ExactToolDispatchPolicy> {
        self.exact_dispatch.as_ref()
    }

    pub fn with_read_only_dispatch(mut self) -> Self {
        self.require_read_only_dispatch = true;
        self
    }

    pub fn requires_read_only_dispatch(&self) -> bool {
        self.require_read_only_dispatch
    }

    pub fn with_trusted_hooks(mut self) -> Self {
        self.allow_hooks = true;
        self
    }

    pub fn allows_hooks(&self) -> bool {
        self.allow_hooks
    }
}

#[cfg(all(test, feature = "benchmark-eval-controls"))]
mod turn_security_tests {
    use super::*;

    #[test]
    fn forkguard_benchmark_controls_are_explicit_and_default_off() {
        let default = TurnToolSecurityPolicy::new(Some(Vec::new()), None);
        assert!(!default.final_only_after_tool_budget());
        assert!(!default.repairs_missing_read_actions());
        assert!(
            default
                .clone()
                .with_final_only_after_tool_budget()
                .final_only_after_tool_budget()
        );
        assert!(
            default
                .with_missing_read_action_repair()
                .repairs_missing_read_actions()
        );
    }
}

/// Snapshot of session state for saving to disk.
/// Returned by `Op::GetSessionSnapshot` via a oneshot channel.
#[derive(Debug, Clone)]
pub struct SessionSnapshot {
    pub messages: Vec<Message>,
    pub total_tokens: u64,
    pub model: String,
    /// Generic provider kind retained for serialized compatibility.
    pub model_provider: String,
    /// Exact non-secret configured provider key.
    pub model_provider_id: Option<String>,
    pub workspace: PathBuf,
    /// Workspace roots currently materialized for the session; `workspace`
    /// is the primary root at position 0.
    pub workspace_roots: Vec<PathBuf>,
    pub system_prompt: Option<SystemPrompt>,
    pub mode: String,
}

/// A mid-turn steer message with an engine-assigned correlation id and a
/// destination captured before channel capacity is reserved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerMessage {
    pub id: String,
    pub(crate) target: SteerTarget,
    pub content: String,
}

/// Engine-owned destination for a steer. Embedding hosts only observe the
/// opaque id returned by `EngineHandle::steer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SteerTarget {
    pub(crate) session_epoch: u64,
    pub(crate) turn_generation: u64,
}

/// Provider request runtime state surfaced by `/provider`.
/// Returned by `Op::GetProviderRuntimeStatus` via a oneshot channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderRuntimeStatus {
    pub provider: ApiProvider,
    pub request_concurrency_limit: Option<usize>,
    pub active_provider_requests: usize,
}

/// Engine-owned MCP snapshot plus the exact event generation it supersedes.
/// The TUI uses the receipt to reject already-queued boot events even when it
/// had not rendered that generation before the direct `/mcp` action.
#[derive(Debug, Clone)]
pub struct McpManagerUpdate {
    pub snapshot: crate::mcp::McpManagerSnapshot,
    pub generation: u64,
}

/// Result of rebuilding the engine-owned MCP pool in process.
pub type McpReloadResult = Result<McpManagerUpdate, String>;

/// Result of the one-shot boot connection pass for the engine-owned MCP pool.
///
/// This shares the reload result shape while remaining a separate operation:
/// boot may fill an empty live pool, but it must not force a config reload or
/// invalidate already-ready connections.
pub type McpBootstrapResult = Result<McpManagerUpdate, String>;

/// Origin of text being introduced as a user-role turn.
///
/// Chat providers force several runtime/control-plane signals through
/// `role = "user"` for compatibility, so role alone is not authority.
#[allow(dead_code)] // Some origins are reserved for ingestion sites landing after the first gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserInputProvenance {
    /// Text typed or submitted through the active UI/API input boundary.
    ExternalUser,
    /// Runtime-generated continuation, diagnostic, or tool feedback.
    Runtime,
    /// Completion/event text from a child worker or sub-agent handoff.
    SubAgentHandoff,
    /// A bounded, typed Agent Mail envelope delivered by the durable runtime.
    /// Provider protocols still receive a user-role projection, but this
    /// provenance can never inherit external-user authority.
    AgentMail,
    /// Text restored from a saved/imported transcript.
    ImportedTranscript,
    /// Text recalled from memory or another persisted source.
    MemoryRecall,
    /// Assistant-authored text that is shaped like a user response.
    AssistantGenerated,
}

impl UserInputProvenance {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExternalUser => "external_user",
            Self::Runtime => "runtime",
            Self::SubAgentHandoff => "subagent_handoff",
            Self::AgentMail => "agent_mail",
            Self::ImportedTranscript => "imported_transcript",
            Self::MemoryRecall => "memory_recall",
            Self::AssistantGenerated => "assistant_generated",
        }
    }

    pub fn can_authorize_work(self) -> bool {
        matches!(self, Self::ExternalUser)
    }
}

/// Process-local wrapper for one already admitted external message. The
/// payload can only be a SendMessage and retains its existing wire identity.
#[derive(Debug)]
pub struct ModeBoundMessage(Op, u64);

impl ModeBoundMessage {
    pub(crate) fn new(message: Op, permission_revision: u64) -> Option<Self> {
        matches!(
            message,
            Op::SendMessage {
                provenance: UserInputProvenance::ExternalUser,
                ..
            }
        )
        .then_some(Self(message, permission_revision))
    }

    pub(crate) fn into_parts(self) -> (Op, u64) {
        (self.0, self.1)
    }

    pub(crate) fn as_message(&self) -> &Op {
        &self.0
    }
}

/// Process-local wake for a guardrail-only publication. Retain the existing
/// mode-operation receipt for protocol projection, but never apply it as a
/// full mode change when the publication has already been consumed.
#[derive(Debug)]
pub struct GuardrailArmingWake(Op);

impl GuardrailArmingWake {
    pub(crate) fn new(receipt: Op) -> Self {
        Self(receipt)
    }

    pub(crate) fn as_receipt(&self) -> &Op {
        &self.0
    }
}

/// A session sync carries the explicit mode revision observed at admission,
/// so a later mode publication cannot be lost while restoring session data.
#[derive(Debug)]
pub struct SessionSyncModeObservation {
    operation: Op,
    explicit_mode_revision: u64,
}

impl SessionSyncModeObservation {
    pub(crate) fn new(operation: Op, explicit_mode_revision: u64) -> Self {
        Self {
            operation,
            explicit_mode_revision,
        }
    }

    pub(crate) fn into_parts(self) -> (Op, u64) {
        (self.operation, self.explicit_mode_revision)
    }

    pub(crate) fn as_operation(&self) -> &Op {
        &self.operation
    }
}

/// Operations that can be submitted to the engine.
#[derive(Debug)]
pub enum Op {
    /// Preserve the admitted mode/approval through turn setup. New live
    /// posture changes during the running turn still apply, and the standing
    /// posture is restored before unrelated work.
    ModeBoundSendMessage(Box<ModeBoundMessage>),
    /// Wake the engine after publishing an independent arming update.
    GuardrailArmingWake(Box<GuardrailArmingWake>),
    /// Process-local observation associated with an ordinary session sync.
    SessionSyncModeObservation(Box<SessionSyncModeObservation>),
    /// Send a message to the AI
    SendMessage {
        content: String,
        mode: AppMode,
        /// Exact, structurally resolved route authority for this turn. The
        /// engine activates its client before mutating turn state; injected
        /// engines may use their already-supplied client with the same receipt.
        route: Box<ResolvedRuntimeRoute>,
        /// Compaction policy derived from the same provider route. Carrying it
        /// atomically avoids a model/limit mismatch before `SendMessage`.
        compaction: Box<CompactionConfig>,
        goal_objective: Option<String>,
        goal_token_budget: Option<u32>,
        goal_status: GoalStatus,
        /// Reasoning-effort tier: `"off" | "low" | "medium" | "high" | "max"`.
        /// `None` lets the provider apply its default.
        reasoning_effort: Option<String>,
        /// True when the user selected auto thinking, even though the UI sends
        /// a concrete per-turn value to the model API.
        reasoning_effort_auto: bool,
        /// True when the user selected auto model routing.
        auto_model: bool,
        allow_shell: bool,
        trust_mode: bool,
        auto_approve: bool,
        approval_mode: ApprovalMode,
        translation_enabled: bool,
        /// Tool restriction from custom slash command frontmatter.
        /// `None` means the current turn may use the normal tool set.
        allowed_tools: Option<Vec<String>>,
        /// Runtime-supplied tools available only for this turn.
        dynamic_tools: Vec<DynamicToolSpec>,
        /// Hook executor for control-plane hooks.
        /// `ToolCallBefore` hooks may deny a tool call with exit code 2.
        hook_executor: Option<std::sync::Arc<crate::hooks::HookExecutor>>,
        verbosity: Option<String>,
        /// Structural input origin. This gates whether the turn may inherit
        /// YOLO/auto-approval authority; user-shaped text is not enough.
        provenance: UserInputProvenance,
        /// Optional process-local security authority for this turn.
        turn_tool_security: Option<Arc<TurnToolSecurityPolicy>>,
        /// Host-supplied correlation token for this submission, echoed
        /// verbatim on the turn's `Event::TurnStarted`. Hosts that arm
        /// submit→`TurnStarted` window actions (e.g. a deferred stop replay)
        /// use the echo to bind those actions to the turn that actually
        /// started: a runtime self-started turn (idle sub-agent completion,
        /// background shell wake, goal continuation) and the in-process
        /// composer shell command turn never carry a submission id, so their
        /// `TurnStarted` cannot be mistaken for the host's pending submission
        /// even when it overtakes it in the event stream (Pinvou
        /// pinvou-agent#254). `None` for callers that do not correlate. The
        /// token only survives the in-process `EngineHandle` path: the wire
        /// op projection and the durable-runtime submission path carry none,
        /// so hosts submitting over those channels cannot correlate.
        submission_id: Option<String>,
    },

    /// Re-check and dispatch an interactive goal continuation when this
    /// operation reaches the front of the engine queue. Keeping this distinct
    /// from `SendMessage` prevents a queued `/goal pause` or `/goal clear`
    /// from being overwritten by a stale synthetic Active snapshot.
    ContinueGoal {
        /// Runtime-supplied tools remain available across the synthetic turn
        /// that continues the same logical goal run.
        dynamic_tools: Vec<DynamicToolSpec>,
        /// Opaque identity for an engine-owned synthetic continuation. Direct
        /// callers use `None`; the engine uses `Some` to coalesce one token
        /// across capacity-waiting, enqueued, and running-adjacent states.
        engine_schedule_id: Option<u64>,
    },

    /// Execute a user-submitted composer shell command (`! <command>`) without
    /// sending a model turn. This still routes through `exec_shell`, approval,
    /// sandbox, and command-safety handling.
    RunShellCommand {
        command: String,
        mode: AppMode,
        allow_shell: bool,
        trust_mode: bool,
        auto_approve: bool,
        approval_mode: ApprovalMode,
    },

    /// Set the runtime goal status without dispatching a model turn. Used by
    /// `/goal pause`, `/goal resume`, `/goal clear`, etc. so the engine's
    /// `SharedGoalState` learns the new status immediately and a queued
    /// continuation doesn't overwrite it back to Active.
    SetGoalStatus {
        status: GoalStatus,
        /// When `true`, clear the objective entirely (`/goal clear`).
        clear: bool,
    },

    /// Set (or replace) the active goal objective and immediately start goal
    /// work through the runtime's continuation steering. `/goal <objective>`
    /// is the caller; the objective is never echoed as a raw user message.
    SetGoalObjective {
        objective: String,
        token_budget: Option<u32>,
    },

    /// Describe the exact request the next turn would send, without
    /// sending it (`/preview-request`, #1004).
    ///
    /// Handled by the engine because only the engine can rebuild the current
    /// tool catalog, MCP state, mode, gates, permission posture, and resolved
    /// route. Pure inspection: it adds no message, no turn, and no tool call.
    PreviewOutboundRequest {
        inputs: Box<crate::core::engine::preview::PreviewRequestInputs>,
        /// Render the manifest as JSON instead of the human-readable table.
        json: bool,
        /// Explicit disclosure of the base prompt only; effective system text
        /// remains protected behind hashes.
        base_prompt_only: bool,
    },

    /// List current sub-agents and their status
    ListSubAgents,

    /// Cancel a running sub-agent by id or session name.
    CancelSubAgent { agent_id: String },

    /// Cancel every running background sub-agent owned by this engine.
    CancelSubAgents,

    /// Deliver an operator follow-up to one child on its own fork: live
    /// delivery to a running child, or a checkpoint continuation (new agent
    /// id) for an interrupted or completed child. Terminal failed/cancelled
    /// children answer with a receipt explaining why they cannot continue.
    FollowUpSubAgent { agent_id: String, text: String },

    /// Change the operating mode
    #[allow(dead_code)]
    ChangeMode {
        mode: AppMode,
        allow_shell: bool,
        trust_mode: bool,
        auto_approve: bool,
        approval_mode: ApprovalMode,
        configured_sandbox_mode: Option<String>,
        /// Host-armed interactive guardrail prompts (Pinvou tri-mode safety).
        /// When `Some`, arms or disarms the guardrail sites that otherwise
        /// fail closed under an autonomous posture (non-bypassable holds,
        /// repo-law holds, typed ask rules, the execpolicy deny face,
        /// sandbox escalation): armed, they raise an approval request with a
        /// real person guaranteed on the other end instead of denying.
        /// `None` leaves the session's current arming unchanged. The flag is
        /// session-level state like `auto_approve`; the engine applies the
        /// live published authority snapshot as ops drain (mid-turn drains
        /// included), so it lands before subsequent tool planning either
        /// way, and an arming-free op cannot erase a pending arming.
        ask_on_guardrail: Option<bool>,
    },

    /// Replace the engine-level tool deny-list for subsequent turns.
    SetDisallowedTools { tools: Option<Vec<String>> },

    /// Update the model being used and refresh stable prompt context.
    #[allow(dead_code)]
    SetModel {
        model: String,
        mode: AppMode,
        route_limits: Option<codewhale_config::route::RouteLimits>,
    },

    /// Update auto-compaction settings
    SetCompaction { config: CompactionConfig },

    /// Replace the live user permission rules without clearing session-only
    /// approvals.
    SetPermissionRuleset {
        ruleset: codewhale_execpolicy::Ruleset,
    },

    /// Update the SSE idle timeout used for subsequent streamed turns.
    SetStreamChunkTimeout { timeout_secs: u64 },

    /// Update sub-agent runtime controls for subsequent turns.
    SetSubagentRuntimeConfig {
        enabled: bool,
        max_subagents: usize,
        launch_concurrency: usize,
        max_spawn_depth: u32,
        api_timeout_secs: u64,
        heartbeat_timeout_secs: u64,
    },

    /// Update tool schema projection for subsequent turns.
    SetToolSchemaPolicy {
        policy: crate::config::ToolSchemaPolicy,
    },

    /// Update the web-search backend for subsequent tool calls.
    SetSearchProvider {
        provider: crate::config::SearchProvider,
    },

    /// Replace the engine's merged Fleet roster after the setup wizard saves a
    /// project or personal profile. Subsequent turns can use the new role
    /// immediately instead of requiring an application restart.
    SetFleetRoster {
        roster: std::sync::Arc<crate::fleet::roster::FleetRoster>,
    },

    /// Sync engine session state (used for resume/load)
    SyncSession {
        session_id: Option<String>,
        messages: Vec<Message>,
        system_prompt: Option<SystemPrompt>,
        system_prompt_override: bool,
        model: String,
        workspace: PathBuf,
        workspace_roots: Vec<PathBuf>,
        mode: AppMode,
    },

    /// Run context compaction on one exact, structurally resolved provider
    /// route with policy derived from that same descriptor.
    CompactContext {
        /// Stable request identity allocated before the operation enters the
        /// bounded mailbox. Cancellation uses this id even when the provider
        /// future has not started yet.
        id: String,
        route: Box<ResolvedRuntimeRoute>,
        compaction: Box<CompactionConfig>,
    },

    /// Cancel one exact queued or running context-compaction request.
    CancelCompaction { id: String },

    /// Get a snapshot of the current session state (messages, tokens, etc.)
    /// for saving to disk. Returns the result via the oneshot sender so
    /// the caller doesn't have to compete with the SSE event stream.
    GetSessionSnapshot {
        tx: std::sync::Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<SessionSnapshot>>>>,
    },

    /// Get active provider request concurrency state for readiness surfaces.
    GetProviderRuntimeStatus {
        tx: std::sync::Arc<
            std::sync::Mutex<Option<tokio::sync::oneshot::Sender<ProviderRuntimeStatus>>>,
        >,
    },

    /// Observe the existing MCP pool without starting it or waiting for boot.
    GetMcpRuntimeSnapshot {
        tx: std::sync::Arc<
            std::sync::Mutex<
                Option<tokio::sync::oneshot::Sender<Option<crate::mcp::McpManagerSnapshot>>>,
            >,
        >,
    },

    /// Populate the engine-owned MCP pool once at UI boot and return a
    /// snapshot from that exact pool. This is not a config reload and never
    /// constructs a UI-owned discovery pool. Optional servers never block
    /// the first model turn: that turn snapshots currently-ready tools.
    BootstrapMcp {
        tx: std::sync::Arc<
            std::sync::Mutex<Option<tokio::sync::oneshot::Sender<McpBootstrapResult>>>,
        >,
    },

    /// Retry one failed MCP server on the existing engine pool and return a
    /// full snapshot. Ready siblings are never invalidated or reconnected.
    RetryMcpServer {
        name: String,
        tx: std::sync::Arc<
            std::sync::Mutex<Option<tokio::sync::oneshot::Sender<McpBootstrapResult>>>,
        >,
    },

    /// Force the engine-owned MCP config/catalog to reload and reconnect.
    /// The returned snapshot is taken from that same live pool.
    ReloadMcp {
        config_path: PathBuf,
        tx: std::sync::Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<McpReloadResult>>>>,
    },

    /// Run agent-driven context purging.
    PurgeContext,

    /// Edit the last user message: remove the last user+assistant exchange
    /// from the session, then re-send with the new content.
    #[allow(dead_code)]
    EditLastTurn {
        new_message: String,
        /// Host-supplied correlation token, echoed on the replayed turn's
        /// `Event::TurnStarted` (see `Op::SendMessage::submission_id`).
        submission_id: Option<String>,
    },

    /// Enable or disable the background advisor watcher for this session.
    /// When enabled, a fire-and-forget background task runs after each turn
    /// that contained tool calls and emits an `Event::AdvisoryNote` with
    /// concise observations. (#3982)
    SetAdvisorEnabled { enabled: bool },

    /// Shutdown the engine
    Shutdown,
}
