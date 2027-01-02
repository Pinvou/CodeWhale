//! Model-visible automation tools over `AutomationManager`.
//!
//! Unified surface (piagent phase B): the model sees one tool, `automation`,
//! with an `action` parameter routing to the per-action logic. The legacy
//! `automation_*` execution aliases were removed in v0.9.3.

use std::path::PathBuf;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::automation_manager::{
    AUTOMATION_WATCHER_NO_REPORT_SENTINEL, AutomationDeliveryMode, AutomationStatus,
    CreateAutomationRequest, UpdateAutomationRequest, run_now_shared,
};
use crate::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    optional_str, optional_u64, required_str,
};

/// Read-only actions — these are the only ones the Plan-mode surface exposes.
const READ_ACTIONS: &[&str] = &["list", "read"];
const ALL_ACTIONS: &[&str] = &[
    "create", "list", "read", "update", "pause", "resume", "delete", "run",
];

/// Unified automation tool.
///
/// One struct, one input schema per surface: the canonical `automation`
/// tool (all actions, or the read-only subset via [`AutomationTool::read_only`]).
pub struct AutomationTool {
    name: &'static str,
    read_only: bool,
}

impl AutomationTool {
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
                "automation: missing `action` (one of: {})",
                self.allowed_actions().join(", ")
            ))
        })?;
        if self.allowed_actions().contains(&action) {
            Ok(action)
        } else {
            Err(ToolError::invalid_input(format!(
                "automation: invalid action `{action}` (one of: {})",
                self.allowed_actions().join(", ")
            )))
        }
    }

    fn action_is_read(action: &str) -> bool {
        READ_ACTIONS.contains(&action)
    }
}

#[async_trait]
impl ToolSpec for AutomationTool {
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
            "Inspect durable scheduled automations. Actions: \"list\" (status, next run, last run) and \"read\" (one automation plus recent run records)."
        } else {
            "Manage durable scheduled automations. Actions: \"create\" (approval; schedules support ONCE, HOURLY, WEEKLY, and 5-field CRON forms; watcher mode uses EXACT NOTHING_TO_REPORT for no-change checks), \"list\", \"read\", \"update\" (approval), \"pause\" (approval), \"resume\" (approval), \"delete\" (approval), \"run\" (approval)."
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
                "name".to_string(),
                json!({ "type": "string", "description": "Automation name (action=create/update)." }),
            );
            properties.insert(
                "prompt".to_string(),
                json!({ "type": "string", "description": "Prompt for scheduled runs (action=create/update)." }),
            );
            properties.insert(
                "rrule".to_string(),
                json!({
                    "type": "string",
                    "description": "Supported: FREQ=ONCE;AT=2026-08-03T14:30 (local time or RFC3339), FREQ=HOURLY;INTERVAL=N[;BYDAY=MO,TU][;BYHOUR=9][;BYMINUTE=30], FREQ=WEEKLY;BYDAY=MO;BYHOUR=9;BYMINUTE=30, or FREQ=CRON;EXPR=*/17 * * * *. Cron uses standard 5-field local time. For HOURLY, BYHOUR/BYMINUTE choose the initial local wall-clock anchor and INTERVAL advances from that anchor; BYHOUR is not a daily-only filter. Anchored wall times skip nonexistent clock times and use the first occurrence of ambiguous clock times. (action=create/update)"
                }),
            );
            properties.insert(
                "cwds".to_string(),
                json!({ "type": "array", "items": { "type": "string" }, "description": "Working directories for scheduled runs (action=create/update)." }),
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
                json!({ "type": "string", "description": "Model id for scheduled runs (action=create/update)." }),
            );
            properties.insert(
                "mode".to_string(),
                json!({ "type": "string", "description": "Task mode for scheduled runs. Defaults to agent when omitted. (action=create/update)" }),
            );
            properties.insert(
                "allow_shell".to_string(),
                json!({ "type": "boolean", "default": false, "description": "(action=create/update)" }),
            );
            properties.insert(
                "trust_mode".to_string(),
                json!({ "type": "boolean", "default": false, "description": "(action=create/update)" }),
            );
            properties.insert(
                "auto_approve".to_string(),
                json!({ "type": "boolean", "default": false, "description": "(action=create/update)" }),
            );
            properties.insert(
                "delivery_mode".to_string(),
                json!({
                    "type": "string",
                    "enum": ["task", "watcher"],
                    "default": "task",
                    "description": format!("Delivery mode for scheduled checks. \"task\" creates a normal durable background run. \"watcher\" is for condition-shaped prompts; when there is no change, return EXACTLY {AUTOMATION_WATCHER_NO_REPORT_SENTINEL}. (action=create/update)")
                }),
            );
            properties.insert(
                "paused".to_string(),
                json!({ "type": "boolean", "default": false, "description": "Create the automation paused (action=create)." }),
            );
            properties.insert(
                "status".to_string(),
                json!({ "type": "string", "enum": ["active", "paused"], "description": "(action=update)" }),
            );
        }
        properties.insert(
            "automation_id".to_string(),
            json!({ "type": "string", "description": "Target automation id (action=read/update/pause/resume/delete/run)." }),
        );
        properties.insert(
            "limit".to_string(),
            json!({ "type": "integer", "minimum": 1, "maximum": 100, "default": 50, "description": "(action=list)" }),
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
            // `run` executes a stored automation now; the other mutating
            // actions schedule one to execute later, with its own prompt, cwd,
            // and task mode. Declaring only `RequiresApproval` described the
            // *approval* consequence and hid the *execution* one, which left
            // every capability-derived policy — including the child execution
            // envelope — unable to see that this family spawns agent runs.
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
            Ok(action) if Self::action_is_read(action) => ApprovalRequirement::Auto,
            _ => ApprovalRequirement::Required,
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
            "update" => self.execute_update(&input, context).await,
            "pause" => self.execute_simple(context, &input, "pause").await,
            "resume" => self.execute_simple(context, &input, "resume").await,
            "delete" => self.execute_simple(context, &input, "delete").await,
            "run" => self.execute_run(&input, context).await,
            action => Err(ToolError::invalid_input(format!(
                "automation: invalid action `{action}`"
            ))),
        }
    }
}

