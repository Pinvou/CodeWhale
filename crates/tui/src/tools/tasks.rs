//! Durable task, gate, and PR-attempt tools.

use std::path::{Path, PathBuf};
use std::time::Instant;

use async_trait::async_trait;
use chrono::Utc;
use serde_json::{Value, json};
use tokio::process::Command;
use uuid::Uuid;

use crate::command_safety::{SafetyLevel, analyze_command};
use crate::dependencies::ExternalTool;
use crate::task_manager::{
    NewTaskRequest, TaskArtifactRef, TaskAttemptRecord, TaskCancelDisposition, TaskGateRecord,
    TaskRecord,
};
use crate::tools::shell::BashTool;
use crate::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    optional_bool, optional_bool_opt, optional_str, optional_u64, required_str,
};
use crate::work_graph::{
    CancelOutcome, OperationIntent, OperationObservation, OperationOwnerSnapshot, OwnerState,
    task_owner_snapshot,
};

const MAX_SUMMARY_CHARS: usize = 900;
const DEFAULT_GATE_TIMEOUT_MS: u64 = 120_000;
const MAX_GATE_TIMEOUT_MS: u64 = 600_000;

fn build_gate_command_parts(command: &str) -> (String, Vec<String>) {
    (
        "/bin/sh".to_string(),
        vec!["-lc".to_string(), command.to_string()],
    )
}

fn build_gate_command(command: &str, cwd: &Path) -> Command {
    let (program, args) = build_gate_command_parts(command);
    let mut cmd = Command::new(program);
    // Pipe ends and the Unix process group are configured by
    // run_bounded_child_observed; on timeout it kills the child's whole
    // process group, which `timeout(cmd.output())` + kill_on_drop could not
    // do — the kill targeted the direct child only, orphaning any command
    // the shell had forked.
    cmd.args(args).current_dir(cwd);
    cmd
}

fn task_shell_wait_input(mut input: Value) -> Value {
    if input.get("wait").is_none_or(Value::is_null)
        && input.get("block").is_none_or(Value::is_null)
        && let Some(object) = input.as_object_mut()
    {
        object.insert("wait".to_string(), Value::Bool(false));
    }
    input
}

/// Unified durable-task tool (piagent phase B).
///
/// The model sees one tool, `tasks`, with an `action` parameter routing to
/// the per-action logic below. The per-action `task_*` / `pr_attempt_*`
/// execution aliases were removed in v0.9.3.
///
/// `TaskShellStartTool` / `TaskShellWaitTool` stay separate: the registry
/// gates them behind `allow_shell` (see `with_runtime_task_shell_tools`),
/// which differs from every other action in this family.
pub struct TasksTool {
    name: &'static str,
    read_only: bool,
}

pub struct TaskShellStartTool;
pub struct TaskShellWaitTool;

/// Actions the Plan-mode read-only surface exposes.
const READ_ACTIONS: &[&str] = &["list", "read", "pr_attempt_list", "pr_attempt_read"];
const ALL_ACTIONS: &[&str] = &[
    "create",
    "list",
    "read",
    "cancel",
    "gate_run",
    "pr_attempt_record",
    "pr_attempt_list",
    "pr_attempt_read",
    "pr_attempt_preflight",
];

impl TasksTool {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            read_only: false,
        }
    }

    /// Plan-mode variant: only the read-only actions are advertised and routed.
    pub const fn read_only(name: &'static str) -> Self {
        Self {
            name,
            read_only: true,
        }
    }

    fn allowed_actions(&self) -> &'static [&'static str] {
        if self.read_only {
            READ_ACTIONS
        } else {
            ALL_ACTIONS
        }
    }

    fn resolve_action<'a>(&'a self, input: &'a Value) -> Result<&'a str, ToolError> {
        let action = input.get("action").and_then(Value::as_str).ok_or_else(|| {
            ToolError::invalid_input(format!(
                "tasks: missing `action` (one of: {})",
                self.allowed_actions().join(", ")
            ))
        })?;
        if self.allowed_actions().contains(&action) {
            Ok(action)
        } else {
            Err(ToolError::invalid_input(format!(
                "tasks: invalid action `{action}` (one of: {})",
                self.allowed_actions().join(", ")
            )))
        }
    }

    fn action_is_read(action: &str) -> bool {
        READ_ACTIONS.contains(&action)
    }

    fn action_requires_approval(action: &str) -> bool {
        !Self::action_is_read(action)
    }
}

#[async_trait]
impl ToolSpec for TasksTool {
    // The schema uses MFJS-unsupported keywords (bounds / nested or root
    // composition), so the strict projection would drop this tool from
    // every Moonshot request. Opt into the explicit strict:false relaxed
    // lane: the original schema ships verbatim behind the object-root
    // proof and local resource budgets (same escape as apply_patch).
    fn strict(&self) -> Option<bool> {
        Some(false)
    }

    fn name(&self) -> &'static str {
        self.name
    }

    fn model_visible(&self) -> bool {
        true
    }

    fn description(&self) -> &'static str {
        if self.read_only {
            "Inspect durable tasks and their PR attempts. Actions: \"list\", \"read\", \"pr_attempt_list\", \"pr_attempt_read\"."
        } else {
            "Manage durable background tasks through TaskManager. Durable tasks are restart-aware executable work, distinct from sub-agents. Actions: \"create\" (enqueue; approval), \"list\", \"read\", \"cancel\" (approval), \"gate_run\" (run an approved verification gate command and return structured evidence; approval), \"pr_attempt_record\" (approval), \"pr_attempt_list\", \"pr_attempt_read\", \"pr_attempt_preflight\" (approval). When shell execution is enabled for the task (allow_shell on, non-plan mode), use task_shell_start for long-running shell work."
        }
    }

    fn input_schema(&self) -> Value {
        let actions: Vec<&str> = self.allowed_actions().to_vec();
        let mut properties = serde_json::Map::new();
        properties.insert(
            "action".to_string(),
            json!({
                "type": "string",
                "enum": actions,
                "description": "Action to perform."
            }),
        );
        if !self.read_only {
            properties.insert(
                "prompt".to_string(),
                json!({ "type": "string", "description": "Work prompt for the durable task (action=create)." }),
            );
            properties.insert(
                "model_provider".to_string(),
                json!({ "type": "string", "description": "Provider kind for the pinned model. Omit to inherit the configured provider." }),
            );
            properties.insert(
                "model_provider_id".to_string(),
                json!({ "type": "string", "description": "Exact configured provider id, including named custom routes. Keeps the model on that route." }),
            );
            properties.insert(
                "model".to_string(),
                json!({ "type": "string", "description": "Model id for the task's session, used as given. Omit to use the configured default model. Required when model_provider or model_provider_id is set. (action=create)" }),
            );
            properties.insert(
                "workspace".to_string(),
                json!({ "type": "string", "description": "Workspace path; defaults to current workspace. (action=create)" }),
            );
            properties.insert(
                "mode".to_string(),
                json!({ "type": "string", "enum": ["agent", "plan", "operate"], "description": "Operating mode for the task's session. 'plan' runs read-only: shell is disabled even if allow_shell is true, and plan's read-only blocks are not lifted by auto_approve (which otherwise skips approval prompts; armed ask-on-guardrail guardrails still prompt). trust_mode's effects still apply in plan. 'agent' (default) and 'operate' run with the task's allow_shell/trust_mode/auto_approve values. (action=create)" }),
            );
            properties.insert(
                "allow_shell".to_string(),
                json!({ "type": "boolean", "description": "Whether the task's session may run shell commands. Passing true or false is honored subject to the mode — plan keeps shell disabled even when this is true (see mode); omitting falls back to the configured durable-task allow-shell setting, which is false unless shell execution is enabled in config. (action=create)" }),
            );
            properties.insert(
                "trust_mode".to_string(),
                json!({ "type": "boolean", "description": "Run the task with trust mode: file paths are accepted without workspace-boundary validation, and when auto_approve is on, a tool call the sandbox denies is retried with full access instead of being denied. Defaults to false. (action=create)" }),
            );
            properties.insert(
                "auto_approve".to_string(),
                json!({ "type": "boolean", "description": "Run the task with tool calls auto-approved (full-access posture, no approval prompts — armed ask-on-guardrail guardrails still force a human approval for the calls they guard). Defaults to false. (action=create)" }),
            );
            properties.insert(
                "gate".to_string(),
                json!({
                    "type": "string",
                    "enum": ["fmt", "check", "clippy", "test", "custom"],
                    "description": "Gate category. (action=gate_run)"
                }),
            );
            properties.insert(
                "command".to_string(),
                json!({ "type": "string", "description": "Command to run. A command the safety classifier rates dangerous is refused with BLOCKED (nothing runs) unless the session itself runs with auto-approve. (action=gate_run)" }),
            );
            properties.insert(
                "cwd".to_string(),
                json!({ "type": "string", "description": "Optional working directory within the workspace. (action=gate_run)" }),
            );
            properties.insert(
                "timeout_ms".to_string(),
                json!({ "type": "integer", "minimum": 1000, "maximum": 600000, "description": "Kill deadline for the gate command in milliseconds. Defaults to 120000; values outside the declared range are clamped into it when the gate runs — negative or non-integer values are rejected as a type error before that. On expiry the process group is killed, the result reports timed_out with no exit code, and any partial output is kept. (action=gate_run)" }),
            );
            properties.insert(
                "attempt_group_id".to_string(),
                json!({ "type": "string", "description": "Label grouping related attempts for correlation across pr_attempt_list and pr_attempt_read; shown in the task timeline. Any string; a fresh random group id is generated when omitted. (action=pr_attempt_record)" }),
            );
            properties.insert(
                "attempt_index".to_string(),
                json!({ "type": "integer", "minimum": 1, "description": "This attempt's position within its group (1-based), shown as 'index/count' in the task timeline. Defaults to 1; values below 1 are clamped to 1, and negative or non-integer values are rejected as a type error. (action=pr_attempt_record)" }),
            );
            properties.insert(
                "attempt_count".to_string(),
                json!({ "type": "integer", "minimum": 1, "description": "Total number of attempts intended for the group, shown as 'index/count' in the task timeline. Defaults to 1; values below 1 are clamped to 1, and negative or non-integer values are rejected as a type error. (action=pr_attempt_record)" }),
            );
            properties.insert(
                "summary".to_string(),
                json!({ "type": "string", "description": "Attempt summary (action=pr_attempt_record)." }),
            );
            properties.insert(
                "verification".to_string(),
                json!({ "type": "array", "items": { "type": "string" }, "description": "Verification evidence lines recorded with the attempt, returned by pr_attempt_list and pr_attempt_read. Omit for an empty list; non-string entries are dropped. (action=pr_attempt_record)" }),
            );
        }
        properties.insert(
            "attempt_id".to_string(),
            json!({ "type": "string", "description": "Attempt id to fetch, as returned by pr_attempt_list. Matched exactly; an unknown id fails with 'Attempt not found'. (action=pr_attempt_read/preflight)" }),
        );
        properties.insert(
            "task_id".to_string(),
            json!({ "type": "string", "description": "Full task id or unambiguous prefix (action=cancel); omitted, it defaults to the active task (action=read/pr_attempt_*)." }),
        );
        properties.insert(
            "limit".to_string(),
            json!({ "type": "integer", "minimum": 1, "maximum": 100, "default": 20, "description": "Maximum number of tasks returned, newest first. Values outside the declared range are clamped into it, and negative or non-integer values are rejected as a type error. (action=list)" }),
        );
        json!({
            "type": "object",
            "properties": properties,
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        if self.read_only {
            vec![ToolCapability::ReadOnly]
        } else {
            vec![
                ToolCapability::ExecutesCode,
                ToolCapability::RequiresApproval,
            ]
        }
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        if self.read_only {
            ApprovalRequirement::Auto
        } else {
            ApprovalRequirement::Required
        }
    }

    fn approval_requirement_for(&self, input: &Value) -> ApprovalRequirement {
        match self.resolve_action(input) {
            Ok(action) if Self::action_requires_approval(action) => ApprovalRequirement::Required,
            Ok(_) => ApprovalRequirement::Auto,
            Err(_) => self.approval_requirement(),
        }
    }

    fn is_read_only_for(&self, input: &Value) -> bool {
        match self.resolve_action(input) {
            Ok(action) => Self::action_is_read(action),
            Err(_) => self.is_read_only(),
        }
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        match self.resolve_action(&input)? {
            "create" => self.execute_create(&input, context).await,
            "list" => self.execute_list(&input, context).await,
            "read" => self.execute_read(&input, context).await,
            "cancel" => self.execute_cancel(&input, context).await,
            "gate_run" => self.execute_gate_run(&input, context).await,
            "pr_attempt_record" => self.execute_pr_attempt_record(&input, context).await,
            "pr_attempt_list" => self.execute_pr_attempt_list(&input, context).await,
            "pr_attempt_read" => self.execute_pr_attempt_read(&input, context).await,
            "pr_attempt_preflight" => self.execute_pr_attempt_preflight(&input, context).await,
            action => Err(ToolError::invalid_input(format!(
                "tasks: invalid action `{action}`"
            ))),
        }
    }
}

impl TasksTool {
    async fn execute_create(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .task_manager
            .as_ref()
            .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
        let workspace = match optional_str(input, "workspace")?.map(PathBuf::from) {
            Some(workspace) => {
                crate::utils::absolute_workspace_path(&workspace, &context.workspace)
            }
            None => {
                crate::utils::absolute_workspace_path(std::path::Path::new("."), &context.workspace)
            }
        };
        let trust_mode = optional_bool_opt(input, "trust_mode")?;
        if context.protected_subagent_transcripts().is_some()
            && crate::utils::workspace_conflicts_with_protected_state(
                &workspace,
                &context.workspace,
            )
        {
            return Err(ToolError::permission_denied(
                "task workspace cannot be an ancestor of or inside the protected state namespace of the current workspace while protected sub-agent state is active",
            ));
        }
        if context.protected_subagent_transcripts().is_some()
            && trust_mode == Some(true)
            && crate::sandbox::read_guard::canonicalize_for_check(&workspace)
                != crate::sandbox::read_guard::canonicalize_for_check(&context.workspace)
        {
            return Err(ToolError::permission_denied(
                "a trusted task workspace must match the current workspace while protected sub-agent state is active",
            ));
        }
        let prompt = required_str(input, "prompt")?.to_string();
        let req = NewTaskRequest {
            prompt: prompt.clone(),
            model: optional_str(input, "model")?.map(ToString::to_string),
            model_provider: optional_str(input, "model_provider")?.map(ToString::to_string),
            model_provider_id: optional_str(input, "model_provider_id")?.map(ToString::to_string),
            workspace: Some(workspace),
            mode: optional_str(input, "mode")?.map(ToString::to_string),
            // Authority declarations: read strictly. A malformed value that
            // silently reads as "unset" is a restriction that evaporates.
            allow_shell: optional_bool_opt(input, "allow_shell")?,
            trust_mode,
            auto_approve: optional_bool_opt(input, "auto_approve")?,
            owner_session_id: Some(context.state_namespace.clone()),
        };
        let task_id = crate::task_manager::TaskManager::new_task_id();
        if let Some(work) = context.runtime.work.as_ref() {
            work.register_operation(
                &context.state_namespace,
                OperationIntent::new(
                    format!("task:{task_id}"),
                    prompt,
                    true,
                    "task_create",
                    &task_id,
                ),
            )
            .map_err(ToolError::execution_failed)?;
        }
        let task = match manager.add_task_with_id(req, task_id.clone()).await {
            Ok(task) => task,
            Err(err) => {
                if let Some(work) = context.runtime.work.as_ref() {
                    let _ = work.reconcile_operation(
                        &context.state_namespace,
                        OperationOwnerSnapshot::new(
                            format!("task:{task_id}"),
                            OwnerState::Failed,
                            1,
                            Utc::now().timestamp_millis(),
                        ),
                    );
                }
                return Err(ToolError::execution_failed(err.to_string()));
            }
        };
        let lifecycle_warning = reconcile_task_record(context, &task).err().map(|err| {
            tracing::warn!(task_id = %task.id, error = %err, "task was created but Work lifecycle reconciliation failed");
            err.to_string()
        });
        task_result_with_lifecycle_warning("task_create", &task, lifecycle_warning.as_deref())
    }

    async fn execute_list(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .task_manager
            .as_ref()
            .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
        let limit = optional_u64(input, "limit", 20)?.clamp(1, 100) as usize;
        let tasks = manager
            .list_tasks_for_owner(Some(limit), None, &context.state_namespace)
            .await;
        ToolResult::json(&json!({
            "summary": format!("{} durable task(s)", tasks.len()),
            "tasks": tasks,
        }))
        .map_err(|e| ToolError::execution_failed(e.to_string()))
    }

    async fn execute_read(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let task = read_task_for_input(input, context).await?;
        task_result("task_read", &task)
    }

    async fn execute_cancel(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .task_manager
            .as_ref()
            .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
        let task_id = required_str(input, "task_id")?;
        let cancellation = if context.runtime.active_task_id.as_deref() == Some(task_id) {
            // `active_task_id` is stamped from the immutable runtime thread
            // record, not model input. Preserve self-cancel for a running task,
            // but fail closed for ownerless legacy records.
            manager.cancel_task_for_active_runtime(task_id).await
        } else {
            manager
                .cancel_task_for_owner(task_id, &context.state_namespace)
                .await
        }
        .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        let task = cancellation.task;
        let cancel_outcome = match cancellation.disposition {
            TaskCancelDisposition::Forced => CancelOutcome::Forced,
            TaskCancelDisposition::Requested => CancelOutcome::Requested,
            TaskCancelDisposition::AlreadyFinished => CancelOutcome::AlreadyFinished,
        };
        let mut lifecycle_warnings = Vec::new();
        if let Some(work) = context.runtime.work.as_ref() {
            let external = format!("task:{}", task.id);
            if work.has_operation_binding(Some(&context.state_namespace), &external)
                && let Err(err) = work.reconcile_observation(
                    &context.state_namespace,
                    &external,
                    OperationObservation::CancelUpdate {
                        outcome: cancel_outcome,
                        at: Utc::now().timestamp_millis(),
                    },
                )
            {
                tracing::warn!(task_id = %task.id, error = %err, "task was cancelled but Work cancel reconciliation failed");
                lifecycle_warnings.push(err);
            }
        }
        if let Err(err) = reconcile_task_record(context, &task) {
            tracing::warn!(task_id = %task.id, error = %err, "task cancellation succeeded but owner-state reconciliation failed");
            lifecycle_warnings.push(err.to_string());
        }
        let lifecycle_warning =
            (!lifecycle_warnings.is_empty()).then(|| lifecycle_warnings.join("; "));
        task_result_with_lifecycle_warning("task_cancel", &task, lifecycle_warning.as_deref())
    }

    async fn execute_gate_run(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let gate = required_str(input, "gate")?.to_string();
        let command = required_str(input, "command")?.to_string();
        let timeout_ms = optional_u64(input, "timeout_ms", DEFAULT_GATE_TIMEOUT_MS)?
            .clamp(1_000, MAX_GATE_TIMEOUT_MS);
        let cwd = resolve_cwd(context, optional_str(input, "cwd")?)?;

        let safety = analyze_command(&command);
        if !context.auto_approve && matches!(safety.level, SafetyLevel::Dangerous) {
            return Ok(ToolResult::error(format!(
                "BLOCKED: gate command classified dangerous: {}",
                safety.reasons.join("; ")
            ))
            .with_metadata(json!({
                "safety_level": "dangerous",
                "blocked": true,
                "reasons": safety.reasons,
            })));
        }

        let started = Instant::now();
        let mut cmd = build_gate_command(&command, &cwd);
        // A gate that could not even spawn is still gate evidence, so the
        // runner's error is recorded as `spawn_error` instead of surfacing
        // a tool error no classifier can describe.
        let (exit_code, stdout, stderr, timed_out, spawn_error) =
            match crate::tools::process::run_bounded_child_observed(
                &mut cmd,
                None,
                std::time::Duration::from_millis(timeout_ms),
                "gate",
            )
            .await
            {
                Ok(outcome) => {
                    // A timed-out gate is SIGKILLed and never reported a
                    // code, so keep the exit code absent: hook `exit_code`
                    // conditions must not match on a fabricated one (the
                    // conventional 128+SIGKILL doubles as the OOM-kill
                    // code), and `timed_out` beside it is the timeout
                    // signal.
                    let exit_code = outcome.output.status.code();
                    let timed_out = outcome.timed_out;
                    (
                        exit_code,
                        String::from_utf8_lossy(&outcome.output.stdout).to_string(),
                        String::from_utf8_lossy(&outcome.output.stderr).to_string(),
                        timed_out,
                        None,
                    )
                }
                Err(e) => (
                    None,
                    String::new(),
                    String::new(),
                    false,
                    Some(e.to_string()),
                ),
            };

        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

        let full_log = format!(
            "$ {command}\n\n[stdout]\n{stdout}\n\n[stderr]\n{stderr}\n{}",
            spawn_error
                .as_ref()
                .map(|e| format!("\n[spawn_error]\n{e}\n"))
                .unwrap_or_default()
        );
        let summary_source = if !stderr.trim().is_empty() {
            stderr.as_str()
        } else if !stdout.trim().is_empty() {
            stdout.as_str()
        } else {
            spawn_error.as_deref().unwrap_or("(no output)")
        };
        let summary = summarize(summary_source, MAX_SUMMARY_CHARS);
        let status = if timed_out {
            "timeout"
        } else if spawn_error.is_some() {
            "failed"
        } else if exit_code == Some(0) {
            "passed"
        } else {
            "failed"
        };
        let classification = classify_gate_failure(&gate, status, timed_out, &stderr, &stdout);
        let log_path = write_runtime_artifact(context, "gate", &full_log).await?;
        let gate_record = TaskGateRecord {
            id: format!("gate_{}", &Uuid::new_v4().to_string()[..8]),
            gate: gate.clone(),
            command: command.clone(),
            cwd: cwd.clone(),
            exit_code,
            status: status.to_string(),
            classification,
            duration_ms,
            summary: summary.clone(),
            log_path: log_path.clone(),
            recorded_at: Utc::now(),
        };

        let content = json!({
            "gate": gate_record,
            "stdout_summary": summarize(&stdout, MAX_SUMMARY_CHARS),
            "stderr_summary": summarize(&stderr, MAX_SUMMARY_CHARS),
        });
        let mut metadata = json!({
            "command": command,
            "cwd": cwd,
            "exit_code": exit_code,
            "duration_ms": duration_ms,
            "timed_out": timed_out,
            "task_updates": {
                "gate": gate_record,
                "artifacts": artifact_updates("gate_log", log_path.clone(), &summary)
            }
        });
        if let Some(err) = &spawn_error {
            metadata["spawn_error"] = json!(err);
        }
        if let Some(path) = log_path {
            metadata["artifact_path"] = json!(path);
        }
        Ok(ToolResult::json(&content)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?
            .with_metadata(metadata))
    }

    async fn execute_pr_attempt_record(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let task_id = read_task_for_input(input, context).await?.id;
        let base_sha = git_output(&context.workspace, &["rev-parse", "HEAD"])
            .await
            .ok();
        let head_sha = base_sha.clone();
        let branch = git_output(&context.workspace, &["rev-parse", "--abbrev-ref", "HEAD"])
            .await
            .ok();
        let diff = guarded_diff_output(context, &["--binary"]).await?;
        if diff.trim().is_empty() {
            return Ok(ToolResult::error(
                "No working-tree diff to record as an attempt.",
            ));
        }
        let changed_files = guarded_diff_output(context, &["--name-only"])
            .await?
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let patch_path = write_task_artifact_for(context, &task_id, "attempt_patch", &diff).await?;
        let attempt = TaskAttemptRecord {
            id: format!("attempt_{}", &Uuid::new_v4().to_string()[..8]),
            attempt_group_id: optional_str(input, "attempt_group_id")?
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("attempt_group_{}", &Uuid::new_v4().to_string()[..8])),
            attempt_index: optional_u64(input, "attempt_index", 1)?.max(1) as u32,
            attempt_count: optional_u64(input, "attempt_count", 1)?.max(1) as u32,
            base_ref: branch.clone(),
            base_sha,
            head_ref: branch,
            head_sha,
            summary: required_str(input, "summary")?.to_string(),
            changed_files,
            patch_path: patch_path.clone(),
            verification: input
                .get("verification")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            selected: false,
            recorded_at: Utc::now(),
        };
        let metadata = json!({
            "task_id": task_id,
            "task_updates": {
                "attempt": attempt,
                "artifacts": artifact_updates("attempt_patch", patch_path.clone(), "Captured git diff for PR attempt")
            }
        });
        if context.runtime.active_task_id.as_deref() != Some(task_id.as_str())
            && let Some(manager) = context.runtime.task_manager.as_ref()
        {
            manager
                .record_tool_metadata(&task_id, &metadata)
                .await
                .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        }
        Ok(ToolResult::json(&metadata)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?
            .with_metadata(metadata))
    }

    async fn execute_pr_attempt_list(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let task = read_task_for_input(input, context).await?;
        ToolResult::json(&json!({ "task_id": task.id, "attempts": task.attempts }))
            .map_err(|e| ToolError::execution_failed(e.to_string()))
    }

    async fn execute_pr_attempt_read(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let task = read_task_for_input(input, context).await?;
        let attempt_id = required_str(input, "attempt_id")?;
        let attempt = task
            .attempts
            .iter()
            .find(|attempt| attempt.id == attempt_id)
            .ok_or_else(|| ToolError::invalid_input(format!("Attempt not found: {attempt_id}")))?;
        ToolResult::json(attempt).map_err(|e| ToolError::execution_failed(e.to_string()))
    }

    async fn execute_pr_attempt_preflight(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .task_manager
            .as_ref()
            .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
        let task = read_task_for_input(input, context).await?;
        let attempt_id = required_str(input, "attempt_id")?;
        let attempt = task
            .attempts
            .iter()
            .find(|attempt| attempt.id == attempt_id)
            .ok_or_else(|| ToolError::invalid_input(format!("Attempt not found: {attempt_id}")))?;
        let patch_ref = attempt
            .patch_path
            .as_ref()
            .ok_or_else(|| ToolError::invalid_input("Attempt has no patch artifact"))?;
        let patch_path = manager.artifact_absolute_path(patch_ref);
        let workspace = context.workspace.clone();
        let out = tokio::task::spawn_blocking(move || {
            crate::dependencies::Git::command()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "git not found"))?
                .args(["apply", "--check"])
                .arg(&patch_path)
                .current_dir(&workspace)
                .output()
        })
        .await
        .map_err(|join_err| {
            // Surface the otherwise-discarded join error for debugging; the
            // returned ToolError (and thus user-facing behavior) is unchanged.
            tracing::debug!(error = %join_err, "git apply --check spawn_blocking task failed to join");
            ToolError::execution_failed(format!("git apply --check panicked: {join_err}"))
        })?
        .map_err(|e| ToolError::execution_failed(format!("git apply --check failed: {e}")))?;
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let stderr = String::from_utf8_lossy(&out.stderr).to_string();
        ToolResult::json(&json!({
            "attempt_id": attempt_id,
            "patch_path": patch_ref,
            "would_apply": out.status.success(),
            "exit_code": out.status.code(),
            "stdout_summary": summarize(&stdout, MAX_SUMMARY_CHARS),
            "stderr_summary": summarize(&stderr, MAX_SUMMARY_CHARS),
            "mutated_worktree": false
        }))
        .map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