impl AutomationTool {
    async fn execute_create(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .automations
            .as_ref()
            .ok_or_else(|| ToolError::not_available("AutomationManager is not attached"))?;
        let manager = manager.lock().await;
        let cwds: Vec<PathBuf> = string_array(input, "cwds")?
            .into_iter()
            .map(PathBuf::from)
            .map(|cwd| crate::utils::absolute_workspace_path(&cwd, &context.workspace))
            .collect();
        let trust_mode = optional_bool_value(input, "trust_mode");
        if context.protected_subagent_transcripts().is_some()
            && cwds.iter().any(|cwd| {
                crate::utils::workspace_conflicts_with_protected_state(cwd, &context.workspace)
            })
        {
            return Err(ToolError::permission_denied(
                "automation cwd cannot be an ancestor of or inside the protected state namespace of the current workspace while protected sub-agent state is active",
            ));
        }
        if context.protected_subagent_transcripts().is_some() && trust_mode == Some(true) {
            let session_workspace =
                crate::sandbox::read_guard::canonicalize_for_check(&context.workspace);
            let trusted_cwds_match = !cwds.is_empty()
                && cwds.iter().all(|cwd| {
                    crate::sandbox::read_guard::canonicalize_for_check(cwd) == session_workspace
                });
            if !trusted_cwds_match {
                return Err(ToolError::permission_denied(
                    "a trusted automation cwd must match the current workspace while protected sub-agent state is active",
                ));
            }
        }
        let req = CreateAutomationRequest {
            name: required_str(input, "name")?.to_string(),
            prompt: required_str(input, "prompt")?.to_string(),
            rrule: required_str(input, "rrule")?.to_string(),
            cwds,
            model: optional_str(input, "model")?.map(ToString::to_string),
            model_provider: optional_str(input, "model_provider")?.map(ToString::to_string),
            model_provider_id: optional_str(input, "model_provider_id")?.map(ToString::to_string),
            mode: optional_str(input, "mode")?.map(ToString::to_string),
            allow_shell: optional_bool_value(input, "allow_shell"),
            trust_mode,
            auto_approve: optional_bool_value(input, "auto_approve"),
            delivery_mode: optional_delivery_mode(input)?,
            status: Some(
                if input
                    .get("paused")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    AutomationStatus::Paused
                } else {
                    AutomationStatus::Active
                },
            ),
        };
        let automation = manager
            .create_automation(req)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        ToolResult::json(&automation).map_err(|e| ToolError::execution_failed(e.to_string()))
    }

    async fn execute_list(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .automations
            .as_ref()
            .ok_or_else(|| ToolError::not_available("AutomationManager is not attached"))?;
        let manager = manager.lock().await;
        let mut automations = manager
            .list_automations()
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        automations.truncate(optional_u64(input, "limit", 50)?.clamp(1, 100) as usize);
        ToolResult::json(&automations).map_err(|e| ToolError::execution_failed(e.to_string()))
    }

    async fn execute_read(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .automations
            .as_ref()
            .ok_or_else(|| ToolError::not_available("AutomationManager is not attached"))?;
        let manager = manager.lock().await;
        let id = required_str(input, "automation_id")?;
        let automation = manager
            .get_automation(id)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        let runs = manager
            .list_runs(id, Some(20))
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        ToolResult::json(&json!({ "automation": automation, "recent_runs": runs }))
            .map_err(|e| ToolError::execution_failed(e.to_string()))
    }

    async fn execute_update(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .automations
            .as_ref()
            .ok_or_else(|| ToolError::not_available("AutomationManager is not attached"))?;
        let manager = manager.lock().await;
        let status = optional_str(input, "status")?
            .map(parse_automation_status)
            .transpose()?;
        let trust_mode = optional_bool_value(input, "trust_mode");
        let cwds_update: Option<Vec<PathBuf>> = if input.get("cwds").is_some() {
            let cwds: Vec<PathBuf> = string_array(input, "cwds")?
                .into_iter()
                .map(PathBuf::from)
                .map(|cwd| crate::utils::absolute_workspace_path(&cwd, &context.workspace))
                .collect();
            if context.protected_subagent_transcripts().is_some()
                && cwds.iter().any(|cwd| {
                    crate::utils::workspace_conflicts_with_protected_state(cwd, &context.workspace)
                })
            {
                return Err(ToolError::permission_denied(
                    "automation cwd cannot be an ancestor of or inside the protected state namespace of the current workspace while protected sub-agent state is active",
                ));
            }
            Some(cwds)
        } else {
            None
        };
        if context.protected_subagent_transcripts().is_some() {
            let automation_id = required_str(input, "automation_id")?;
            let existing = manager
                .get_automation(automation_id)
                .map_err(|e| ToolError::execution_failed(e.to_string()))?;
            // Effective trust after this update: a request that omits
            // `trust_mode` on an already-trusted automation stays trusted, so
            // its (possibly newly supplied) cwds must still be re-validated.
            let effective_trust = trust_mode.or(existing.trust_mode).unwrap_or(false);
            if effective_trust {
                let session_workspace =
                    crate::sandbox::read_guard::canonicalize_for_check(&context.workspace);
                let matches_session = |cwds: &[PathBuf]| {
                    !cwds.is_empty()
                        && cwds.iter().all(|cwd| {
                            crate::sandbox::read_guard::canonicalize_for_check(cwd)
                                == session_workspace
                        })
                };
                let effective_cwds = cwds_update.clone().unwrap_or_else(|| existing.cwds.clone());
                // Re-affirming trust_mode in this request still requires the
                // request itself to name session cwds; an update that omits
                // trust_mode must not be able to move an already-trusted
                // record to a foreign cwd unchecked.
                let toggled_trust = trust_mode == Some(true);
                let request_reaffirmed =
                    !toggled_trust || cwds_update.as_deref().is_some_and(matches_session);
                if !matches_session(&effective_cwds) || !request_reaffirmed {
                    return Err(ToolError::permission_denied(
                        "a trusted automation cwd must match the current workspace while protected sub-agent state is active",
                    ));
                }
            }
        }
        let req = UpdateAutomationRequest {
            name: optional_str(input, "name")?.map(ToString::to_string),
            prompt: optional_str(input, "prompt")?.map(ToString::to_string),
            rrule: optional_str(input, "rrule")?.map(ToString::to_string),
            cwds: cwds_update,
            model: optional_str(input, "model")?.map(ToString::to_string),
            model_provider: optional_str(input, "model_provider")?.map(ToString::to_string),
            model_provider_id: optional_str(input, "model_provider_id")?.map(ToString::to_string),
            mode: optional_str(input, "mode")?.map(ToString::to_string),
            allow_shell: optional_bool_value(input, "allow_shell"),
            trust_mode,
            auto_approve: optional_bool_value(input, "auto_approve"),
            delivery_mode: optional_delivery_mode(input)?,
            status,
        };
        let automation = manager
            .update_automation(required_str(input, "automation_id")?, req)
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        ToolResult::json(&automation).map_err(|e| ToolError::execution_failed(e.to_string()))
    }

    /// pause / resume / delete share the same shape: one id in, automation out.
    async fn execute_simple(
        &self,
        context: &ToolContext,
        input: &Value,
        action: &str,
    ) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .automations
            .as_ref()
            .ok_or_else(|| ToolError::not_available("AutomationManager is not attached"))?;
        let manager = manager.lock().await;
        let automation = match action {
            "pause" => manager.pause_automation(required_str(input, "automation_id")?),
            "resume" => manager.resume_automation(required_str(input, "automation_id")?),
            "delete" => manager.delete_automation(required_str(input, "automation_id")?),
            _ => unreachable!("execute_simple only routes pause/resume/delete"),
        }
        .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        ToolResult::json(&automation).map_err(|e| ToolError::execution_failed(e.to_string()))
    }

    async fn execute_run(
        &self,
        input: &Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        let manager = context
            .runtime
            .automations
            .as_ref()
            .ok_or_else(|| ToolError::not_available("AutomationManager is not attached"))?;
        let task_manager = context
            .runtime
            .task_manager
            .as_ref()
            .ok_or_else(|| ToolError::not_available("TaskManager is not attached"))?;
        // run_now_shared handles its own lock phases so the manager mutex is
        // never held across the task-manager await.
        let run = run_now_shared(manager, required_str(input, "automation_id")?, task_manager)
            .await
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        ToolResult::json(&run).map_err(|e| ToolError::execution_failed(e.to_string()))
    }
}