#[async_trait]
impl ToolSpec for TaskShellStartTool {
    // The schema uses MFJS-unsupported keywords (bounds / nested or root
    // composition), so the strict projection would drop this tool from
    // every Moonshot request. Opt into the explicit strict:false relaxed
    // lane: the original schema ships verbatim behind the object-root
    // proof and local resource budgets (same escape as apply_patch).
    fn strict(&self) -> Option<bool> {
        Some(false)
    }

    fn name(&self) -> &'static str {
        "task_shell_start"
    }

    fn description(&self) -> &'static str {
        "Start a long-running shell command in the background and return a shell task_id immediately. Completion is delivered automatically as an internal runtime event and remains visible in the task/status surface; use task_shell_wait only for early output, explicit barriers, or gate evidence on the active durable task."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "command": { "type": "string" },
                "cwd": { "type": "string", "description": "Optional working directory within the workspace." },
                "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 600000, "description": "Accepted for interface compatibility but not enforced: the command always starts in the background and is not bounded by this timeout. A running shell task keeps running until the command finishes or you cancel it through the shell session controls (discover them with `tool_search`)." },
                "stdin": { "type": "string" },
                "tty": { "type": "boolean" }
            },
            "required": ["command"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![
            ToolCapability::ExecutesCode,
            ToolCapability::RequiresApproval,
        ]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Required
    }

    fn starts_detached_for(&self, input: &Value) -> bool {
        input.get("command").and_then(Value::as_str).is_some()
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let mut shell_input = json!({
            "command": required_str(&input, "command")?,
            "background": true,
            "timeout_ms": optional_u64(&input, "timeout_ms", DEFAULT_GATE_TIMEOUT_MS)?
                .clamp(1_000, MAX_GATE_TIMEOUT_MS),
        });
        if let Some(cwd) = optional_str(&input, "cwd")? {
            let cwd = resolve_cwd(context, Some(cwd))?;
            shell_input["cwd"] = json!(cwd);
        }
        if let Some(stdin) = optional_str(&input, "stdin")? {
            shell_input["stdin"] = json!(stdin);
        }
        if optional_bool(&input, "tty", false)? {
            shell_input["tty"] = json!(true);
        }
        let mut result = BashTool::new("Bash").execute(shell_input, context).await?;
        if let Some(metadata) = result.metadata.as_mut() {
            metadata["background"] = json!(true);
            metadata["task_shell"] = json!(true);
        }
        Ok(result)
    }
}