fn string_array(input: &Value, field: &str) -> Result<Vec<String>, ToolError> {
    Ok(input
        .get(field)
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .unwrap_or_default())
}

fn optional_bool_value(input: &Value, field: &str) -> Option<bool> {
    input.get(field).and_then(Value::as_bool)
}

/// Parse an `automation_update` status. #5123-class: unknown statuses used to
/// coerce to Active — the opposite of pause intent, and run-scheduling.
fn parse_automation_status(value: &str) -> Result<AutomationStatus, ToolError> {
    match value {
        "active" => Ok(AutomationStatus::Active),
        "paused" => Ok(AutomationStatus::Paused),
        other => Err(ToolError::invalid_input(format!(
            "unknown automation status '{other}'; expected 'active' or 'paused'"
        ))),
    }
}

fn optional_delivery_mode(input: &Value) -> Result<Option<AutomationDeliveryMode>, ToolError> {
    match optional_str(input, "delivery_mode")? {
        None => Ok(None),
        Some("task") => Ok(Some(AutomationDeliveryMode::Task)),
        Some("watcher") => Ok(Some(AutomationDeliveryMode::Watcher)),
        Some(other) => Err(ToolError::invalid_input(format!(
            "automation: invalid delivery_mode `{other}` (expected task or watcher)"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::spec::ToolSpec;

    #[test]
    fn update_status_rejects_unknown_values_instead_of_coercing_to_active() {
        assert!(matches!(
            parse_automation_status("active"),
            Ok(AutomationStatus::Active)
        ));
        assert!(matches!(
            parse_automation_status("paused"),
            Ok(AutomationStatus::Paused)
        ));
        for bad in ["pause", "disabled", "off", "stopped", ""] {
            let err = parse_automation_status(bad).expect_err("must not coerce");
            assert!(
                err.to_string().contains("expected 'active' or 'paused'"),
                "{err}"
            );
        }
    }

    #[test]
    fn canonical_schema_lists_all_actions_and_union_fields() {
        let schema = AutomationTool::new("automation").input_schema();
        let actions = schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum");
        for action in [
            "create", "list", "read", "update", "pause", "resume", "delete", "run",
        ] {
            assert!(
                actions.iter().any(|value| value.as_str() == Some(action)),
                "canonical schema must offer action {action}"
            );
        }
        for field in [
            "name",
            "prompt",
            "rrule",
            "model",
            "delivery_mode",
            "automation_id",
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
        let tool = AutomationTool::read_only("automation");
        let schema = tool.input_schema();
        let actions = schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum");
        assert_eq!(actions, &vec![json!("list"), json!("read")]);
        assert!(!schema["properties"]["rrule"].is_object());
        assert_eq!(tool.approval_requirement(), ApprovalRequirement::Auto);
        assert!(tool.is_read_only());
    }

    #[test]
    fn canonical_visibility_and_per_action_approval() {
        let canonical = AutomationTool::new("automation");
        assert!(canonical.model_visible());
        // Approval routing stays per action: read actions auto, writes required.
        assert_eq!(
            canonical.approval_requirement_for(&json!({"action": "list"})),
            ApprovalRequirement::Auto
        );
        assert_eq!(
            canonical.approval_requirement_for(&json!({"action": "delete"})),
            ApprovalRequirement::Required
        );
        assert!(canonical.is_read_only_for(&json!({"action": "read"})));
        assert!(!canonical.is_read_only_for(&json!({"action": "create"})));
    }

    #[test]
    fn canonical_rejects_unknown_or_missing_action() {
        let tool = AutomationTool::new("automation");
        let err = tool
            .resolve_action(&json!({}))
            .expect_err("missing action must fail");
        assert!(err.to_string().contains("missing `action`"));
        let err = tool
            .resolve_action(&json!({"action": "explode"}))
            .expect_err("unknown action must fail");
        assert!(err.to_string().contains("invalid action"));

        let read_only = AutomationTool::read_only("automation");
        let err = read_only
            .resolve_action(&json!({"action": "delete"}))
            .expect_err("read-only surface must reject write actions");
        assert!(err.to_string().contains("invalid action"));
    }

    #[tokio::test]
    async fn create_and_update_reject_protected_state_namespace_cwds() {
        use crate::automation_manager::AutomationManager;
        use crate::tools::spec::RuntimeToolServices;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let tmp = tempfile::tempdir().expect("tempdir");
        let workspace = tmp.path().join("repo");
        std::fs::create_dir_all(&workspace).expect("mkdir workspace");
        let manager = AutomationManager::open(tmp.path().join("automations")).expect("manager");
        let shared = Arc::new(Mutex::new(manager));
        let ctx = ToolContext::new(workspace.clone())
            .with_state_namespace("session-automation-guard")
            .with_default_protected_state()
            .with_runtime_services(RuntimeToolServices {
                automations: Some(shared),
                ..Default::default()
            });
        let tool = AutomationTool::new("automation");
        for cwd in [
            ".codewhale",
            ".deepseek",
            ".codewhale/state",
            ".deepseek/state",
            ".codewhale/state/subagent-transcripts",
        ] {
            let result = tool
                .execute(
                    json!({
                        "action": "create",
                        "name": "guard",
                        "prompt": "work",
                        "rrule": "FREQ=HOURLY;INTERVAL=1",
                        "cwds": [cwd]
                    }),
                    &ctx,
                )
                .await;
            assert!(
                result.is_err(),
                "automation create must reject protected namespace cwd `{cwd}`: {result:?}"
            );
        }

        let created = tool
            .execute(
                json!({
                    "action": "create",
                    "name": "guard-ok",
                    "prompt": "work",
                    "rrule": "FREQ=HOURLY;INTERVAL=1",
                    "cwds": ["."]
                }),
                &ctx,
            )
            .await
            .expect("ordinary cwd creates an automation");
        let payload: Value = serde_json::from_str(&created.content).expect("automation JSON");
        let automation_id = payload["id"].as_str().expect("automation id");
        let rejected = tool
            .execute(
                json!({
                    "action": "update",
                    "automation_id": automation_id,
                    "cwds": [".codewhale/state"]
                }),
                &ctx,
            )
            .await;
        assert!(
            rejected.is_err(),
            "automation update must reject protected namespace cwds: {rejected:?}"
        );
    }

    #[tokio::test]
    async fn trusted_automation_cwd_must_match_the_session_workspace() {
        use crate::automation_manager::AutomationManager;
        use crate::tools::spec::RuntimeToolServices;
        use std::sync::Arc;
        use tokio::sync::Mutex;

        let tmp = tempfile::tempdir().expect("tempdir");
        let workspace = tmp.path().join("repo");
        let foreign = tmp.path().join("foreign");
        std::fs::create_dir_all(&workspace).expect("mkdir workspace");
        std::fs::create_dir_all(&foreign).expect("mkdir foreign");
        let manager = AutomationManager::open(tmp.path().join("automations")).expect("manager");
        let shared = Arc::new(Mutex::new(manager));
        let ctx = ToolContext::new(workspace.clone())
            .with_state_namespace("session-automation-trust")
            .with_default_protected_state()
            .with_runtime_services(RuntimeToolServices {
                automations: Some(shared),
                ..Default::default()
            });
        let tool = AutomationTool::new("automation");

        let foreign_create = tool
            .execute(
                json!({
                    "action": "create",
                    "name": "trusted-foreign",
                    "prompt": "work",
                    "rrule": "FREQ=HOURLY;INTERVAL=1",
                    "cwds": [foreign.to_string_lossy()],
                    "trust_mode": true
                }),
                &ctx,
            )
            .await;
        assert!(
            foreign_create.is_err(),
            "trusted automation must reject a foreign workspace: {foreign_create:?}"
        );

        let created = tool
            .execute(
                json!({
                    "action": "create",
                    "name": "trusted-ok",
                    "prompt": "work",
                    "rrule": "FREQ=HOURLY;INTERVAL=1",
                    "cwds": ["."],
                    "trust_mode": true
                }),
                &ctx,
            )
            .await
            .expect("trusted automation in the session workspace is admitted");
        let payload: Value = serde_json::from_str(&created.content).expect("automation JSON");
        let automation_id = payload["id"].as_str().expect("automation id");
        let toggled = tool
            .execute(
                json!({
                    "action": "update",
                    "automation_id": automation_id,
                    "trust_mode": true
                }),
                &ctx,
            )
            .await;
        assert!(
            toggled.is_err(),
            "enabling trust_mode without re-affirming session cwds must fail closed: {toggled:?}"
        );

        let empty_cwds = tool
            .execute(
                json!({
                    "action": "create",
                    "name": "trusted-no-cwds",
                    "prompt": "work",
                    "rrule": "FREQ=HOURLY;INTERVAL=1",
                    "cwds": [],
                    "trust_mode": true
                }),
                &ctx,
            )
            .await;
        assert!(
            empty_cwds.is_err(),
            "a trusted automation with empty cwds must be refused: {empty_cwds:?}"
        );

        let foreign_update = tool
            .execute(
                json!({
                    "action": "update",
                    "automation_id": automation_id,
                    "cwds": [foreign.to_string_lossy()]
                }),
                &ctx,
            )
            .await;
        assert!(
            foreign_update.is_err(),
            "moving an already-trusted automation to a foreign cwd must be refused: {foreign_update:?}"
        );
    }
}