#[async_trait]
impl ToolSpec for TaskShellWaitTool {
    // The schema uses MFJS-unsupported keywords (bounds / nested or root
    // composition), so the strict projection would drop this tool from
    // every Moonshot request. Opt into the explicit strict:false relaxed
    // lane: the original schema ships verbatim behind the object-root
    // proof and local resource budgets (same escape as apply_patch).
    fn strict(&self) -> Option<bool> {
        Some(false)
    }

    fn name(&self) -> &'static str {
        "task_shell_wait"
    }

    fn description(&self) -> &'static str {
        "Poll a background shell task without blocking the agent indefinitely. Completion is delivered automatically; use this only for early output, explicit barriers, or gate evidence. If `gate` is supplied and the shell task has completed, records structured gate evidence on the active durable task."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task_id": { "type": "string", "description": "Background shell task id returned by task_shell_start." },
                "wait": { "type": "boolean", "default": false },
                "timeout_ms": { "type": "integer", "minimum": 1000, "maximum": 600000 },
                "gate": { "type": "string", "enum": ["fmt", "check", "clippy", "test", "custom"] },
                "command": { "type": "string", "description": "Original command, used when recording gate evidence." }
            },
            "required": ["task_id"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let shell_input = task_shell_wait_input(input.clone());
        let result = BashTool::alias("exec_shell_wait", "wait")
            .execute(shell_input, context)
            .await?;
        let Some(gate) = optional_str(&input, "gate")? else {
            return Ok(result);
        };
        let status = result
            .metadata
            .as_ref()
            .and_then(|m| m.get("status"))
            .and_then(Value::as_str)
            .unwrap_or("Running");
        if status == "Running" {
            return Ok(result);
        }
        let exit_code = result
            .metadata
            .as_ref()
            .and_then(|m| m.get("exit_code"))
            .and_then(Value::as_i64)
            .and_then(|v| i32::try_from(v).ok());
        let duration_ms = result
            .metadata
            .as_ref()
            .and_then(|m| m.get("duration_ms"))
            .and_then(Value::as_u64)
            .unwrap_or_default();
        let command = optional_str(&input, "command")?.unwrap_or("(background shell)");
        let log_path = write_runtime_artifact(context, "background_gate", &result.content).await?;
        let gate_status = if exit_code == Some(0) {
            "passed"
        } else if status == "TimedOut" {
            "timeout"
        } else {
            "failed"
        };
        let gate_record = TaskGateRecord {
            id: format!("gate_{}", &Uuid::new_v4().to_string()[..8]),
            gate: gate.to_string(),
            command: command.to_string(),
            cwd: context.workspace.clone(),
            exit_code,
            status: gate_status.to_string(),
            classification: classify_gate_failure(
                gate,
                gate_status,
                status == "TimedOut",
                &result.content,
                "",
            ),
            duration_ms,
            summary: summarize(&result.content, MAX_SUMMARY_CHARS),
            log_path: log_path.clone(),
            recorded_at: Utc::now(),
        };
        let mut metadata = result.metadata.clone().unwrap_or_else(|| json!({}));
        metadata["background"] = json!(true);
        metadata["task_updates"] = json!({
            "gate": gate_record,
            "artifacts": artifact_updates("background_gate_log", log_path, "Background shell gate output")
        });
        Ok(result.with_metadata(metadata))
    }
}

fn reconcile_task_record(context: &ToolContext, task: &TaskRecord) -> Result<(), ToolError> {
    let Some(work) = context.runtime.work.as_ref() else {
        return Ok(());
    };
    let external = format!("task:{}", task.id);
    if !work.has_operation_binding(Some(&context.state_namespace), &external) {
        return Ok(());
    }
    work.reconcile_operation(
        &context.state_namespace,
        task_owner_snapshot(
            &task.id,
            task.status,
            task.lifecycle_seq,
            task.created_at,
            task.started_at,
            task.ended_at,
        ),
    )
    .map(|_| ())
    .map_err(ToolError::execution_failed)
}

fn task_result(label: &str, task: &TaskRecord) -> Result<ToolResult, ToolError> {
    task_result_with_lifecycle_warning(label, task, None)
}

fn task_result_with_lifecycle_warning(
    label: &str,
    task: &TaskRecord,
    lifecycle_warning: Option<&str>,
) -> Result<ToolResult, ToolError> {
    ToolResult::json(&json!({
        "summary": format!("{label}: {} ({:?})", task.id, task.status),
        "task": task,
        "lifecycle_warning": lifecycle_warning,
    }))
    .map_err(|e| ToolError::execution_failed(e.to_string()))
}

fn resolve_cwd(context: &ToolContext, raw: Option<&str>) -> Result<PathBuf, ToolError> {
    match raw {
        Some(path) => {
            let resolved = context.resolve_path(path)?;
            if resolved.is_dir() {
                Ok(resolved)
            } else {
                Err(ToolError::invalid_input(format!(
                    "cwd must be a directory: {path}"
                )))
            }
        }
        None => Ok(context.workspace.clone()),
    }
}

async fn write_runtime_artifact(
    context: &ToolContext,
    label: &str,
    content: &str,
) -> Result<Option<PathBuf>, ToolError> {
    let Some(task_id) = context.runtime.active_task_id.as_deref() else {
        return Ok(None);
    };
    let manager = context.runtime.task_manager.as_ref();
    if let Some(manager) = manager {
        return manager
            .write_task_artifact(task_id, label, content)
            .map(Some)
            .map_err(|e| ToolError::execution_failed(e.to_string()));
    }
    let Some(data_dir) = context.runtime.task_data_dir.as_ref() else {
        return Ok(None);
    };
    let artifact_dir = data_dir.join("artifacts").join(task_id);
    let filename = format!(
        "{}_{}.txt",
        Utc::now().format("%Y%m%dT%H%M%S%.3fZ"),
        sanitize_filename(label)
    );
    let absolute = artifact_dir.join(filename);
    let content_owned = content.to_owned();
    let abs = absolute.clone();
    tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&artifact_dir)?;
        std::fs::write(&abs, content_owned)?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .map_err(|e| {
        // Surface the otherwise-discarded join error for debugging; the
        // returned ToolError (and thus user-facing behavior) is unchanged.
        tracing::debug!(error = %e, "artifact write spawn_blocking task failed to join");
        ToolError::execution_failed(format!("artifact write task panicked: {e}"))
    })?
    .map_err(|e| ToolError::execution_failed(format!("write artifact: {e}")))?;
    Ok(Some(
        absolute
            .strip_prefix(data_dir)
            .map(PathBuf::from)
            .unwrap_or(absolute),
    ))
}

async fn write_task_artifact_for(
    context: &ToolContext,
    task_id: &str,
    label: &str,
    content: &str,
) -> Result<Option<PathBuf>, ToolError> {
    if let Some(manager) = context.runtime.task_manager.as_ref() {
        return manager
            .write_task_artifact(task_id, label, content)
            .map(Some)
            .map_err(|e| ToolError::execution_failed(e.to_string()));
    }
    if context.runtime.active_task_id.as_deref() != Some(task_id) {
        return Ok(None);
    }
    write_runtime_artifact(context, label, content).await
}

fn artifact_updates(label: &str, path: Option<PathBuf>, summary: &str) -> Value {
    match path {
        Some(path) => json!([TaskArtifactRef {
            label: label.to_string(),
            path,
            summary: summarize(summary, 240),
            created_at: Utc::now(),
        }]),
        None => json!([]),
    }
}

async fn read_task_for_input(
    input: &Value,
    context: &ToolContext,
) -> Result<TaskRecord, ToolError> {
    let manager = context
        .runtime
        .task_manager
        .as_ref()
        .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
    let task_id = task_id_from_input_or_context(input, context)?;
    if context.runtime.active_task_id.as_deref() == Some(task_id.as_str()) {
        // Runtime thread construction stamps `active_task_id` from its durable
        // thread record. It is not a tool parameter, so an owned task may read
        // itself even though its execution engine has a distinct namespace.
        manager
            .get_task_for_active_runtime(&task_id)
            .await
            .map_err(|e| ToolError::execution_failed(e.to_string()))
    } else {
        manager
            .get_task_for_owner(&task_id, &context.state_namespace)
            .await
            .map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

fn task_id_from_input_or_context(
    input: &Value,
    context: &ToolContext,
) -> Result<String, ToolError> {
    optional_str(input, "task_id")?
        .map(ToString::to_string)
        .or_else(|| context.runtime.active_task_id.clone())
        .ok_or_else(|| {
            ToolError::invalid_input("task_id is required when no durable task is active")
        })
}

/// Run a read-only `git diff` variant under the shared protected-state guard:
/// pathspec exclusions, repo-config helper pins, and the scrubbed runner env.
async fn guarded_diff_output(
    context: &ToolContext,
    extra_args: &[&str],
) -> Result<String, ToolError> {
    let exclusions = super::git::guard_git_output_paths(context, &context.workspace, None).await?;
    let mut args = vec![
        "-c".to_string(),
        "core.quotepath=false".to_string(),
        "diff".to_string(),
        "--no-color".to_string(),
        "--no-ext-diff".to_string(),
        "--no-textconv".to_string(),
        "--submodule=short".to_string(),
    ];
    args.extend(extra_args.iter().map(|arg| (*arg).to_string()));
    if !exclusions.is_empty() {
        args.push("--".to_string());
        args.extend(exclusions);
    }
    let out = super::git::run_git_command(&context.workspace, &args).await?;
    if !out.status.success() {
        return Err(ToolError::execution_failed(format!(
            "git diff failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

async fn git_output(workspace: &Path, args: &[&str]) -> Result<String, ToolError> {
    let args_owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
    let cwd = workspace.to_path_buf();
    let out = tokio::task::spawn_blocking(move || {
        let arg_refs: Vec<&str> = args_owned.iter().map(String::as_str).collect();
        crate::dependencies::Git::output(&arg_refs, &cwd)
    })
    .await
    .map_err(|e| {
        // Surface the otherwise-discarded join error for debugging; the
        // returned ToolError (and thus user-facing behavior) is unchanged.
        tracing::debug!(error = %e, "git spawn_blocking task failed to join");
        ToolError::execution_failed(format!("git task panicked: {e}"))
    })?
    .map_err(|e| ToolError::execution_failed(format!("failed to run git: {e}")))?;
    if !out.status.success() {
        return Err(ToolError::execution_failed(format!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

fn classify_gate_failure(
    gate: &str,
    status: &str,
    timed_out: bool,
    stderr: &str,
    stdout: &str,
) -> String {
    if timed_out {
        return "timeout".to_string();
    }
    if status == "passed" {
        return "passed".to_string();
    }
    let haystack = format!("{stderr}\n{stdout}").to_ascii_lowercase();
    if haystack.contains("address already in use") || haystack.contains("port") {
        "environment_port_binding".to_string()
    } else if gate == "clippy" || haystack.contains("warning:") {
        "lint_failure".to_string()
    } else if gate == "test" || haystack.contains("test result: failed") {
        "test_failure".to_string()
    } else if haystack.contains("error: could not compile")
        || haystack.contains("compilation failed")
    {
        "compile_error".to_string()
    } else {
        "environment_or_tooling_failure".to_string()
    }
}

fn summarize(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= limit.saturating_sub(3) {
            out.push_str("...");
            return out;
        }
        if ch.is_control() && ch != '\n' && ch != '\t' {
            continue;
        }
        out.push(ch);
    }
    if out.trim().is_empty() {
        "(no output)".to_string()
    } else {
        out
    }
}

fn sanitize_filename(input: &str) -> String {
    let mut out = String::new();
    for ch in input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "artifact".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::spec::ToolSpec;

    #[cfg(unix)]
    #[tokio::test]
    async fn forkguard_gate_without_active_task_keeps_both_streams_recoverable() {
        let workspace = tempfile::tempdir().expect("workspace");
        let mut context = ToolContext::new(workspace.path().to_path_buf());
        context.auto_approve = true;
        assert!(context.runtime.active_task_id.is_none());
        let result = TasksTool::new("tasks")
            .execute(
                json!({
                    "action": "gate_run", "gate": "custom", "timeout_ms": 5_000,
                    "command": "printf GATE_STDOUT_SENTINEL; printf GATE_STDERR_SENTINEL >&2"
                }),
                &context,
            )
            .await
            .expect("real gate DTO");
        let payload: Value = serde_json::from_str(&result.content).expect("gate payload");
        assert!(payload["gate"]["log_path"].is_null());
        assert_eq!(payload["gate"]["summary"], "GATE_STDERR_SENTINEL");
        assert_eq!(payload["stdout_summary"], "GATE_STDOUT_SENTINEL");
        let view = crate::core::engine::compact_tool_result_for_route(
            crate::config::ApiProvider::Deepseek,
            "deepseek-v3.2-128k",
            None,
            "tasks",
            &result,
        );
        assert!(
            view.contains("GATE_STDOUT_SENTINEL") && view.contains("GATE_STDERR_SENTINEL"),
            "no active task/log must not silently lose stdout: {view}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn forkguard_taskless_gate_recovery_names_returned_summaries() {
        let _workshop = crate::tools::large_output_router::active_workshop_test_guard();
        let workspace = tempfile::tempdir().expect("workspace");
        let mut context = ToolContext::new(workspace.path().to_path_buf());
        context.auto_approve = true;
        assert!(context.runtime.active_task_id.is_none());
        let result = TasksTool::new("tasks")
            .execute(
                json!({
                    "action": "gate_run", "gate": "custom", "timeout_ms": 5_000,
                    "command": "printf '%12000s' '' | tr ' ' X; printf '%12000s' '' | tr ' ' Y >&2"
                }),
                &context,
            )
            .await
            .expect("real long-stream gate DTO");
        let payload: Value = serde_json::from_str(&result.content).expect("gate payload");
        assert_eq!(payload["gate"]["exit_code"], 0);
        assert!(payload["gate"]["log_path"].is_null());
        for (field, character) in [("stdout_summary", 'X'), ("stderr_summary", 'Y')] {
            let summary = payload[field].as_str().expect("stream summary");
            assert_eq!(summary.chars().count(), MAX_SUMMARY_CHARS);
            assert!(summary.starts_with(&character.to_string().repeat(800)));
            assert!(!summary.contains(&character.to_string().repeat(901)));
        }
        // Model the metadata attached after engine preservation. This tests
        // the rendered contract, not storage/retrieval or a full command log.
        let result = result.with_metadata(json!({
            "artifact_id": "art_taskless_gate", "artifact_path": "/saved-gate-dto.txt"
        }));
        let view = crate::core::engine::compact_tool_result_for_route(
            crate::config::ApiProvider::Deepseek,
            "deepseek-v3.2-128k",
            None,
            "tasks",
            &result,
        );
        assert!(
            view.contains("producer-capped at 900 characters each"),
            "{view}"
        );
        assert!(
            view.contains("not discarded command-stream tails"),
            "{view}"
        );
        assert!(
            view.contains("complete returned tool result at /saved-gate-dto.txt"),
            "{view}"
        );
        assert!(!view.contains("full output at"), "{view}");
        assert!(
            view.contains("tool_search") && view.contains("narrower rerun"),
            "{view}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gate_timeout_kills_the_child_instead_of_orphaning_it() {
        // The gate used to run under `timeout(cmd.output())` + kill_on_drop:
        // the kill targeted the direct child only, so a command the shell
        // had forked (`... & sleep 60`) outlived the gate's whole lifecycle
        // and kept leaking past every retry. The gate now runs on the shared
        // bounded runner, whose timeout SIGKILLs the child's process group.
        // Pin that a forked grandchild dies with it, not just the shell.
        let tmp = tempfile::tempdir().expect("tempdir");
        let child_pid_file = tmp.path().join("gate.pid");
        let grandchild_pid_file = tmp.path().join("gate-grandchild.pid");
        let command = format!(
            "echo $$ > {}; sleep 60 & echo $! > {}; sleep 60",
            child_pid_file.display(),
            grandchild_pid_file.display(),
        );
        let mut cmd = build_gate_command(&command, tmp.path());
        let started = std::time::Instant::now();
        // 5s, not human-scale-tight: `build_gate_command` runs a login
        // shell that sources the profile files, and a slow runner must not
        // flake the spawn before `echo $$` lands.
        let outcome = crate::tools::process::run_bounded_child_observed(
            &mut cmd,
            None,
            std::time::Duration::from_secs(5),
            "gate",
        )
        .await
        .expect("observed run");
        assert!(outcome.timed_out, "sleep 60 must hit the gate deadline");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(15),
            "the gate call must return at the deadline, not at the child's sleep"
        );

        let child: libc::pid_t = std::fs::read_to_string(&child_pid_file)
            .expect("gate child pid")
            .trim()
            .parse()
            .expect("pid integer");
        let grandchild: libc::pid_t = std::fs::read_to_string(&grandchild_pid_file)
            .expect("grandchild pid")
            .trim()
            .parse()
            .expect("pid integer");
        let gone = |pid: libc::pid_t, what: &str| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            loop {
                // kill(pid, 0) stays 0 for a zombie, so this only passes
                // once the kill was sent AND the process was reaped — a
                // group-killed orphan is reparented to init when its parent
                // dies first, so allow a short reaping race.
                if unsafe { libc::kill(pid, 0) } != 0 {
                    return;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "{what} {pid} still alive after the timeout kill"
                );
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        gone(child, "gate child");
        gone(grandchild, "gate grandchild");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gate_command_not_found_is_not_a_spawn_error() {
        // The gate shell is a hardcoded /bin/sh -lc, so on a healthy Unix
        // host the runner always spawns and a bogus command surfaces as
        // the shell's exit 127. That must stay structured evidence with no
        // fabricated `spawn_error` (the classifier reads that field as an
        // environment failure): record the 127 instead.
        let tmp = tempfile::tempdir().expect("tempdir");
        let gate = TasksTool::new("tasks");
        let context = ToolContext::new(tmp.path().to_path_buf());
        let result = gate
            .execute(
                json!({
                    "action": "gate_run",
                    "gate": "test",
                    "command": "exec definitely-not-a-real-shell-binary",
                    "timeout_ms": 5000,
                }),
                &context,
            )
            .await
            .expect("gate evidence, not a raise");
        let meta = result.metadata.expect("gate metadata");
        assert!(!meta["spawn_error"].is_string(), "{meta}");
        assert_eq!(meta["exit_code"].as_i64(), Some(127), "{meta}");
        assert!(meta["timed_out"].as_bool() == Some(false), "{meta}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn gate_timeout_records_no_exit_code() {
        // A timed-out gate is SIGKILLed: the child never reported an exit
        // code, and hook `exit_code` conditions must not match on a
        // fabricated one (`128+SIGKILL` doubles as the OOM-kill code). The
        // record carries `timed_out: true` as the timeout signal instead,
        // and the hook surface must read the absence as "no exit code".
        let tmp = tempfile::tempdir().expect("tempdir");
        let gate = TasksTool::new("tasks");
        let context = ToolContext::new(tmp.path().to_path_buf());
        let result = gate
            .execute(
                json!({
                    "action": "gate_run",
                    "gate": "test",
                    "command": "sleep 30",
                    "timeout_ms": 500,
                }),
                &context,
            )
            .await
            .expect("gate evidence, not a raise");
        let meta = result.metadata.as_ref().expect("gate metadata");
        assert!(meta["exit_code"].is_null(), "{meta}");
        assert_eq!(meta["timed_out"].as_bool(), Some(true), "{meta}");
    }

    #[test]
    fn create_mode_enum_advertises_operate_not_yolo() {
        let canonical = TasksTool::new("tasks").input_schema();
        assert_eq!(
            canonical["properties"]["mode"]["enum"],
            json!(["agent", "plan", "operate"])
        );
    }

    #[test]
    fn task_range_clamps_describe_the_type_error_boundary() {
        // Negative integers never reach the clamps (the u64 parser rejects
        // them as a type mismatch), so a blanket "clamped, not rejected"
        // would be false; each description must state the boundary instead.
        let schema = TasksTool::new("tasks").input_schema();
        let timeout = schema["properties"]["timeout_ms"]["description"]
            .as_str()
            .expect("timeout_ms description");
        assert!(timeout.contains("clamped into it"), "{timeout}");
        assert!(timeout.contains("rejected as a type error"), "{timeout}");
        assert!(!timeout.contains("clamped, not rejected"), "{timeout}");
        for field in ["attempt_index", "attempt_count"] {
            let description = schema["properties"][field]["description"]
                .as_str()
                .expect("attempt field description");
            assert!(
                description.contains("values below 1 are clamped to 1"),
                "{description}"
            );
            assert!(
                description.contains("rejected as a type error"),
                "{description}"
            );
            assert!(
                !description.contains("clamped, not rejected"),
                "{description}"
            );
        }
        let limit = schema["properties"]["limit"]["description"]
            .as_str()
            .expect("limit description");
        assert!(limit.contains("clamped into it"), "{limit}");
        assert!(limit.contains("rejected as a type error"), "{limit}");
        assert!(!limit.contains("clamped, not rejected"), "{limit}");
    }

    #[test]
    fn task_authority_copy_pins_the_reviewed_semantics() {
        // Each sentence below was corrected by a review round against the
        // execution path; pin the exact claims so a revert cannot slip back
        // into the schema silently.
        let schema = TasksTool::new("tasks").input_schema();
        let mode = schema["properties"]["mode"]["description"]
            .as_str()
            .expect("mode description");
        assert!(
            mode.contains("plan's read-only blocks are not lifted by auto_approve"),
            "{mode}"
        );
        assert!(
            mode.contains("armed ask-on-guardrail guardrails still prompt"),
            "the approval-skip parenthetical must carry the armed-guardrail exception: {mode}"
        );
        assert!(
            mode.contains("trust_mode's effects still apply in plan"),
            "the plan read-only lead-in must disclose trust_mode's in-plan effects: {mode}"
        );
        let allow_shell = schema["properties"]["allow_shell"]["description"]
            .as_str()
            .expect("allow_shell description");
        assert!(
            allow_shell
                .contains("omitting falls back to the configured durable-task allow-shell setting"),
            "{allow_shell}"
        );
        assert!(
            allow_shell.contains("which is false unless shell execution is enabled in config"),
            "{allow_shell}"
        );
        assert!(
            allow_shell.contains("honored subject to the mode"),
            "{allow_shell}"
        );
        assert!(
            allow_shell.contains("plan keeps shell disabled even when this is true"),
            "{allow_shell}"
        );
        let trust_mode = schema["properties"]["trust_mode"]["description"]
            .as_str()
            .expect("trust_mode description");
        assert!(
            trust_mode.contains("retried with full access instead of being denied"),
            "{trust_mode}"
        );
        let auto_approve = schema["properties"]["auto_approve"]["description"]
            .as_str()
            .expect("auto_approve description");
        assert!(auto_approve.contains("Defaults to false"), "{auto_approve}");
        assert!(
            auto_approve.contains(
                "no approval prompts — armed ask-on-guardrail guardrails still force a human approval",
            ),
            "the auto-approve absolute must carry the armed-guardrail exception: {auto_approve}"
        );
        assert!(
            !auto_approve.contains("no approval prompts)."),
            "the unscoped no-prompts absolute must not return: {auto_approve}"
        );
        let tool = TasksTool::new("tasks");
        let description = tool.description();
        assert!(
            description.contains(
                "When shell execution is enabled for the task (allow_shell on, non-plan mode), use task_shell_start",
            ),
            "the shell-tool pointer must be scoped to surfaces that register it: {description}"
        );
        assert!(
            !description.contains("Use task_shell_start for long-running shell work."),
            "the unconditional shell-tool pointer must not return: {description}"
        );
        let task_id = schema["properties"]["task_id"]["description"]
            .as_str()
            .expect("task_id description");
        assert!(
            task_id.contains("defaults to the active task (action=read/pr_attempt_*)"),
            "read and pr_attempt_* share the active-task default: {task_id}"
        );
        assert!(
            !task_id.contains("(action=read/cancel)"),
            "read must not be listed as requiring a task id: {task_id}"
        );
        let command = schema["properties"]["command"]["description"]
            .as_str()
            .expect("command description");
        assert!(command.contains("refused with BLOCKED"), "{command}");
    }

    #[test]
    fn gate_classifier_detects_timeout() {
        assert_eq!(
            classify_gate_failure("test", "timeout", true, "", ""),
            "timeout"
        );
    }

    #[test]
    fn canonical_schema_lists_all_actions_and_union_fields() {
        let schema = TasksTool::new("tasks").input_schema();
        let actions = schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum");
        for action in [
            "create",
            "list",
            "read",
            "cancel",
            "gate_run",
            "pr_attempt_record",
            "pr_attempt_list",
            "pr_attempt_read",
            "pr_attempt_preflight",
        ] {
            assert!(
                actions.iter().any(|value| value.as_str() == Some(action)),
                "canonical schema must offer action {action}"
            );
        }
        for field in [
            "prompt",
            "task_id",
            "gate",
            "command",
            "attempt_id",
            "limit",
        ] {
            assert!(
                schema["properties"][field].is_object(),
                "canonical schema must carry union field {field}"
            );
        }
        assert_eq!(schema["additionalProperties"], json!(false));
    }

    #[test]
    fn read_only_variant_only_offers_read_actions() {
        let tool = TasksTool::read_only("tasks");
        let schema = tool.input_schema();
        assert_eq!(
            schema["properties"]["action"]["enum"],
            json!(["list", "read", "pr_attempt_list", "pr_attempt_read"])
        );
        assert!(!schema["properties"]["prompt"].is_object());
        assert!(!schema["properties"]["gate"].is_object());
        // pr_attempt_read is a read action: its id field must be advertised
        // on the read-only surface too.
        assert!(schema["properties"]["attempt_id"].is_object());
        assert!(schema["properties"]["task_id"].is_object());
        assert_eq!(tool.approval_requirement(), ApprovalRequirement::Auto);
        assert!(tool.is_read_only());
        assert_eq!(tool.capabilities(), vec![ToolCapability::ReadOnly]);
    }

    #[test]
    fn canonical_visibility_and_per_action_approval() {
        let canonical = TasksTool::new("tasks");
        assert!(canonical.model_visible());
        assert_eq!(
            canonical.approval_requirement_for(&json!({"action": "list"})),
            ApprovalRequirement::Auto
        );
        assert_eq!(
            canonical.approval_requirement_for(&json!({"action": "cancel"})),
            ApprovalRequirement::Required
        );
        assert_eq!(
            canonical.approval_requirement_for(&json!({"action": "gate_run"})),
            ApprovalRequirement::Required
        );
        assert!(canonical.is_read_only_for(&json!({"action": "pr_attempt_read"})));
        assert!(!canonical.is_read_only_for(&json!({"action": "create"})));
    }

    #[test]
    fn canonical_rejects_unknown_or_missing_action() {
        let tool = TasksTool::new("tasks");
        let err = tool
            .resolve_action(&json!({}))
            .expect_err("missing action must fail");
        assert!(err.to_string().contains("missing `action`"));
        let err = tool
            .resolve_action(&json!({"action": "explode"}))
            .expect_err("unknown action must fail");
        assert!(err.to_string().contains("invalid action"));

        let read_only = TasksTool::read_only("tasks");
        let err = read_only
            .resolve_action(&json!({"action": "gate_run"}))
            .expect_err("read-only surface must reject exec actions");
        assert!(err.to_string().contains("invalid action"));
    }

    #[test]
    fn background_shell_schema_is_explicit() {
        let schema = TaskShellStartTool.input_schema();
        assert_eq!(schema["required"][0], "command");
        assert_eq!(schema["properties"]["timeout_ms"]["maximum"], 600000);

        let wait_schema = TaskShellWaitTool.input_schema();
        assert_eq!(wait_schema["required"][0], "task_id");
        assert!(wait_schema["properties"]["gate"].is_object());
    }

    #[test]
    fn task_shell_wait_keeps_its_documented_nonblocking_default() {
        assert_eq!(
            task_shell_wait_input(json!({"task_id": "shell_1"}))["wait"],
            false
        );
        assert_eq!(
            task_shell_wait_input(json!({"task_id": "shell_1", "wait": true}))["wait"],
            true
        );
        assert_eq!(
            task_shell_wait_input(json!({"task_id": "shell_1", "block": true}))["block"],
            true
        );
        assert_eq!(
            task_shell_wait_input(json!({"task_id": "shell_1", "wait": null}))["wait"],
            false
        );
        assert_eq!(
            task_shell_wait_input(json!({"task_id": "shell_1", "block": null}))["wait"],
            false
        );
    }

    #[tokio::test]
    async fn task_shell_wait_null_is_a_nonblocking_snapshot() {
        let workspace = tempfile::tempdir().expect("workspace");
        let context = ToolContext::new(workspace.path());
        let started = TaskShellStartTool
            .execute(json!({"command": "sleep 2", "timeout_ms": 5_000}), &context)
            .await
            .expect("start background shell");
        let task_id = started
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("task_id"))
            .and_then(Value::as_str)
            .expect("task id")
            .to_string();

        let before = std::time::Instant::now();
        let snapshot = TaskShellWaitTool
            .execute(
                json!({"task_id": task_id, "wait": null, "timeout_ms": 5_000}),
                &context,
            )
            .await
            .expect("poll background shell");
        assert!(
            before.elapsed() < std::time::Duration::from_secs(1),
            "task_shell_wait wait:null must preserve the nonblocking default"
        );
        assert_eq!(
            snapshot
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("status"))
                .and_then(Value::as_str),
            Some("Running")
        );

        BashTool::alias("exec_shell_cancel", "cancel")
            .execute(json!({"task_id": task_id}), &context)
            .await
            .expect("cancel background shell");
    }

    #[test]
    fn gate_command_uses_login_shell_invocation() {
        let (program, args) = build_gate_command_parts("echo hello");
        assert_eq!(program, "/bin/sh");
        assert_eq!(args, vec!["-lc".to_string(), "echo hello".to_string()]);
    }
}
