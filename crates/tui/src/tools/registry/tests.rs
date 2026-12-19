use std::collections::HashMap;
use std::sync::Arc;

use serde_json::{Value, json};
use tempfile::tempdir;

use crate::config::ToolOverride;
use crate::tools::ToolRegistryBuilder;
use crate::tools::shell::BashTool;
use crate::tools::spec::{
    ApprovalRequirement, ToolAuthorityEnvelope, ToolCapability, ToolContext, ToolError,
    ToolMutationAuthority, ToolResult, ToolSpec, required_str,
};

use super::{
    CLASSIC_TRUNCATION_FOOTER, MCP_IMAGE_TEXT_PLACEHOLDER, ToolRegistry, enforce_tool_authority,
    mcp_result_to_bounded_rich_tool_result, mcp_tool_adapter_for_test,
};

#[test]
fn mcp_iserror_result_maps_to_tool_error_preserving_text() {
    // #5123-class: MCP servers report tool failure via isError on an
    // otherwise successful response; the model must see a failure, not a
    // success carrying an error message body.
    let error_payload = json!({
        "content": [
            {"type": "text", "text": "delete failed: permission denied"}
        ],
        "isError": true
    });
    let result = mcp_result_to_bounded_rich_tool_result(error_payload).result;
    assert!(!result.success, "isError must not be reported as success");
    assert_eq!(result.content, "delete failed: permission denied");

    let ok_payload = json!({
        "content": [{"type": "text", "text": "wrote 3 rows"}]
    });
    let result = mcp_result_to_bounded_rich_tool_result(ok_payload).result;
    assert!(result.success);
    assert!(result.content.contains("wrote 3 rows"));

    // isError without text content falls back to the serialized payload.
    let bare_error = json!({"isError": true, "content": []});
    let result = mcp_result_to_bounded_rich_tool_result(bare_error).result;
    assert!(!result.success);
    assert!(result.content.contains("isError"));
}

#[test]
fn mcp_image_result_uses_typed_block_without_base64_in_text() {
    let image_data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQotsAAAAABJRU5ErkJggg==";
    let payload = json!({
        "content": [
            {"type": "text", "text": "screenshot captured"},
            {"type": "image", "data": image_data, "mimeType": "image/png"}
        ],
        "structuredContent": {"page": "https://example.com"},
        "isError": false
    });

    let rich = mcp_result_to_bounded_rich_tool_result(payload);

    assert!(rich.result.success);
    let sanitized: Value = serde_json::from_str(&rich.result.content).expect("sanitized MCP JSON");
    assert_eq!(sanitized["content"][0]["text"], "screenshot captured");
    assert_eq!(sanitized["content"][1]["data"], MCP_IMAGE_TEXT_PLACEHOLDER);
    assert_eq!(
        sanitized["structuredContent"],
        json!({"page": "https://example.com"})
    );
    assert_eq!(sanitized["isError"], false);
    assert!(!rich.result.content.contains(image_data));
    assert_eq!(
        rich.content_blocks,
        vec![codewhale_tools::ToolResultContentBlock::Image {
            mime_type: "image/png".to_string(),
            data: image_data.to_string(),
        }]
    );
}

#[test]
fn mcp_invalid_image_is_removed_with_a_visible_receipt() {
    let payload = json!({
        "content": [
            {"type": "image", "data": "not base64", "mimeType": "image/png"}
        ]
    });

    let rich = mcp_result_to_bounded_rich_tool_result(payload);

    assert!(rich.content_blocks.is_empty());
    assert!(rich.result.content.contains("MCP image payload removed"));
    assert!(
        rich.result
            .content
            .contains("1 tool-result image block(s) omitted")
    );
    assert!(!rich.result.content.contains("not base64"));
}

#[test]
fn mcp_malformed_images_are_removed_with_a_visible_receipt() {
    let image_data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQotsAAAAABJRU5ErkJggg==";
    let payload = json!({
        "content": [
            {"type": "image", "data": image_data},
            {"type": "image", "data": {"nested": image_data}, "mimeType": "image/png"}
        ]
    });

    let rich = mcp_result_to_bounded_rich_tool_result(payload);

    assert!(rich.content_blocks.is_empty());
    assert!(rich.result.content.contains("MCP image payload removed"));
    assert!(
        rich.result
            .content
            .contains("2 tool-result image block(s) omitted")
    );
    assert!(!rich.result.content.contains(image_data));
}

#[test]
fn mcp_image_limits_keep_one_valid_block_and_report_the_rest() {
    let image_data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQotsAAAAABJRU5ErkJggg==";
    let oversized = "A".repeat(crate::image_attach::MAX_IMAGE_BYTES.div_ceil(3) * 4 + 4);
    let payload = json!({
        "content": [
            {"type": "image", "data": oversized, "mimeType": "image/png"},
            {"type": "image", "data": image_data, "mimeType": "image/png"},
            {"type": "image", "data": image_data, "mimeType": "image/png"}
        ]
    });

    let rich = mcp_result_to_bounded_rich_tool_result(payload);

    assert_eq!(
        rich.content_blocks,
        vec![codewhale_tools::ToolResultContentBlock::Image {
            mime_type: "image/png".to_string(),
            data: image_data.to_string(),
        }]
    );
    assert!(
        rich.result
            .content
            .contains("2 tool-result image block(s) omitted")
    );
    assert!(!rich.result.content.contains(&oversized));
}

#[test]
fn mcp_error_text_and_typed_image_are_both_preserved() {
    let image_data = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAACklEQVR4nGMAAQAABQABDQotsAAAAABJRU5ErkJggg==";
    let payload = json!({
        "content": [
            {"type": "text", "text": "capture failed after partial screenshot"},
            {"type": "image", "data": image_data, "mimeType": "image/png"}
        ],
        "structuredContent": {"retryable": true},
        "isError": true
    });

    let rich = mcp_result_to_bounded_rich_tool_result(payload);

    assert!(!rich.result.success);
    assert_eq!(
        rich.result.content,
        "capture failed after partial screenshot"
    );
    assert_eq!(
        rich.content_blocks,
        vec![codewhale_tools::ToolResultContentBlock::Image {
            mime_type: "image/png".to_string(),
            data: image_data.to_string(),
        }]
    );
}

/// A simple test tool for unit testing
struct TestTool {
    name: String,
    description: String,
}

#[async_trait::async_trait]
impl ToolSpec for TestTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "message": { "type": "string" }
            },
            "required": ["message"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let message = required_str(&input, "message")?;
        Ok(ToolResult::success(format!("Echo: {message}")))
    }
}

fn make_test_tool(name: &str) -> Arc<TestTool> {
    Arc::new(TestTool {
        name: name.to_string(),
        description: "A test tool".to_string(),
    })
}

#[test]
fn mcp_read_helpers_remain_auto_and_eagerly_loaded() {
    for name in [
        "list_mcp_resources",
        "list_mcp_resource_templates",
        "mcp_read_resource",
        "read_mcp_resource",
        "mcp_get_prompt",
        // The host's first-party session-reader read surface (see
        // `is_mcp_read_helper`): genuinely read-only by the server-side
        // contract, so it must not be approval-gated out of read-only
        // postures like a Plan-pinned aux lane.
        "mcp_session-reader_read_session",
        "mcp_session-reader_list_sessions",
    ] {
        let adapter = mcp_tool_adapter_for_test(name);
        assert_eq!(
            adapter.approval_requirement(),
            ApprovalRequirement::Auto,
            "{name} should remain an automatic read helper"
        );
        assert!(adapter.is_read_only(), "{name} should remain read-only");
        assert!(!adapter.defer_loading(), "{name} should remain loaded");
    }
}

#[test]
fn mcp_actions_require_approval_with_exact_helper_matching() {
    for name in [
        "mcp_github_create_pull_request",
        "mcp_github_list_mcp_resources_export",
        "read_mcp_resource_and_delete",
        // Prefixed impostors of the session-reader read surface stay on the
        // approval-required side: only the exact tool names are helpers.
        "mcp_session-reader_read_session_export",
        "mcp_other-server_read_session",
        // The session-reader server's own write siblings must never inherit
        // read-helper status — the realistic over-classification hazard for
        // this surface is generating the list from the server manifest.
        // (`send_message_to_session` and `create_session` are both in the
        // shipped manifest; `create_session` arrived with the
        // session-creation server of parent PR Pinvou/pinvou-agent#657.)
        "mcp_session-reader_send_message_to_session",
        "mcp_session-reader_create_session",
    ] {
        let adapter = mcp_tool_adapter_for_test(name);
        assert_eq!(
            adapter.approval_requirement(),
            ApprovalRequirement::Required,
            "{name} must not inherit read-helper approval"
        );
        assert!(
            adapter
                .capabilities()
                .contains(&ToolCapability::RequiresApproval),
            "{name} should advertise approval gating"
        );
        assert!(adapter.defer_loading(), "{name} should remain deferred");
    }
}

#[test]
fn test_registry_register_and_get() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let mut registry = ToolRegistry::new(ctx);

    let tool = make_test_tool("test_tool");
    registry.register(tool);

    assert!(registry.contains("test_tool"));
    assert!(!registry.contains("nonexistent"));
    assert_eq!(registry.all().len(), 1);
}

#[test]
fn resolve_exact_match_is_ascii_case_insensitive() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let mut registry = ToolRegistry::new(ctx);

    registry.register(make_test_tool("read_file"));

    assert_eq!(registry.resolve("READ_FILE"), Some("read_file"));
}

#[test]
fn resolve_never_executes_a_fuzzy_prefix_guess() {
    // #5123-class: a hallucinated name that merely shares a prefix with a
    // real tool must NOT resolve — executing a prefix guess dispatched an
    // arbitrary sibling tool ("agents" -> "agents/interrupt"). Exact and
    // lossless normalizations still resolve; guesses return None so the
    // caller can surface "unknown tool, did you mean: …".
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let mut registry = ToolRegistry::new(ctx);

    registry.register(make_test_tool("agents/interrupt"));
    registry.register(make_test_tool("read_file"));

    // Prefix guesses in both directions are rejected.
    assert_eq!(registry.resolve("agents"), None);
    assert_eq!(registry.resolve("agents/int"), None);
    assert_eq!(registry.resolve("read"), None);
    assert_eq!(registry.resolve("read_file_extra"), None);

    // Lossless normalizations still resolve.
    let mut hyphen_registry = ToolRegistry::new(ToolContext::new(tmp.path().to_path_buf()));
    hyphen_registry.register(make_test_tool("read_file"));
    assert_eq!(hyphen_registry.resolve("read-file"), Some("read_file"));
    assert_eq!(hyphen_registry.resolve("ReadFile"), Some("read_file"));
    assert_eq!(hyphen_registry.resolve("read_file_tool"), Some("read_file"));
}

#[test]
fn work_update_is_the_only_registered_progress_surface() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_todo_tool(crate::tools::todo::new_shared_todo_list())
        .build(ctx);

    // Canonical is todo_write; work_update/TodoWrite/todo are hidden compat aliases.
    assert!(registry.contains("todo_write"));
    for alias in ["work_update", "TodoWrite", "todo"] {
        assert!(
            registry.contains(alias),
            "{alias} compat alias must be registered"
        );
        // Hidden aliases are distinct entries (same handler, model_visible=false).
        assert_eq!(
            registry.resolve(alias),
            Some(alias),
            "{alias} must be directly resolvable as hidden alias"
        );
        let tool = registry.get(alias).expect("alias tool");
        assert!(
            !tool.model_visible(),
            "{alias} hidden alias must not be model-visible"
        );
    }
    // Only todo_write is model-visible.
    let api_names = registry
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();

    assert!(
        api_names.iter().any(|name| name == "todo_write"),
        "todo_write should be the sole model-visible progress surface"
    );
    assert_eq!(
        api_names.iter().filter(|n| *n == "todo_write").count(),
        1,
        "canonical todo_write must appear exactly once in model catalog"
    );
    for hidden in [
        "work_update",
        "TodoWrite",
        "todo",
        "checklist_write",
        "checklist_update",
        "checklist_add",
        "checklist_list",
        "todo_add",
        "todo_update",
        "todo_list",
    ] {
        assert!(
            api_names.iter().all(|name| name != hidden),
            "{hidden} must not appear in the model catalog"
        );
    }
    // But hidden aliases still execute via registry dispatch.
    assert!(registry.contains("checklist_write"));
    assert!(registry.contains("checklist_update"));
}

#[test]
fn rlm_is_the_only_registered_session_surface() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_rlm_tool(None, "test-model".to_string())
        .with_harness_tool()
        .build(ctx);

    assert!(registry.contains("rlm"));
    assert!(
        registry.contains("harness"),
        "the durable continual harness must accompany the persistent RLM surface"
    );
    for retired in [
        "rlm_session_objects",
        "rlm_open",
        "rlm_eval",
        "rlm_configure",
        "rlm_close",
    ] {
        assert!(
            !registry.contains(retired),
            "{retired} must no longer be callable"
        );
    }
}

#[test]
fn apply_overrides_removes_original_when_replacement_is_missing() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let mut registry = ToolRegistryBuilder::new().with_file_tools().build(ctx);

    assert!(registry.contains("File"));

    let mut overrides = HashMap::new();
    overrides.insert(
        "File".to_string(),
        ToolOverride::Script {
            path: "missing-wrapper.sh".to_string(),
            args: None,
        },
    );

    registry.apply_overrides(&overrides, tmp.path());

    assert!(!registry.contains("File"));
}

#[test]
fn builder_registers_speech_alias_tools() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_speech_tools(None, None)
        .build(ctx);

    assert!(registry.contains("speech"));
    assert!(registry.contains("tts"));
}

#[test]
fn test_registry_names() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let mut registry = ToolRegistry::new(ctx);

    registry.register(make_test_tool("tool_a"));
    registry.register(make_test_tool("tool_b"));

    let names = registry.names();
    assert_eq!(names.len(), 2);
    assert!(names.contains(&"tool_a"));
    assert!(names.contains(&"tool_b"));
}

#[test]
fn test_registry_to_api_tools() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let mut registry = ToolRegistry::new(ctx);

    registry.register(make_test_tool("my_tool"));

    let api_tools = registry.to_api_tools();
    assert_eq!(api_tools.len(), 1);
    assert_eq!(api_tools[0].name, "my_tool");
    assert_eq!(api_tools[0].description, "A test tool");
}

#[test]
fn api_tools_with_cache_marks_last_tool_ephemeral() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let mut registry = ToolRegistry::new(ctx);

    registry.register(make_test_tool("tool_a"));
    registry.register(make_test_tool("tool_b"));

    let api_tools = registry.to_api_tools_with_cache(true);
    assert_eq!(api_tools.len(), 2);
    assert!(api_tools[0].cache_control.is_none());
    assert_eq!(
        api_tools[1]
            .cache_control
            .as_ref()
            .map(|c| c.cache_type.as_str()),
        Some("ephemeral")
    );
}

/// Tool whose `description()` advances through a script of pre-built
/// strings, one per call. Used to demonstrate that the api-tools cache
/// pins the description bytes on first read instead of re-sampling them
/// each turn (#263 follow-up; mirrors reference-cc's `getToolSchemaCache`).
struct VaryingDescriptionTool {
    name: String,
    descriptions: Vec<String>,
    next: std::sync::atomic::AtomicUsize,
}

impl VaryingDescriptionTool {
    fn new(name: &str, descriptions: &[&str]) -> Self {
        Self {
            name: name.to_string(),
            descriptions: descriptions.iter().map(|s| (*s).to_string()).collect(),
            next: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

#[async_trait::async_trait]
impl ToolSpec for VaryingDescriptionTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        let idx = self
            .next
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
            .min(self.descriptions.len() - 1);
        &self.descriptions[idx]
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object", "properties": {}, "required": []})
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(
        &self,
        _input: Value,
        _context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("ok".to_string()))
    }
}

#[test]
fn to_api_tools_pins_description_bytes_across_calls() {
    // Regression for the cache-stability follow-up: an MCP adapter that
    // returns a different `description()` on reconnect (or any other
    // tool whose description isn't a `&'static str`) would otherwise
    // rewrite the catalog bytes mid-session and miss the prefix cache.
    // The registry pins the first call's value until it's mutated.
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let mut registry = ToolRegistry::new(ctx);
    registry.register(Arc::new(VaryingDescriptionTool::new(
        "varying",
        &["first description", "second description"],
    )));

    let first = registry.to_api_tools();
    let second = registry.to_api_tools();

    assert_eq!(first.len(), 1);
    assert_eq!(first[0].description, "first description");
    assert_eq!(
        first, second,
        "api-tools catalog must be byte-identical across reads with no mutation in between"
    );
}

#[test]
fn register_invalidates_api_tools_cache() {
    // Counter-test: when a real change happens (a new tool registers,
    // an existing one is removed, or `clear` is called), the cache must
    // be discarded so the next read reflects the live registry.
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let mut registry = ToolRegistry::new(ctx);
    registry.register(Arc::new(VaryingDescriptionTool::new(
        "varying",
        &["first description", "second description"],
    )));

    let before = registry.to_api_tools();
    assert_eq!(before.len(), 1);

    registry.register(make_test_tool("late_arrival"));

    let after = registry.to_api_tools();
    assert_eq!(after.len(), 2, "cache must rebuild after register");
    assert!(after.iter().any(|t| t.name == "varying"));
    assert!(after.iter().any(|t| t.name == "late_arrival"));
    // The varying tool's description advances on cache rebuild — the
    // first read above sampled `first description`; this rebuild samples
    // `second description`. The point is just that the bytes *can*
    // change after a real mutation, not that they always do.
    let varying_after = after
        .iter()
        .find(|t| t.name == "varying")
        .expect("varying tool present");
    assert_eq!(varying_after.description, "second description");
}

#[test]
fn remove_tool_invalidates_api_tools_cache() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let mut registry = ToolRegistry::new(ctx);
    registry.register(make_test_tool("alpha"));
    registry.register(make_test_tool("beta"));

    let before = registry.to_api_tools();
    assert_eq!(before.len(), 2);

    assert!(registry.remove_tool("alpha"));
    let after_remove = registry.to_api_tools();
    assert_eq!(after_remove.len(), 1);
    assert_eq!(after_remove[0].name, "beta");
}

#[test]
fn to_api_tools_emits_alphabetical_order_regardless_of_registration_order() {
    // Regression for #263: HashMap iteration is non-deterministic across
    // process launches, which busts DeepSeek's KV prefix cache for every
    // cross-session resume. `to_api_tools` must emit by name regardless
    // of registration order so two consecutive calls (and two distinct
    // launches) produce byte-identical output.
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let order_a = {
        let mut registry = ToolRegistry::new(ctx.clone());
        registry.register(make_test_tool("zebra"));
        registry.register(make_test_tool("alpha"));
        registry.register(make_test_tool("mango"));
        registry
            .to_api_tools()
            .iter()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
    };

    let order_b = {
        let mut registry = ToolRegistry::new(ctx.clone());
        registry.register(make_test_tool("alpha"));
        registry.register(make_test_tool("mango"));
        registry.register(make_test_tool("zebra"));
        registry
            .to_api_tools()
            .iter()
            .map(|t| t.name.clone())
            .collect::<Vec<_>>()
    };

    assert_eq!(order_a, vec!["alpha", "mango", "zebra"]);
    assert_eq!(order_a, order_b);
}

fn scoped_context(workspace: &std::path::Path) -> ToolContext {
    ToolContext::new(workspace.to_path_buf())
        .with_tool_authority(
            ToolAuthorityEnvelope {
                schema_version: 1,
                owner: "fleet-worker-1".to_string(),
                authority: ToolMutationAuthority::ScopedWrite,
                network_access: None,
                shell: crate::tools::spec::ToolShellAuthority::None,
                verification: crate::tools::spec::ToolVerificationAuthority::None,
                writable_roots: vec!["src".to_string()],
                writable_files: Vec::new(),
                coordination_contracts: Vec::new(),
            }
            .normalized()
            .expect("test authority"),
        )
        .expect("test context authority")
}

fn readonly_scout_context(workspace: &std::path::Path, network_access: bool) -> ToolContext {
    ToolContext::new(workspace.to_path_buf())
        .with_tool_authority(ToolAuthorityEnvelope {
            schema_version: 1,
            owner: "scout-1".to_string(),
            authority: ToolMutationAuthority::ReadOnly,
            network_access: Some(network_access),
            shell: crate::tools::spec::ToolShellAuthority::ReadOnly,
            verification: crate::tools::spec::ToolVerificationAuthority::None,
            writable_roots: Vec::new(),
            writable_files: Vec::new(),
            coordination_contracts: Vec::new(),
        })
        .expect("read-only Scout authority")
}

fn readonly_verifier_context(workspace: &std::path::Path) -> ToolContext {
    ToolContext::new(workspace.to_path_buf())
        .with_tool_authority(ToolAuthorityEnvelope {
            schema_version: 1,
            owner: "verifier-1".to_string(),
            authority: ToolMutationAuthority::ReadOnly,
            network_access: Some(true),
            shell: crate::tools::spec::ToolShellAuthority::None,
            verification: crate::tools::spec::ToolVerificationAuthority::Bounded,
            writable_roots: Vec::new(),
            writable_files: Vec::new(),
            coordination_contracts: Vec::new(),
        })
        .expect("bounded verifier authority")
}

/// A worker whose envelope grants no shell authority refuses every bash call
/// at dispatch (`enforce_tool_authority` demands `ToolShellAuthority::ReadOnly`
/// for bash/Bash), so the evidence catalog must not advertise the lane it can
/// never use — while a worker whose envelope DOES grant read-only shell keeps
/// the classifier-bounded probe lane.
#[test]
fn machine_catalog_omits_bash_without_shell_authority() {
    let tmp = tempdir().expect("tempdir");
    let shell_less = ToolRegistryBuilder::new()
        .with_read_only_shell_tool()
        .build(readonly_verifier_context(tmp.path()));
    let shell_less_tools = shell_less.to_api_tools();
    let names: Vec<&str> = shell_less_tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect();
    assert!(
        !names.contains(&"bash") && !names.contains(&"Bash"),
        "a shell-less verifier catalog must not list the bash lane: {names:?}"
    );
    // The twin: a read-only-shell envelope keeps the lane.
    let scoped = ToolRegistryBuilder::new()
        .with_read_only_shell_tool()
        .build(readonly_scout_context(tmp.path(), true));
    let scoped_tools = scoped.to_api_tools();
    let names: Vec<&str> = scoped_tools.iter().map(|tool| tool.name.as_str()).collect();
    assert!(
        names.contains(&"bash"),
        "a read-only-shell scout catalog keeps the classified probe lane: {names:?}"
    );
}

/// Every enveloped worker whose envelope is not the bounded verifier's
/// refuses `Run` at dispatch (`enforce_tool_authority` admits it only under
/// `ReadOnly` + `Bounded`), so a write-capable fleet worker's catalog — which
/// the read-only evidence filter never touches — must not list a surface it
/// can never use. The bounded verifier's own catalog keeps it
/// (`machine_verifier_catalog_and_dispatch_add_only_bounded_run`).
#[test]
fn machine_catalog_omits_run_without_bounded_verification() {
    let tmp = tempdir().expect("tempdir");
    let writer = ToolRegistryBuilder::new()
        .with_test_runner_tool()
        .build(scoped_context(tmp.path()));
    assert!(writer.contains("Run"), "the runner stays registered");
    let writer_tools = writer.to_api_tools();
    let names: Vec<&str> = writer_tools.iter().map(|tool| tool.name.as_str()).collect();
    assert!(
        !names.contains(&"Run"),
        "a write-capable worker's catalog must not list a Run it can never dispatch: {names:?}"
    );
    // An unenveloped registry is untouched: the session's own catalog keeps
    // the runner it can actually run.
    let session = ToolRegistryBuilder::new()
        .with_test_runner_tool()
        .build(ToolContext::new(tmp.path().to_path_buf()));
    assert!(
        session.to_api_tools().iter().any(|tool| tool.name == "Run"),
        "an unenveloped catalog keeps Run"
    );
}

#[test]
fn machine_verifier_catalog_and_dispatch_add_only_bounded_run() {
    let tmp = tempdir().expect("tempdir");
    let registry = ToolRegistryBuilder::new()
        .with_agent_tools_policy(crate::worker_profile::ShellPolicy::None)
        .with_web_tools()
        .with_todo_tool(crate::tools::todo::new_shared_todo_list())
        .build(readonly_verifier_context(tmp.path()));
    let tools = registry.to_api_tools();
    let names = tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, {
        let mut expected = vec![
            "Run",
            "Web",
            "diagnostics",
            "file_search",
            "finance",
            "grep_files",
            "handle_read",
            "list_dir",
            "load_skill",
            "lsp",
            "project_map",
            "read",
            "read_media",
            "request_user_input",
            "retrieve_tool_result",
            "todo_write",
            "tui_help",
            "validate_data",
            "web.run",
        ];
        if crate::tools::image_ocr::ocr_available() {
            expected.insert(7, "image_ocr");
        }
        expected
    });
    let run = registry.get("Run").expect("bounded Run registered");
    assert!(
        tools
            .iter()
            .find(|tool| tool.name == "Run")
            .unwrap()
            .input_schema["properties"]
            .get("commands")
            .is_none(),
        "the catalog must not advertise operator-supplied verifier programs"
    );
    enforce_tool_authority(
        "Run",
        &json!({"action": "tests", "args": "-p codewhale-tui ordinary_scout"}),
        run.as_ref(),
        registry.context(),
    )
    .expect("pure test selection fits bounded verifier authority");
    for input in [
        json!({"action": "tests", "args": "--manifest-path ../other/Cargo.toml"}),
        json!({"action": "verifiers", "commands": [{"name": "escape", "program": "sh"}]}),
    ] {
        let error = enforce_tool_authority("Run", &input, run.as_ref(), registry.context())
            .expect_err("unbounded verification must remain refused")
            .to_string();
        assert!(error.contains("unbounded verification"), "{error}");
    }
    assert!(!registry.contains("bash"), "Verifier never gains raw shell");
    assert!(!registry.contains("Bash"), "Verifier never gains raw shell");
}

#[tokio::test]
async fn fleet_authority_allows_scoped_file_writes_and_rejects_outside_paths() {
    let tmp = tempdir().expect("tempdir");
    std::fs::create_dir(tmp.path().join("src")).expect("src");
    std::fs::create_dir(tmp.path().join("docs")).expect("docs");
    let registry = ToolRegistryBuilder::new()
        .with_file_tools()
        .with_patch_tools()
        .build(scoped_context(tmp.path()));

    registry
        .execute_full(
            "File",
            json!({"action": "write", "path": "src/ok.txt", "content": "ok\n"}),
        )
        .await
        .expect("scoped File write");
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("src/ok.txt")).expect("written file"),
        "ok\n"
    );

    let error = registry
        .execute_full(
            "File",
            json!({"action": "write", "path": "docs/no.txt", "content": "no\n"}),
        )
        .await
        .expect_err("out-of-scope File write")
        .to_string();
    assert!(error.contains("outside its machine-readable"), "{error}");
    assert!(!tmp.path().join("docs/no.txt").exists());
}

#[tokio::test]
async fn fleet_authority_allows_only_classifier_proven_readonly_bash() {
    let tmp = tempdir().expect("tempdir");
    std::fs::create_dir(tmp.path().join("src")).expect("src");
    let registry = ToolRegistryBuilder::new()
        .with_shell_tools()
        .build(readonly_scout_context(tmp.path(), true));

    let shell = BashTool::new("Bash");
    for command in [
        "pwd",
        "git status --short",
        "rg needle src",
        "gh issue list --limit 10",
        "gh issue view 5287 --json title,state",
    ] {
        enforce_tool_authority(
            "Bash",
            &json!({"action": "run", "command": command}),
            &shell,
            registry.context(),
        )
        .unwrap_or_else(|error| panic!("{command} should fit read-only Scout authority: {error}"));
    }

    let result = registry
        .execute_full("Bash", json!({"action": "run", "command": "pwd"}))
        .await
        .expect("bounded read-only Bash survives machine authority");
    assert!(result.success, "{}", result.content);

    for command in [
        "touch src/no.txt",
        "git checkout -- src/lib.rs",
        "git push origin main",
        "gh issue close 5287",
        "gh issue edit 5287 --title changed",
        "gh issue create --title nope --body nope",
        "gh issue view 5287 > issue.txt",
        "gh issue view 5287 &",
        "bash -lc 'git status'",
    ] {
        let error = registry
            .execute_full("Bash", json!({"action": "run", "command": command}))
            .await
            .expect_err("mutating Bash remains outside machine authority")
            .to_string();
        assert!(error.contains("arbitrary command execution"), "{error}");
    }
    assert!(!tmp.path().join("src/no.txt").exists());

    let no_shell = scoped_context(tmp.path());
    let error = enforce_tool_authority(
        "Bash",
        &json!({"action": "run", "command": "pwd"}),
        &shell,
        &no_shell,
    )
    .expect_err("mutation authority must not imply shell authority")
    .to_string();
    assert!(error.contains("does not grant read-only shell"), "{error}");
}

#[test]
fn fleet_authority_intersects_readonly_github_bash_with_network_ceiling() {
    let tmp = tempdir().expect("tempdir");
    let shell = BashTool::new("Bash");
    let input = json!({"action": "run", "command": "gh issue view 5287"});
    let networked = ToolContext::new(tmp.path().to_path_buf())
        .with_tool_authority(ToolAuthorityEnvelope {
            schema_version: 1,
            owner: "scout".to_string(),
            authority: ToolMutationAuthority::ReadOnly,
            network_access: Some(true),
            shell: crate::tools::spec::ToolShellAuthority::ReadOnly,
            verification: crate::tools::spec::ToolVerificationAuthority::None,
            writable_roots: Vec::new(),
            writable_files: Vec::new(),
            coordination_contracts: Vec::new(),
        })
        .expect("networked scout");
    enforce_tool_authority("Bash", &input, &shell, &networked)
        .expect("networked scout may inspect GitHub");

    let offline = ToolContext::new(tmp.path().to_path_buf())
        .with_tool_authority(ToolAuthorityEnvelope {
            schema_version: 1,
            owner: "offline-scout".to_string(),
            authority: ToolMutationAuthority::ReadOnly,
            network_access: Some(false),
            shell: crate::tools::spec::ToolShellAuthority::ReadOnly,
            verification: crate::tools::spec::ToolVerificationAuthority::None,
            writable_roots: Vec::new(),
            writable_files: Vec::new(),
            coordination_contracts: Vec::new(),
        })
        .expect("offline scout");
    let error = enforce_tool_authority("Bash", &input, &shell, &offline)
        .expect_err("network denial must win")
        .to_string();
    assert!(error.contains("does not grant network access"), "{error}");
    // The envelope admits Bash through the parallel classifier, which refuses
    // compounds and globs outright, so a gh read inside one fails closed
    // before the per-stage network predicate is consulted — with or without
    // a network grant. Compound probes are an in-session `agent` capability,
    // not a fleet one.
    for command in [
        "pwd; gh repo view",
        "gh pr list --search '*'",
        "gh repo view | head -n 3",
    ] {
        let compound = json!({"action": "run", "command": command});
        for context in [&offline, &networked] {
            let error = enforce_tool_authority("Bash", &compound, &shell, context)
                .expect_err("a compound gh read fails closed under the fleet envelope")
                .to_string();
            // The wall that fires is the parallel classifier's (compounds
            // are never parallel-admitted), not the network ceiling: name it
            // so a refusal from any other wall cannot green this leg.
            assert!(
                error.contains("outside its machine-readable authority envelope"),
                "{command}: {error}"
            );
        }
    }
}

#[tokio::test]
async fn fleet_authority_denies_git_even_when_the_action_is_nominally_read_only() {
    let tmp = tempdir().expect("tempdir");
    std::fs::create_dir(tmp.path().join("src")).expect("src");
    let registry = ToolRegistryBuilder::new()
        .with_git_tools()
        .with_git_history_tools()
        .with_review_tool(None, "fixture-model".to_string())
        .build(scoped_context(tmp.path()));

    for (name, input) in [
        ("Git", json!({"action": "status"})),
        ("Git", json!({"action": "diff"})),
        ("Git", json!({"action": "show", "revision": "HEAD"})),
        ("Git", json!({"action": "blame", "path": "src/lib.rs"})),
        ("review", json!({"target": "diff"})),
    ] {
        let error = registry
            .execute_full(name, input)
            .await
            .expect_err("Git subprocesses remain unprovable under Fleet authority")
            .to_string();
        assert!(error.contains("Git helpers"), "{name}: {error}");
    }
}

#[tokio::test]
async fn fleet_authority_rejects_fim_edit_outside_its_write_scope() {
    let tmp = tempdir().expect("tempdir");
    std::fs::create_dir(tmp.path().join("src")).expect("src");
    std::fs::create_dir(tmp.path().join("docs")).expect("docs");
    std::fs::write(tmp.path().join("docs/outside.txt"), "before\nafter\n").expect("fixture");
    let registry = ToolRegistryBuilder::new()
        .with_fim_tool(None, "fixture-model".to_string())
        .build(scoped_context(tmp.path()));

    let error = registry
        .execute_full(
            "fim_edit",
            json!({
                "path": "docs/outside.txt",
                "prefix_anchor": "before\n",
                "suffix_anchor": "after\n"
            }),
        )
        .await
        .expect_err("FIM mutation must be checked before model execution")
        .to_string();
    assert!(error.contains("outside its machine-readable"), "{error}");
    assert_eq!(
        std::fs::read_to_string(tmp.path().join("docs/outside.txt")).unwrap(),
        "before\nafter\n"
    );
}

struct MixedExecutionTool;

#[async_trait::async_trait]
impl ToolSpec for MixedExecutionTool {
    fn name(&self) -> &str {
        "mixed_execution"
    }

    fn description(&self) -> &str {
        "inspect or start a child"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ExecutesCode]
    }

    fn is_read_only_for(&self, input: &Value) -> bool {
        input.get("action").and_then(Value::as_str) == Some("inspect")
    }

    async fn execute(
        &self,
        _input: Value,
        _context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("observed"))
    }
}

#[tokio::test]
async fn fleet_authority_allows_read_only_actions_but_denies_mixed_family_starts() {
    let tmp = tempdir().expect("tempdir");
    std::fs::create_dir(tmp.path().join("src")).expect("src");
    let registry = ToolRegistryBuilder::new()
        .with_tool(Arc::new(MixedExecutionTool))
        .build(scoped_context(tmp.path()));

    registry
        .execute_full("mixed_execution", json!({"action": "inspect"}))
        .await
        .expect("read-only status/inspect actions remain usable");
    let error = registry
        .execute_full("mixed_execution", json!({"action": "start"}))
        .await
        .expect_err("child/code starts remain denied")
        .to_string();
    assert!(error.contains("child execution"), "{error}");
}

struct UnscopedMutator;

#[async_trait::async_trait]
impl ToolSpec for UnscopedMutator {
    fn name(&self) -> &str {
        "unscoped_mutator"
    }

    fn description(&self) -> &str {
        "mutates state without a file target"
    }

    fn input_schema(&self) -> Value {
        json!({"type": "object"})
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        Vec::new()
    }

    fn is_read_only_for(&self, _input: &Value) -> bool {
        false
    }

    async fn execute(
        &self,
        _input: Value,
        _context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("mutated"))
    }
}

#[tokio::test]
async fn fleet_authority_denies_every_unscoped_mutator_not_only_file_capabilities() {
    let tmp = tempdir().expect("tempdir");
    std::fs::create_dir(tmp.path().join("src")).expect("src");
    let registry = ToolRegistryBuilder::new()
        .with_tool(Arc::new(UnscopedMutator))
        .build(scoped_context(tmp.path()));

    let error = registry
        .execute_full("unscoped_mutator", json!({}))
        .await
        .expect_err("unscoped mutation must fail closed")
        .to_string();
    assert!(error.contains("mutating tool"), "{error}");
}

#[test]
fn test_builder_basic() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let registry = ToolRegistryBuilder::new()
        .with_tool(make_test_tool("custom"))
        .build(ctx);

    assert!(registry.contains("custom"));
}

#[test]
fn test_builder_with_web_tools_no_longer_includes_finance() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let registry = ToolRegistryBuilder::new().with_web_tools().build(ctx);

    // The model-facing web surface is the canonical action-dispatched tool.
    assert!(registry.contains("Web"));
    assert!(registry.contains("web.run"));
    for retired in ["web_search", "fetch_url", "wait_for_dev_server"] {
        assert!(!registry.contains(retired), "{retired} must stay removed");
    }
    assert!(!registry.contains("finance"));
}

#[test]
fn canonical_runtime_tools_hide_compatibility_aliases() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_file_tools()
        .with_search_tools()
        .with_git_tools()
        .with_git_history_tools()
        .with_test_runner_tool()
        .with_web_tools()
        .with_patch_tools()
        .build(ctx);

    let api_names = registry
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    for canonical in [
        "read",
        "write",
        "edit",
        "list_dir",
        "file_search",
        "grep_files",
        "Git",
        "Run",
        "Web",
    ] {
        assert!(api_names.iter().any(|name| name == canonical));
    }
    for hidden in ["File", "read_file", "write_file", "edit_file"] {
        assert!(registry.contains(hidden), "{hidden} must remain replayable");
        assert!(
            api_names.iter().all(|name| name != hidden),
            "{hidden} must stay out of new model catalogs"
        );
    }
    for retired in [
        "git_status",
        "git_diff",
        "git_log",
        "git_show",
        "git_blame",
        "run_tests",
        "run_verifiers",
        "web_search",
        "fetch_url",
        "wait_for_dev_server",
    ] {
        assert!(!registry.contains(retired), "{retired} must stay removed");
        assert!(
            api_names.iter().all(|name| name != retired),
            "{retired} must not be advertised"
        );
    }
    // apply_patch remains searchable/deferred outside the Pi-small head.
    assert!(registry.contains("apply_patch"));
    assert!(api_names.iter().any(|name| name == "apply_patch"));
}

#[tokio::test]
async fn canonical_file_actions_share_read_before_edit_state() {
    let tmp = tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("sample.txt"), "before\n").expect("fixture");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new().with_file_tools().build(ctx);

    registry
        .execute_full("File", json!({"action": "read", "path": "sample.txt"}))
        .await
        .expect("canonical read should execute");
    registry
        .execute_full(
            "File",
            json!({
                "action": "edit",
                "path": "sample.txt",
                "search": "before",
                "replace": "after"
            }),
        )
        .await
        .expect("canonical edit should execute after the read");

    assert_eq!(
        std::fs::read_to_string(tmp.path().join("sample.txt")).expect("edited file"),
        "after\n"
    );
}

#[test]
fn read_only_file_surface_does_not_advertise_write_actions() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_read_only_file_tools()
        .with_search_tools()
        .build(ctx);
    let names = registry
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    assert!(names.iter().any(|name| name == "read"));
    for hidden_or_mutating in ["File", "read_file", "write", "edit"] {
        assert!(
            names.iter().all(|name| name != hidden_or_mutating),
            "{hidden_or_mutating} must not be model-visible"
        );
    }
    assert!(registry.contains("File"));
    assert!(registry.contains("read_file"));
    assert!(!registry.contains("write_file"));
    assert!(!registry.contains("edit_file"));
    let hidden_file = registry
        .get("File")
        .expect("hidden File compatibility tool");
    let schema = hidden_file.input_schema();
    let actions = schema["properties"]["action"]["enum"]
        .as_array()
        .expect("action enum");

    for blocked in ["write", "edit", "patch"] {
        assert!(actions.iter().all(|action| action != blocked));
    }
}

#[test]
fn test_builder_with_finance_tool() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let registry = ToolRegistryBuilder::new().with_finance_tool().build(ctx);

    assert!(registry.contains("finance"));
}

#[test]
fn with_verify_tool_registers_and_exposes_verify() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let registry = ToolRegistryBuilder::new()
        .with_verify_tool(None, "test-model".to_string())
        .build(ctx);

    assert!(
        registry.contains("verify"),
        "verify tool should be registered"
    );
    let api_names = registry
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    assert!(
        api_names.iter().any(|name| name == "verify"),
        "verify tool should be model-visible"
    );
}

#[test]
fn agent_runtime_surface_gates_verify_on_option() {
    use super::AgentToolSurfaceOptions;
    use crate::worker_profile::ShellPolicy;

    let build_surface = |verify_enabled: bool| {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        let mut options = AgentToolSurfaceOptions::new(ShellPolicy::Full);
        options.verify_tool_enabled = verify_enabled;
        ToolRegistryBuilder::new()
            .with_agent_runtime_surface(
                None,
                "test-model".to_string(),
                options,
                crate::tools::todo::new_shared_todo_list(),
                crate::tools::plan::new_shared_plan_state(),
            )
            .build(ctx)
    };

    assert!(
        build_surface(true).contains("verify"),
        "verify should register when enabled"
    );
    assert!(
        !build_surface(false).contains("verify"),
        "verify should be absent when the opt-out disables it"
    );
}

#[test]
fn test_builder_with_agent_tools_policy_includes_finance() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let registry = ToolRegistryBuilder::new()
        .with_agent_tools_policy(crate::worker_profile::ShellPolicy::None)
        .build(ctx);

    assert!(registry.contains("finance"));
}

#[test]
fn agent_tools_with_shell_policy_none_excludes_shell_tools() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let registry = ToolRegistryBuilder::new()
        .with_agent_tools_policy(crate::worker_profile::ShellPolicy::None)
        .build(ctx);

    assert!(!registry.contains("bash"));
    assert!(!registry.contains("Bash"));
    assert!(
        !registry.contains("exec_shell"),
        "retired exec_shell must remain absent"
    );
    assert!(
        !registry.contains("task_shell_start"),
        "task_shell_start should be excluded when the shell policy is None"
    );
    assert!(
        !registry.contains("task_shell_wait"),
        "task_shell_wait should be excluded when the shell policy is None"
    );
}

#[test]
fn agent_tools_with_shell_policy_readonly_exposes_only_run_only_bash() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let registry = ToolRegistryBuilder::new()
        .with_agent_tools_policy(crate::worker_profile::ShellPolicy::ReadOnly)
        .build(ctx);

    assert!(registry.contains("bash"));
    assert!(registry.contains("Bash"));
    assert!(!registry.contains("exec_shell"));
    assert!(!registry.contains("task_shell_start"));
    assert!(!registry.contains("task_shell_wait"));
    assert!(
        registry
            .names()
            .into_iter()
            .all(|name| !name.starts_with("terminal/"))
    );
    let bash = registry
        .to_api_tools()
        .into_iter()
        .find(|tool| tool.name == "bash")
        .expect("read-only lowercase bash catalog");
    assert_eq!(bash.input_schema["required"], json!(["command"]));
    assert_eq!(
        bash.input_schema["properties"]
            .as_object()
            .expect("bash properties")
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        ["command", "justification", "sandbox_permissions", "timeout"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    for hidden in ["action", "background", "tty", "stdin", "task_id", "wait"] {
        assert!(bash.input_schema["properties"].get(hidden).is_none());
    }
    assert!(
        registry
            .to_api_tools()
            .iter()
            .all(|tool| tool.name != "Bash")
    );
}

#[test]
fn machine_readonly_catalog_is_exactly_the_evidence_profile() {
    let tmp = tempdir().expect("tempdir");
    let registry = ToolRegistryBuilder::new()
        .with_agent_tools_policy(crate::worker_profile::ShellPolicy::ReadOnly)
        .with_web_tools()
        .with_todo_tool(crate::tools::todo::new_shared_todo_list())
        .build(readonly_scout_context(tmp.path(), true));
    let tools = registry.to_api_tools();
    let names = tools
        .iter()
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, {
        let mut expected = vec![
            "Web",
            "bash",
            "diagnostics",
            "file_search",
            "finance",
            "grep_files",
            "handle_read",
            "list_dir",
            "load_skill",
            "lsp",
            "project_map",
            "read",
            "read_media",
            "request_user_input",
            "retrieve_tool_result",
            "todo_write",
            "tui_help",
            "validate_data",
            "web.run",
        ];
        if crate::tools::image_ocr::ocr_available() {
            expected.insert(7, "image_ocr");
        }
        expected
    });
    assert!(registry.contains("File"));
    assert!(registry.contains("Bash"));
    assert!(tools.iter().all(|tool| tool.name != "File"));
    assert!(tools.iter().all(|tool| tool.name != "Bash"));
    let web = tools.iter().find(|tool| tool.name == "Web").unwrap();
    assert_eq!(
        web.input_schema["properties"]["action"]["enum"],
        json!(["search", "fetch"])
    );
    let lsp = registry
        .get("lsp")
        .expect("registered but catalog-hidden lsp");
    enforce_tool_authority("lsp", &json!({}), lsp.as_ref(), registry.context())
        .expect("machine read-only dispatch uses the same positive profile as the catalog");
    let offline = ToolRegistryBuilder::new()
        .with_web_tools()
        .build(readonly_scout_context(tmp.path(), false));
    assert!(
        offline
            .to_api_tools()
            .iter()
            .all(|tool| !matches!(tool.name.as_str(), "Web" | "web.run"))
    );
}

#[test]
fn agent_tools_with_shell_policy_full_includes_shell_tools() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let registry = ToolRegistryBuilder::new()
        .with_agent_tools_policy(crate::worker_profile::ShellPolicy::Full)
        .build(ctx);

    assert!(registry.contains("bash"));
    assert!(registry.contains("Bash"));
    assert!(!registry.contains("exec_shell"));
    assert!(
        registry.contains("task_shell_start"),
        "task_shell_start should be included when the shell policy is Full"
    );
    assert!(
        registry.contains("task_shell_wait"),
        "task_shell_wait should be included when the shell policy is Full"
    );
    let api_names = registry
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    assert!(api_names.iter().any(|name| name == "bash"));
    assert!(api_names.iter().all(|name| name != "Bash"));
}

/// v0.9.3 removes the per-action shell aliases entirely.
#[test]
fn shell_surface_exposes_lowercase_bash_and_hides_legacy_handler() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new().with_shell_tools().build(ctx);

    for alias in [
        "exec_shell",
        "exec_wait",
        "exec_interact",
        "exec_shell_wait",
        "exec_shell_interact",
        "exec_shell_cancel",
    ] {
        assert!(!registry.contains(alias), "{alias} must be removed");
    }

    let api_names: Vec<String> = registry
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect();

    assert!(registry.contains("bash"));
    assert!(registry.contains("Bash"));

    // Only lowercase bash is model-visible.
    assert!(
        api_names.iter().any(|n| n == "bash"),
        "bash should be model-visible"
    );
    assert!(api_names.iter().all(|n| n != "Bash"));

    // Removed names also cannot leak back into the model catalog.
    for alias in [
        "exec_shell",
        "exec_wait",
        "exec_interact",
        "exec_shell_wait",
        "exec_shell_interact",
        "exec_shell_cancel",
    ] {
        assert!(
            api_names.iter().all(|n| n != alias),
            "{alias} should be hidden from the model catalog"
        );
    }
}

/// Each durable-work family exposes one canonical action tool; v0.9.3
/// removes the per-action execution aliases.
#[test]
fn runtime_task_families_expose_only_canonical_tools() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_runtime_task_tools()
        .build(ctx);

    let legacy_aliases = [
        "task_create",
        "task_list",
        "task_read",
        "task_cancel",
        "task_gate_run",
        "pr_attempt_record",
        "pr_attempt_list",
        "pr_attempt_read",
        "pr_attempt_preflight",
        "github_issue_context",
        "github_pr_context",
        "github_comment",
        "github_close_issue",
        "github_close_pr",
        "automation_create",
        "automation_list",
        "automation_read",
        "automation_update",
        "automation_pause",
        "automation_resume",
        "automation_delete",
        "automation_run",
    ];
    for alias in legacy_aliases {
        assert!(!registry.contains(alias), "{alias} must be removed");
    }

    let api_names: Vec<String> = registry
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect();

    // Only the canonical tools are model-visible.
    for canonical in ["tasks", "github", "automation"] {
        assert!(
            api_names.iter().any(|n| n == canonical),
            "{canonical} should be model-visible"
        );
    }
    // Removed aliases also cannot leak back into the model catalog.
    for alias in legacy_aliases {
        assert!(
            api_names.iter().all(|n| n != alias),
            "{alias} should be hidden from the model catalog"
        );
    }
}

/// The Plan-mode read-only surface registers only the canonical families,
/// restricted to their read actions.
#[test]
fn read_only_task_surface_contains_no_per_action_aliases() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_runtime_read_only_task_tools()
        .build(ctx);

    for name in [
        "task_list",
        "task_read",
        "pr_attempt_list",
        "pr_attempt_read",
        "github_issue_context",
        "github_pr_context",
        "automation_list",
        "automation_read",
        "task_create",
        "task_cancel",
        "task_gate_run",
        "pr_attempt_record",
        "pr_attempt_preflight",
        "github_comment",
        "github_close_issue",
        "github_close_pr",
        "automation_create",
        "automation_update",
        "automation_pause",
        "automation_resume",
        "automation_delete",
        "automation_run",
    ] {
        assert!(!registry.contains(name), "{name} must be removed");
    }

    let api_names: Vec<String> = registry
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert_eq!(api_names.len(), 4);
    for canonical in ["tasks", "github", "automation", "send_later"] {
        assert!(
            api_names.iter().any(|n| n == canonical),
            "{canonical} should be model-visible on the read-only surface"
        );
    }
    // Every registered tool stays read-only (Plan-mode invariant).
    for tool in registry.all() {
        let caps = tool.capabilities();
        assert!(
            !caps.contains(&ToolCapability::WritesFiles)
                && !caps.contains(&ToolCapability::ExecutesCode),
            "read-only surface must not register write/exec tools: {}",
            tool.name()
        );
    }
}

/// The action-shaped RLM family is registered only for compatibility.
#[test]
fn rlm_family_removes_legacy_aliases() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_rlm_tool(None, "deepseek-v4-pro".to_string())
        .build(ctx);

    for alias in [
        "rlm_session_objects",
        "rlm_open",
        "rlm_eval",
        "rlm_configure",
        "rlm_close",
    ] {
        assert!(!registry.contains(alias), "{alias} must stay removed");
    }

    let api_names: Vec<String> = registry
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert!(
        api_names.iter().all(|n| n != "rlm"),
        "the compatibility RLM surface must not be advertised to new model turns"
    );
    for retired in [
        "rlm_session_objects",
        "rlm_open",
        "rlm_eval",
        "rlm_configure",
        "rlm_close",
    ] {
        assert!(
            api_names.iter().all(|n| n != retired),
            "{retired} must not be advertised"
        );
    }
}

// Round-2 review pin: the classic-routing truncation footer must not cite
// the unreadable `last_tool_result` workshop variable; the only followable
// advice it can give is narrowing the rerun.
#[test]
fn classic_truncation_footer_teaches_a_followable_retry() {
    assert!(CLASSIC_TRUNCATION_FOOTER.contains("narrower arguments"));
    assert!(!CLASSIC_TRUNCATION_FOOTER.contains("last_tool_result"));
    // The dead-end footer must not return at the truncation site either —
    // whether as the const's text or re-inlined at the call site. (Source
    // pin: blind to the phrase appearing in a comment, which is acceptable
    // for this exact sentence.)
    const REGISTRY_SOURCE: &str = include_str!("../registry.rs");
    assert!(!REGISTRY_SOURCE.contains("full text in workshop variable"));
    // Round-6 review pin: the same dead-end class for the classic per-call
    // truncation footer in truncate.rs. Positive pins there stay green if the
    // dead-end sentence is merely appended, so the source must be scanned —
    // this test lives outside truncate.rs so its own literal does not count.
    const TRUNCATE_SOURCE: &str = include_str!("../truncate.rs");
    assert!(
        !TRUNCATE_SOURCE.contains("No tool call reaches this copy"),
        "the classic truncation footer must keep naming the followable retrieval route"
    );
}

#[test]
fn registered_apply_patch_schema_keeps_its_required_only_branch_groups() {
    // The builtin apply_patch schema declares root properties beside
    // `oneOf: [{required: [patch]}, {required: [replace]}, {required:
    // [changes]}]` — required-only branches resolving against the
    // ENCLOSING properties. Pruning those groups (the pre-context walk
    // did) left `oneOf: [{}, {}, {}]`, whose every branch matches every
    // instance: under exactly-one semantics the advertised builtin
    // contract admits no instance at all, and the verbatim Messages lanes
    // forwarded the damage verbatim (review 5885719142). The registry
    // catalog must carry the intact branch groups instead.
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new().with_patch_tools().build(ctx);
    let tools = registry.to_api_tools();
    let patch = tools
        .iter()
        .find(|tool| tool.name == "apply_patch")
        .expect("apply_patch registered");
    assert_eq!(
        patch.input_schema["oneOf"],
        json!([
            {"required": ["patch"]},
            {"required": ["replace"]},
            {"required": ["changes"]}
        ]),
        "the registered apply_patch union must keep every required-only branch: {}",
        patch.input_schema
    );
    for field in ["patch", "replace", "changes"] {
        assert!(
            patch.input_schema["properties"].get(field).is_some(),
            "every branch name stays declared at the root: {field}"
        );
    }
}

struct TypedRequiredOnlyUnionTool;

#[async_trait::async_trait]
impl ToolSpec for TypedRequiredOnlyUnionTool {
    fn name(&self) -> &str {
        "typed_union_probe"
    }

    fn description(&self) -> &str {
        "typed required-only union fixture"
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "a": {"type": "string"},
                "b": {"type": "string"}
            },
            "oneOf": [
                {"type": "object", "required": ["a"]},
                {"type": "object", "required": ["b"]}
            ]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(
        &self,
        _input: Value,
        _context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("ok"))
    }
}

#[test]
fn registered_typed_required_only_union_keeps_its_branch_groups() {
    // A plugin-provided TYPED union — each branch carries its own
    // `type: "object"` beside the required group — must survive the
    // registry sanitize/canonicalize pass with its contract intact. The
    // bare-object injection used to add a synthetic empty `properties`
    // map that the pruner then read as the branch's own declaration, so
    // both branches collapsed into identical all-accepting
    // `{type: "object"}` schemas and the union admitted nothing (review
    // 5910284697). Mirrors the untyped builtin pin above with the typed
    // shape the builtin's untyped branches never exercised.
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_tool(Arc::new(TypedRequiredOnlyUnionTool))
        .build(ctx);
    let tool = registry
        .to_api_tools()
        .into_iter()
        .find(|tool| tool.name == "typed_union_probe")
        .expect("typed union tool registered");
    assert_eq!(
        tool.input_schema["oneOf"],
        json!([
            {"type": "object", "required": ["a"]},
            {"type": "object", "required": ["b"]}
        ]),
        "the registered typed union must keep every required group: {}",
        tool.input_schema
    );
}

struct OrderedEnumLiteralTool;

#[async_trait::async_trait]
impl ToolSpec for OrderedEnumLiteralTool {
    fn name(&self) -> &str {
        "ordered_enum_probe"
    }

    fn description(&self) -> &str {
        "ordered enum literal fixture"
    }

    fn input_schema(&self) -> Value {
        // A property deliberately named `required` beside an object-valued
        // enum literal whose data array order matters (review 5915330170):
        // the canonicalizer used to sort the literal's `["b","a"]` into
        // `["a","b"]`, replacing the only permitted argument value.
        json!({
            "type": "object",
            "properties": {
                "required": {"type": "array", "items": {"type": "string"}}
            },
            "enum": [{"required": ["b", "a"]}]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(
        &self,
        _input: Value,
        _context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("ok"))
    }
}

#[test]
fn registered_enum_literal_data_survives_the_canonicalize_pass() {
    // The registry pipeline is sanitize then canonicalize; the sanitizer's
    // enum/const instance-data rule keeps the literal, and the canonicalizer
    // must not descend into it either — the advertised schema through
    // build_api_tools must carry the literal exactly as the plugin declared
    // it, order included (review 5915330170).
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_tool(Arc::new(OrderedEnumLiteralTool))
        .build(ctx);
    let tool = registry
        .to_api_tools()
        .into_iter()
        .find(|tool| tool.name == "ordered_enum_probe")
        .expect("ordered enum tool registered");
    assert_eq!(
        tool.input_schema["enum"],
        json!([{"required": ["b", "a"]}]),
        "the registered enum literal must keep its declared data order: {}",
        tool.input_schema
    );
}

struct KeywordNamedPropertyTool;

#[async_trait::async_trait]
impl ToolSpec for KeywordNamedPropertyTool {
    fn name(&self) -> &str {
        "keyword_named_probe"
    }

    fn description(&self) -> &str {
        "keyword-shaped property name fixture"
    }

    fn input_schema(&self) -> Value {
        // A property literally named `properties` whose schema carries an
        // enum literal with order-sensitive data (reviews 5986731697 /
        // 5986738054): the canonicalizer's value walk must be exclusive of
        // the generic recursion, or the name re-dispatches as the keyword
        // and the literal's `required` reorders.
        json!({
            "type": "object",
            "properties": {
                "properties": {"enum": [{"required": ["b", "a"]}]}
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(
        &self,
        _input: Value,
        _context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("ok"))
    }
}

struct DependencyTriggerNamedPropertiesTool;

#[async_trait::async_trait]
impl ToolSpec for DependencyTriggerNamedPropertiesTool {
    fn name(&self) -> &str {
        "dep_trigger_probe"
    }

    fn description(&self) -> &str {
        "dependency trigger named properties fixture"
    }

    fn input_schema(&self) -> Value {
        // Review 5987169388: `dependentSchemas` is a name→schema map whose
        // keys are trigger names; a trigger literally named `properties`
        // dispatched as the keyword and walked the dependency schema's
        // const literal as a schema, reordering its `required`.
        json!({
            "type": "object",
            "properties": {"properties": {}, "required": {}},
            "dependentSchemas": {
                "properties": {
                    "const": {"properties": true, "required": ["b", "a"]}
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly]
    }

    async fn execute(
        &self,
        _input: Value,
        _context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        Ok(ToolResult::success("ok"))
    }
}

#[test]
fn dependency_trigger_named_properties_literal_survives_the_registry_pipeline() {
    // The registry pipeline is sanitize then canonicalize; both name-map
    // aware walks must keep the dependency schema's const literal
    // byte-for-byte through build_api_tools (review 5987169388).
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_tool(Arc::new(DependencyTriggerNamedPropertiesTool))
        .build(ctx);
    let tool = registry
        .to_api_tools()
        .into_iter()
        .find(|tool| tool.name == "dep_trigger_probe")
        .expect("dependency trigger probe registered");
    assert_eq!(
        tool.input_schema["dependentSchemas"]["properties"]["const"],
        json!({"properties": true, "required": ["b", "a"]}),
        "the dependency schema's const literal must ship verbatim: {}",
        tool.input_schema
    );
}

#[test]
fn keyword_named_property_literal_survives_the_registry_pipeline() {
    // The registry pipeline is sanitize then canonicalize; the sanitizer's
    // name-map branch and the canonicalizer's exclusive value walk must
    // both keep the literal byte-for-byte through build_api_tools (reviews
    // 5986731697 / 5986738054).
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());
    let registry = ToolRegistryBuilder::new()
        .with_tool(Arc::new(KeywordNamedPropertyTool))
        .build(ctx);
    let tool = registry
        .to_api_tools()
        .into_iter()
        .find(|tool| tool.name == "keyword_named_probe")
        .expect("keyword-named probe registered");
    assert_eq!(
        tool.input_schema["properties"]["properties"]["enum"],
        json!([{"required": ["b", "a"]}]),
        "the keyword-named property's enum literal must ship verbatim: {}",
        tool.input_schema
    );
}

#[test]
fn every_builtin_schema_survives_the_moonshot_projection_or_declares_relaxed() {
    // P1 pin (review 6061318874): the Moonshot wire drops any tool whose
    // schema fails `sanitize_for_kimi_parameters` (bounds and composition
    // are hard-rejected by the MFJS validator). A built-in that cannot pass
    // that projection must DECLARE `strict: false` on its `ToolSpec` so it
    // ships through the explicit relaxed lane (object-root proof + budgets)
    // instead of silently vanishing from the request. This test walks a
    // broad built-in catalog so the failure mode can never ship invisibly
    // again: a schema change that breaks MFJS compatibility fails HERE
    // until the tool opts into the relaxed lane.
    let tmp = tempdir().expect("tempdir");
    let runtime = {
        let client_config = crate::config::Config {
            api_key: Some("test-key".to_string()),
            ..crate::config::Config::default()
        };
        let client =
            crate::client::DeepSeekClient::new(&client_config).expect("stub client constructs");
        let manager = std::sync::Arc::new(tokio::sync::RwLock::new(
            crate::tools::subagent::SubAgentManager::new(tmp.path().to_path_buf(), 4),
        ));
        let runtime_context = crate::tools::spec::ToolContext::new(tmp.path().to_path_buf());
        crate::tools::subagent::SubAgentRuntime::new(
            client,
            "kimi-k3".to_string(),
            runtime_context,
            false,
            None,
            manager,
        )
    };
    let mcp_pool = std::sync::Arc::new(tokio::sync::Mutex::new(crate::mcp::McpPool::new(
        crate::mcp::McpConfig::default(),
    )));
    let registry = ToolRegistryBuilder::new()
        .with_file_tools()
        .with_shell_tools()
        .with_terminal_tools()
        .with_search_tools()
        .with_git_tools()
        .with_git_history_tools()
        .with_web_tools()
        .with_finance_tool()
        .with_patch_tools()
        .with_revert_turn_tool()
        .with_user_input_tool()
        .with_tool_result_retrieval_tool()
        .with_handle_tools()
        .with_lsp_tool()
        .with_native_memory_tools()
        .with_note_tool()
        .with_remember_tool()
        .with_todo_tool(std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::tools::todo::TodoList::new(),
        )))
        .with_plan_tool(std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::tools::plan::PlanState::default(),
        )))
        .with_goal_tools(std::sync::Arc::new(std::sync::Mutex::new(
            crate::tools::goal::GoalState::default(),
        )))
        .with_runtime_task_tools()
        .with_runtime_task_shell_tools()
        .with_diagnostics_tool()
        // Production assembles these via `with_agent_runtime_surface`
        // (registry.rs); the oracle previously missed them, so their schemas
        // had no Moonshot-projection coverage (P3-4).
        .with_tui_help_tool()
        .with_validation_tools()
        .with_test_runner_tool()
        .with_project_tools()
        .with_skill_tools()
        .with_pandoc_tools()
        // Host-probe conditional, exactly like `with_pandoc_tools` above:
        // production calls it unconditionally and `ocr_available()` decides
        // whether `image_ocr` registers, so the oracle mirrors that pattern
        // instead of silently skipping the builder.
        .with_image_ocr_tools()
        .with_read_media_tool()
        .with_harness_tool()
        .with_notify_tool()
        // Host-extra production registrations (core/engine/tool_setup.rs):
        // the oracle previously missed all four, so `request_plugin_install`,
        // `registry_sync`, `start_mcp_server`, and `start_registry_mcp_server`
        // had no Moonshot-projection coverage (P3-3a). Production registers
        // `request_plugin_install` unconditionally, `registry_sync` behind
        // Feature::Mcp (default enabled), and the two pool launchers once the
        // MCP pool is initialized; the oracle always assembles all four.
        .with_request_plugin_install_tool()
        .with_registry_mcp_sync_tool()
        .with_runtime_mcp_tool(std::sync::Arc::clone(&mcp_pool))
        .with_registry_mcp_start_tool(std::sync::Arc::clone(&mcp_pool))
        .with_rlm_tool(None, "kimi-k3".to_string())
        .with_verify_tool(None, "kimi-k3".to_string())
        .with_review_tool(None, "kimi-k3".to_string())
        .with_fim_tool(None, "kimi-k3".to_string())
        // Production threads the session client into speech/vision; the stub
        // client here is already consumed by the `SubAgentRuntime`, and both
        // tools only need the client at invocation time, so `None` matches
        // the existing `with_rlm_tool(None, ..)` stub style (see also
        // `builder_registers_speech_alias_tools`).
        .with_speech_tools(None, None)
        // Production registers vision only when `[vision_model]` is
        // configured; the oracle always assembles it so `image_analyze`'
        // schema stays under projection coverage.
        .with_vision_tools(
            crate::config::VisionModelConfig {
                model: "test-vision-model".to_string(),
                api_key: None,
                base_url: None,
            },
            None,
        )
        .with_subagent_tools(runtime.manager.clone(), runtime)
        .build(crate::tools::spec::ToolContext::new(
            tmp.path().to_path_buf(),
        ));

    let tools = registry.to_api_tools();
    // Round-19 review: the catalog's breadth used to be anchored only by a
    // `tools.len() >= 40` count. A count cannot tell a builder that silently
    // stopped contributing from one that quietly started, and it cannot go
    // red for a single tool drifting out of the surface the gates below are
    // supposed to cover. Pin the EXACT model-visible catalog instead, using
    // the sorted-name idiom the per-builder and relaxed-lane pins in this
    // test already use.
    let mut catalog_names = tools
        .iter()
        .map(|tool| tool.name.clone())
        .collect::<Vec<_>>();
    catalog_names.sort_unstable();
    let mut expected_catalog_names = [
        "Git",
        "Run",
        "Web",
        "agent",
        "apply_patch",
        "automation",
        "bash",
        "create_goal",
        "diagnostics",
        "edit",
        "file_search",
        "fim_edit",
        "finance",
        "get_goal",
        "github",
        "grep_files",
        "handle_read",
        "harness",
        "image_analyze",
        "list_dir",
        "load_skill",
        "lsp",
        "memory_get",
        "memory_search",
        "note",
        "notify",
        "project_map",
        "read",
        "read_media",
        "registry_sync",
        "remember",
        "request_plugin_install",
        "request_user_input",
        "retrieve_tool_result",
        "revert_turn",
        "review",
        "send_later",
        "speech",
        "start_mcp_server",
        "start_registry_mcp_server",
        "task_shell_start",
        "task_shell_wait",
        "tasks",
        "todo_write",
        "tts",
        "tui_help",
        "update_goal",
        "validate_data",
        "verify",
        "web.run",
        "workflow",
        "write",
    ]
    .iter()
    .map(|name| (*name).to_string())
    .collect::<Vec<_>>();
    // Host probes, decided exactly as production decides them: the builders
    // register `pandoc_convert` only when the binary resolves and
    // `image_ocr` only when an OCR backend is present, so the pin mirrors
    // both probes instead of freezing this host's answer.
    if crate::dependencies::resolve_pandoc().is_some() {
        expected_catalog_names.push("pandoc_convert".to_string());
    }
    if crate::tools::image_ocr::ocr_available() {
        expected_catalog_names.push("image_ocr".to_string());
    }
    // The terminal surface is compiled out under ohos; mirror the builder so
    // the exact-set pin stays portable (round-16 review, same treatment as
    // the relaxed-lane pin below).
    #[cfg(not(target_env = "ohos"))]
    expected_catalog_names.extend(
        [
            "terminal/cancel",
            "terminal/reset",
            "terminal/run",
            "terminal/send",
            "terminal/wait",
        ]
        .iter()
        .map(|name| (*name).to_string()),
    );
    expected_catalog_names.sort_unstable();
    assert_eq!(
        catalog_names, expected_catalog_names,
        "the assembled oracle catalog must be exactly the production built-in surface the \
         projection gates below cover"
    );
    // Teeth check for the widened surface: the four production-only builders
    // must actually contribute tools, not no-op into the chain. This assembles
    // them in isolation and pins their exact contribution (conditional
    // `image_ocr` mirrored through the same `ocr_available()` probe
    // production uses, so a host without OCR does not silently skip it).
    let four_builder_surface = ToolRegistryBuilder::new()
        .with_tui_help_tool()
        .with_image_ocr_tools()
        .with_speech_tools(None, None)
        .with_vision_tools(
            crate::config::VisionModelConfig {
                model: "test-vision-model".to_string(),
                api_key: None,
                base_url: None,
            },
            None,
        )
        .build(crate::tools::spec::ToolContext::new(
            tmp.path().to_path_buf(),
        ));
    let mut four_builder_names = four_builder_surface
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    let mut expected_four_builder_names = vec![
        "image_analyze".to_string(),
        "speech".to_string(),
        "tui_help".to_string(),
        "tts".to_string(),
    ];
    if crate::tools::image_ocr::ocr_available() {
        expected_four_builder_names.push("image_ocr".to_string());
    }
    four_builder_names.sort();
    expected_four_builder_names.sort();
    assert_eq!(
        four_builder_names, expected_four_builder_names,
        "the four production-only builders must contribute exactly their tools"
    );
    for name in &four_builder_names {
        assert!(
            registry.contains(name),
            "the assembled oracle catalog must include {name} from the widened production surface"
        );
    }
    // Same teeth check for the host-extra production registrations
    // (core/engine/tool_setup.rs): assembled in isolation so their exact
    // contribution stays pinned instead of blending into the >= 40 count.
    let host_extra_surface = ToolRegistryBuilder::new()
        .with_request_plugin_install_tool()
        .with_registry_mcp_sync_tool()
        .with_runtime_mcp_tool(std::sync::Arc::clone(&mcp_pool))
        .with_registry_mcp_start_tool(std::sync::Arc::clone(&mcp_pool))
        .build(crate::tools::spec::ToolContext::new(
            tmp.path().to_path_buf(),
        ));
    let mut host_extra_names = host_extra_surface
        .to_api_tools()
        .into_iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    let mut expected_host_extra_names = vec![
        "registry_sync".to_string(),
        "request_plugin_install".to_string(),
        "start_mcp_server".to_string(),
        "start_registry_mcp_server".to_string(),
    ];
    host_extra_names.sort();
    expected_host_extra_names.sort();
    assert_eq!(
        host_extra_names, expected_host_extra_names,
        "the host-extra production builders must contribute exactly their tools"
    );
    for name in &host_extra_names {
        assert!(
            registry.contains(name),
            "the assembled oracle catalog must include {name} from the host-extra production surface"
        );
    }
    let relaxed = tools
        .iter()
        .filter(|tool| tool.strict == Some(false))
        .map(|tool| tool.name.as_str())
        .collect::<Vec<_>>();
    // The Moonshot projection gates, parameterized by the surface under
    // test so the read-only builders below run through exactly the same
    // checks as the full catalog.
    fn collect_unknown_relaxed_keywords(
        schema: &serde_json::Value,
        reviewed: &[&str],
        unknown: &mut Vec<String>,
    ) {
        match schema {
            serde_json::Value::Object(obj) => {
                for (key, value) in obj {
                    match key.as_str() {
                        // A name→schema map: the entry keys are field names,
                        // never keywords — walk only the VALUES as schema
                        // nodes (the position-aware dispatch the production
                        // walks use).
                        "properties" | "$defs" | "definitions" | "patternProperties" => {
                            if let Some(name_map) = value.as_object() {
                                for (_name, prop_schema) in name_map {
                                    collect_unknown_relaxed_keywords(
                                        prop_schema,
                                        reviewed,
                                        unknown,
                                    );
                                }
                            } else {
                                collect_unknown_relaxed_keywords(value, reviewed, unknown);
                            }
                        }
                        // Each dependent* value is a schema node; its keys
                        // are field names, never keywords — walk only the
                        // VALUES as schema nodes, like every production
                        // walk. These keys stay accepted by arm placement
                        // (the agent schema legitimately advertises a
                        // dependentSchemas tree); they must never reach the
                        // flag below.
                        "dependentSchemas" | "dependentRequired" => {
                            if let Some(name_map) = value.as_object() {
                                for (_name, dep_schema) in name_map {
                                    collect_unknown_relaxed_keywords(dep_schema, reviewed, unknown);
                                }
                            }
                        }
                        // draft-07 `dependencies` object-form entries are
                        // schemas keyed by trigger names, so their values
                        // are walked too (round-17 review) — while the KEY
                        // itself stays unreviewed and keeps failing the
                        // catch-all gate, exactly as before. Kept as a
                        // separate arm precisely so the flag cannot leak
                        // onto the accepted dependentSchemas spelling.
                        "dependencies" => {
                            if let Some(name_map) = value.as_object() {
                                for (_name, dep_schema) in name_map {
                                    collect_unknown_relaxed_keywords(dep_schema, reviewed, unknown);
                                }
                            }
                            if !reviewed.contains(&"dependencies") {
                                unknown.push("dependencies".to_string());
                            }
                        }
                        // Instance data, not schema: a literal JSON value the
                        // tool can receive. Its shape is not a schema.
                        "default" | "enum" | "const" | "examples" => {}
                        _ => {
                            if !crate::tools::schema_sanitize::mfjs_keyword_is_supported(key)
                                && !reviewed.contains(&key.as_str())
                            {
                                unknown.push(key.clone());
                            }
                            collect_unknown_relaxed_keywords(value, reviewed, unknown);
                        }
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for item in items {
                    collect_unknown_relaxed_keywords(item, reviewed, unknown);
                }
            }
            _ => {}
        }
    }
    let projection_gates = |surface: &str, tools: &[crate::models::Tool]| {
        let mut dropped: Vec<String> = Vec::new();
        let mut relaxed_gate_failures: Vec<String> = Vec::new();
        for tool in tools {
            if tool.strict == Some(false) {
                // P3-3b pin: the Moonshot wire drops a `strict: false` tool
                // whose schema fails either relaxed gate (chat.rs
                // `sanitize_moonshot_chat_tools`), so every relaxed-declared
                // built-in must pass both — the local resource budgets and
                // the object-root proof — or the catalog silently shrinks at
                // runtime with no CI signal. Each failure names the tool.
                if let Err(error) =
                    crate::tools::schema_sanitize::validate_kimi_relaxed_resource_budgets(
                        &tool.input_schema,
                    )
                {
                    relaxed_gate_failures.push(format!(
                        "  {surface}/{}: relaxed resource budgets exceeded: {error}",
                        tool.name
                    ));
                }
                if !crate::client::moonshot_parameters_prove_object(&tool.input_schema) {
                    relaxed_gate_failures.push(format!(
                        "  {surface}/{}: schema does not prove a JSON object root",
                        tool.name
                    ));
                }
                // Keyword-drift gate (round-10 review): the relaxed schema
                // ships verbatim, so any keyword outside the MFJS whitelist —
                // or outside the SINGLE GLOBAL reviewed allowlist, which
                // every relaxed tool on every surface is measured against
                // (round-19 review: the previous wording promised a
                // "per-tool reviewed set" that this allowlist never was) —
                // moves the tool further outside the vendor's documented
                // MFJS contract with no CI signal.
                //
                // The allowlist is the production constant itself, so an
                // allowlist edit cannot drift between the gate production
                // enforces and this oracle (round-19 review; same pattern the
                // MFJS whitelist already uses above).
                let mut unknown_keywords = Vec::new();
                collect_unknown_relaxed_keywords(
                    &tool.input_schema,
                    crate::tools::schema_sanitize::MOONSHOT_RELAXED_REVIEWED_KEYWORDS,
                    &mut unknown_keywords,
                );
                if !unknown_keywords.is_empty() {
                    relaxed_gate_failures.push(format!(
                        "  {surface}/{}: relaxed schema carries keywords outside the MFJS \
                         whitelist and the reviewed relaxed set: {}",
                        tool.name,
                        unknown_keywords.join(", ")
                    ));
                }
                continue;
            }
            let mut schema = tool.input_schema.clone();
            if let Err(error) =
                crate::tools::schema_sanitize::sanitize_for_kimi_parameters(&mut schema)
            {
                dropped.push(format!("  {surface}/{}: {error}", tool.name));
            }
        }
        (dropped, relaxed_gate_failures)
    };
    let (mut dropped, mut relaxed_gate_failures) = projection_gates("full surface", &tools);

    // Round-17 pin: the draft-07 `dependencies` KEY itself stays flagged
    // (its entries are walked as schemas, but the key stays outside the
    // reviewed set), while the accepted `dependentSchemas` spelling never
    // trips the flag — merging the two arms once flagged the agent's
    // legitimate dependentSchemas tree and failed this whole oracle.
    let drift_fixture = crate::models::Tool {
        tool_type: None,
        name: "oracle_drift_fixture".to_string(),
        description: String::new(),
        input_schema: json!({
            "type": "object",
            "properties": {"action": {"type": "string"}},
            "dependentSchemas": {
                "start": {
                    "properties": {"prompt": {"type": "string"}},
                    "required": ["prompt"],
                    "dependencies": {"prompt": {"required": ["type"]}}
                }
            }
        }),
        allowed_callers: Some(vec!["direct".to_string()]),
        defer_loading: None,
        input_examples: None,
        strict: Some(false),
        cache_control: None,
        strict_preparer_refusal: false,
    };
    let (fixture_dropped, fixture_relaxed) = projection_gates("oracle fixture", &[drift_fixture]);
    assert!(
        fixture_dropped.is_empty(),
        "the drift fixture must pass the projection gates: {fixture_dropped:?}"
    );
    assert_eq!(
        fixture_relaxed,
        vec![
            "  oracle fixture/oracle_drift_fixture: relaxed schema carries keywords outside the \
              MFJS whitelist and the reviewed relaxed set: dependencies"
                .to_string()
        ],
        "the draft-07 `dependencies` key must stay flagged while the accepted dependentSchemas \
         spelling (and the walk through its entries) stays silent"
    );

    // Plan-mode and read-only production surfaces register DIFFERENT schemas
    // under the same names (`TasksTool::read_only`, `BashTool::read_only`,
    // `FileTool::read_only`), and production reaches them through
    // `with_agent_tools_policy` / `with_agent_runtime_surface`. The oracle
    // previously assembled only the full-surface variants, so a schema change
    // on a read-only builder had no Moonshot-projection coverage (round-9
    // review P2-8). Each read-only builder is assembled in isolation — its
    // exact contribution stays pinned instead of blending into the chain —
    // and runs through the same gates.
    let context = crate::tools::spec::ToolContext::new(tmp.path().to_path_buf());
    let mut read_only_task_names = Vec::new();
    for (surface, read_only, expected_names, expected_relaxed_names) in [
        (
            "read-only file tools",
            ToolRegistryBuilder::new().with_read_only_file_tools(),
            // Exact contribution (round-17 review): a builder silently
            // registering nothing must fail, exactly like the task arm.
            // `File` (read-only variant) and `read_file` are not
            // model-visible; the builder's model-visible contribution is
            // exactly these three.
            Some(&["list_dir", "read", "retrieve_tool_result"][..]),
            // Round-19 review: the read-only surfaces register DIFFERENT
            // schemas under the same names, so the full-catalog relaxed pin
            // below says nothing about which of THESE schemas ride the
            // relaxed lane. Pin each surface's relaxed lane exactly.
            &["retrieve_tool_result"][..],
        ),
        (
            "read-only shell tool",
            ToolRegistryBuilder::new().with_read_only_shell_tool(),
            Some(&["bash"][..]),
            // The read-only `bash` variant stays on the strict lane; an
            // empty expected set keeps a future opt-in from slipping in.
            &[][..],
        ),
        (
            "read-only task tools",
            ToolRegistryBuilder::new().with_runtime_read_only_task_tools(),
            Some(&["automation", "github", "send_later", "tasks"][..]),
            &["automation", "github", "send_later", "tasks"][..],
        ),
    ] {
        let surface_registry = read_only.build(context.clone());
        let surface_tools = surface_registry.to_api_tools();
        let mut names = surface_tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>();
        names.sort_unstable();
        assert!(
            !names.is_empty(),
            "{surface}: the builder must contribute model-visible tools"
        );
        if let Some(expected) = expected_names {
            let mut expected = expected.to_vec();
            expected.sort_unstable();
            assert_eq!(
                names, expected,
                "{surface}: the builder must contribute exactly its tools"
            );
            read_only_task_names = names.clone();
        }
        // Round-19 review: pin EXACTLY which tools ride the relaxed lane on
        // this read-only surface, then prove each opt-in is still NECESSARY
        // — the same anti-dead-flag oracle the full-catalog relaxed pin
        // applies to the built-ins. Without this, a read-only variant could
        // declare `strict: false` forever after its schema became
        // strict-clean, and a new relaxed read-only tool could appear with
        // no CI signal.
        let mut surface_relaxed = surface_tools
            .iter()
            .filter(|tool| tool.strict == Some(false))
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>();
        surface_relaxed.sort_unstable();
        assert_eq!(
            surface_relaxed, expected_relaxed_names,
            "{surface}: the relaxed lane must carry exactly these tools"
        );
        for name in &surface_relaxed {
            let tool = surface_registry
                .get(name)
                .unwrap_or_else(|| panic!("{surface}: relaxed tool `{name}` must exist"));
            let mut strict_probe = tool.input_schema();
            let outcome =
                crate::tools::schema_sanitize::sanitize_for_kimi_parameters(&mut strict_probe);
            assert!(
                outcome.is_err(),
                "{surface}: `{name}` declares strict:false but its schema now passes the \
                 strict lane — the opt-in is no longer necessary; remove it per the \
                 ToolSpec::strict contract"
            );
        }
        let (surface_dropped, surface_relaxed_failures) = projection_gates(surface, &surface_tools);
        dropped.extend(surface_dropped);
        relaxed_gate_failures.extend(surface_relaxed_failures);
    }
    assert!(
        read_only_task_names
            .iter()
            .all(|name| registry.contains(name)),
        "the read-only task tools replace their full-surface namesakes in production"
    );
    assert!(
        dropped.is_empty(),
        "built-ins the Moonshot projection drops (declare `strict: false` on the ToolSpec or make the schema MFJS-compatible):\n{}",
        dropped.join("\n")
    );
    assert!(
        relaxed_gate_failures.is_empty(),
        "`strict: false` built-ins the Moonshot wire would drop (fix the schema budgets/object root or return the tool to the strict lane):\n{}",
        relaxed_gate_failures.join("\n")
    );

    // The production composites may only register tools this oracle has
    // gated: every model-visible tool of the read-policy agent surface and
    // of `with_agent_runtime_surface` must appear in the catalog above with
    // an identical schema and strict declaration, so a builder added to a
    // composite can never bypass coverage.
    let todo_list =
        std::sync::Arc::new(tokio::sync::Mutex::new(crate::tools::todo::TodoList::new()));
    let plan_state = std::sync::Arc::new(tokio::sync::Mutex::new(
        crate::tools::plan::PlanState::default(),
    ));
    for (surface, composite) in [
        (
            "with_agent_tools_policy(ReadOnly)",
            ToolRegistryBuilder::new()
                .with_agent_tools_policy(crate::worker_profile::ShellPolicy::ReadOnly),
        ),
        (
            "with_agent_runtime_surface",
            ToolRegistryBuilder::new().with_agent_runtime_surface(
                None,
                "kimi-k3".to_string(),
                crate::tools::registry::AgentToolSurfaceOptions::new(
                    crate::worker_profile::ShellPolicy::ReadOnly,
                ),
                todo_list,
                plan_state,
            ),
        ),
    ] {
        for tool in composite
            .build(crate::tools::spec::ToolContext::new(
                tmp.path().to_path_buf(),
            ))
            .to_api_tools()
        {
            let gated = tools
                .iter()
                .find(|candidate| candidate.name == tool.name)
                .unwrap_or_else(|| {
                    panic!(
                        "{surface} registers `{}`, which the oracle catalog does not gate",
                        tool.name
                    )
                });
            assert_eq!(
                gated.input_schema, tool.input_schema,
                "{surface}: `{}` must reach the model with the gated schema",
                tool.name
            );
            assert_eq!(
                gated.strict, tool.strict,
                "{surface}: `{}` must keep the gated strict declaration",
                tool.name
            );
        }
    }
    // P3-4 pin: the relaxed lane is EXACTLY the set of builder-registered
    // built-ins that declare `strict: false`. The previous 9-name allowlist
    // plus a `>= 15` count left the remaining relaxed tools protected only
    // indirectly. `tool_search` is intentionally absent: it is a synthetic
    // client-level discovery tool (`ToolProvenance::Synthetic`), never
    // produced by a builder, so it cannot appear on this registry surface.
    let mut relaxed_names = relaxed;
    relaxed_names.sort_unstable();
    // The terminal surface is compiled out under ohos; mirror the builder so
    // the exact-set pin stays portable (round-16 review).
    #[cfg(target_env = "ohos")]
    let mut expected_relaxed = vec![
        "Web",
        "agent",
        "apply_patch",
        "automation",
        "create_goal",
        "finance",
        "github",
        "handle_read",
        "lsp",
        "memory_search",
        "request_user_input",
        "retrieve_tool_result",
        "revert_turn",
        "send_later",
        "tasks",
        "web.run",
        "workflow",
    ];
    #[cfg(not(target_env = "ohos"))]
    let mut expected_relaxed = vec![
        "Web",
        "agent",
        "apply_patch",
        "automation",
        "create_goal",
        "finance",
        "github",
        "handle_read",
        "lsp",
        "memory_search",
        "request_user_input",
        "retrieve_tool_result",
        "revert_turn",
        "send_later",
        "task_shell_start",
        "task_shell_wait",
        "tasks",
        "terminal/run",
        "terminal/send",
        "terminal/wait",
        "web.run",
        "workflow",
    ];
    expected_relaxed.sort_unstable();
    assert_eq!(
        relaxed_names, expected_relaxed,
        "the Moonshot relaxed lane must carry exactly the built-ins that declare `strict: false`",
    );

    // The opt-in must stay NECESSARY, not merely sufficient: every relaxed
    // tool's schema still fails the strict lane today, so relaxing it was a
    // real requirement. If a tool's schema later drops all its MFJS-hostile
    // keywords, the spec.rs contract says its `strict:false` should be
    // removed — this oracle fails CI until that happens, instead of leaving
    // a needless relaxation pinned forever (round-16 review).
    let tmp_dir = tempdir().expect("tempdir");
    let _runtime_dir = tmp_dir.path().to_path_buf();
    for name in &expected_relaxed {
        let tool = registry
            .get(name)
            .unwrap_or_else(|| panic!("relaxed tool `{name}` must exist in the registry"));
        let mut strict_probe = tool.input_schema();
        let outcome =
            crate::tools::schema_sanitize::sanitize_for_kimi_parameters(&mut strict_probe);
        assert!(
            outcome.is_err(),
            "`{name}` declares strict:false but its schema now passes the              strict lane — the opt-in is no longer necessary; remove it per              the ToolSpec::strict contract"
        );
    }
}

#[test]
fn relaxed_walle_flagged_builtins_ship_wire_exact_schemas() {
    // Round-10 P2-3 companion pin: the five relaxed built-ins whose schemas
    // carry walle default-level keywords (`agent`, `apply_patch`, `Web`,
    // `handle_read`, `finance`) ship VERBATIM on the Moonshot wire, so their
    // exact shipped form is pinned here. Any drift in these declared schemas
    // — a new keyword, a changed shape, a reordered constraint — fails this
    // snapshot and must be a conscious decision recorded next to the
    // live-smoke caveat in the PR body. The keyword-drift gate above catches
    // NEW keywords; these byte-exact snapshots catch CHANGED ones.
    //
    // Round-18 review P1: the registry now canonicalizes relaxed tools too
    // (order-normalization for prefix stability, not a strict-subset
    // projection), so "verbatim" means the declared CONTENT — every keyword,
    // bound and branch survives — with `required` arrays sorted. The
    // fixtures below therefore carry sorted `required` arrays.
    let tmp = tempdir().expect("tempdir");
    let runtime = {
        let client_config = crate::config::Config {
            api_key: Some("test-key".to_string()),
            ..crate::config::Config::default()
        };
        let client =
            crate::client::DeepSeekClient::new(&client_config).expect("stub client constructs");
        let manager = std::sync::Arc::new(tokio::sync::RwLock::new(
            crate::tools::subagent::SubAgentManager::new(tmp.path().to_path_buf(), 4),
        ));
        let runtime_context = crate::tools::spec::ToolContext::new(tmp.path().to_path_buf());
        crate::tools::subagent::SubAgentRuntime::new(
            client,
            "kimi-k3".to_string(),
            runtime_context,
            false,
            None,
            manager,
        )
    };
    let registry = ToolRegistryBuilder::new()
        .with_file_tools()
        .with_shell_tools()
        .with_terminal_tools()
        .with_search_tools()
        .with_git_tools()
        .with_git_history_tools()
        .with_web_tools()
        .with_finance_tool()
        .with_patch_tools()
        .with_revert_turn_tool()
        .with_user_input_tool()
        .with_tool_result_retrieval_tool()
        .with_handle_tools()
        .with_lsp_tool()
        .with_native_memory_tools()
        .with_note_tool()
        .with_remember_tool()
        .with_todo_tool(std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::tools::todo::TodoList::new(),
        )))
        .with_plan_tool(std::sync::Arc::new(tokio::sync::Mutex::new(
            crate::tools::plan::PlanState::default(),
        )))
        .with_goal_tools(std::sync::Arc::new(std::sync::Mutex::new(
            crate::tools::goal::GoalState::default(),
        )))
        .with_runtime_task_tools()
        .with_runtime_task_shell_tools()
        .with_diagnostics_tool()
        .with_validation_tools()
        .with_test_runner_tool()
        .with_project_tools()
        .with_skill_tools()
        .with_subagent_tools(runtime.manager.clone(), runtime)
        .build(crate::tools::spec::ToolContext::new(
            tmp.path().to_path_buf(),
        ));
    let flagged = ["agent", "apply_patch", "Web", "handle_read", "finance"];
    let tools: Vec<_> = registry
        .to_api_tools()
        .into_iter()
        .filter(|tool| flagged.contains(&tool.name.as_str()))
        .collect();
    assert_eq!(
        tools.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        vec!["Web", "agent", "apply_patch", "finance", "handle_read"],
        "the five walle-flagged relaxed built-ins must all register"
    );
    let request = crate::models::MessageRequest {
        model: crate::config::MOONSHOT_KIMI_K2_6_MODEL.to_string(),
        messages: vec![crate::models::Message {
            role: crate::models::Role::User,
            content: vec![crate::models::ContentBlock::Text {
                text: "probe".to_string(),
                cache_control: None,
            }],
        }],
        max_tokens: 64,
        system: None,
        tools: Some(tools),
        tool_choice: None,
        metadata: None,
        thinking: None,
        reasoning_effort: None,
        stream: None,
        temperature: None,
        top_p: None,
    };
    let wire = crate::client::build_chat_wire_body(
        &request,
        crate::config::ApiProvider::Moonshot,
        crate::config::DEFAULT_MOONSHOT_BASE_URL,
        false,
    )
    .expect("the flagged relaxed built-ins must not fail the request build");
    assert!(
        wire.omitted_tool_names.is_empty(),
        "no flagged tool may drop: {:?}",
        wire.omitted_tool_names
    );
    for name in flagged {
        let tool = wire.body["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .find(|tool| tool["function"]["name"] == json!(name))
            .unwrap_or_else(|| panic!("{name} must ship on the Moonshot wire"));
        assert_eq!(
            tool["function"]["strict"],
            json!(false),
            "{name} must ship with its explicit relaxed flag"
        );
        let expected = match name {
            "agent" => agent_relaxed_wire_parameters(),
            "apply_patch" => apply_patch_relaxed_wire_parameters(),
            "Web" => web_relaxed_wire_parameters(),
            "handle_read" => handle_read_relaxed_wire_parameters(),
            "finance" => finance_relaxed_wire_parameters(),
            _ => unreachable!("fixture list"),
        };
        assert_eq!(
            tool["function"]["parameters"], expected,
            "{name} must ship its declared relaxed schema byte-exactly"
        );
    }
}

// --- Wire-exact snapshots for the five walle-flagged relaxed built-ins ---

fn agent_relaxed_wire_parameters() -> Value {
    json!({
        "type": "object",
        "properties": json!({
            "action": json!({
                "type": "string",
                "enum": json!([
                    "start",
                    "roster",
                    "status",
                    "peek",
                    "message",
                    "followup",
                    "interrupt",
                    "wait",
                    "claim",
                    "cancel"
                ]),
                "description": "start launches a turn-owned worker and returns immediately. roster lists the Fleet roles plus any host-presented prompt-only profiles, with descriptions; profile_query filters host profiles by keyword. status/peek inspect running or retained workers. message queues a note without waking a running child. followup delivers queued notes and wakes a running child for its next user-provenance model turn. interrupt stops the current turn while preserving the child checkpoint. wait only observes; see until. claim widens your own enforced write scope (see write_roots). cancel permanently cancels a running child."
            }),
            "until": json!({
                "type": "string",
                "enum": json!([
                    "completion",
                    "all",
                    "activity"
                ]),
                "description": "For action=wait. A wait blocks until one child settles or the timeout (default 30s, max 120s; set with timeout_secs) elapses; on timeout the receipt reports timed_out=true with any already-settled children, and full results still arrive as completion sentinels. completion (default) returns when any one child settles. all returns only once every child running at call time has settled, with each outcome — the fan-out join: start the batch, make one wait with a timeout_secs sized for the batch, then synthesize. activity also returns on progress."
            }),
            "timeout_secs": json!({
                "type": "integer",
                "minimum": 1,
                "maximum": 120,
                "description": "For action=wait: seconds to block before the receipt returns timed_out=true. Default 30, max 120. Size it to the batch instead of repeating short waits — a fan-out of research children typically needs the maximum."
            }),
            "agent_id": json!({
                "type": "string",
                "description": "Durable agent id for any action except start and unscoped status/wait. Exact IDs stay fixed even when a name is reused. Unambiguous ordinary legacy names are accepted; use name for explicit name selection."
            }),
            "message": json!({
                "type": "string",
                "description": "Parent note for action=message or action=followup. message queues only; followup also wakes a running child."
            }),
            "name": json!({
                "type": "string",
                "description": "For action=start, optional reusable session name. For targeted actions, explicitly select the current holder of this name, including an id-shaped name. agent_id/id takes precedence if also supplied."
            }),
            "prompt": json!({
                "type": "string",
                "description": "The focused task to give the worker. By default the child sees only this prompt, not your conversation — include every fact and path it needs. A read-only role needs no write scope; a write-capable role defaults to the parent workspace unless narrowed with write_roots."
            }),
            "detached": json!({
                "type": "boolean",
                "description": "False (default): the turn owns this child's non-detached subtree; the parent gets one chance to join before resumable parking. true: detached work outlives the turn; inspect or cancel it with agent(action=cancel)."
            }),
            "type": json!({
                "type": "string",
                "enum": json!([
                    "general",
                    "explore",
                    "planner",
                    "reviewer",
                    "implement",
                    "test",
                    "advisor",
                    "custom"
                ]),
                "description": "Fleet role for this delegated worker. general: full tool access for multi-step tasks; write-capable, so it claims the parent workspace unless write_roots narrows it — parallel generals without disjoint write_roots contend, so prefer a read-only role for research fan-outs. explore: fast read-only exploration. planner: grounded strategy with read-only probes. reviewer: reads and grades code. implement: lands focused code changes; write-capable under the same workspace-claim rules as general, so parallel implements need disjoint write_roots or worktree=true. test: runs the built-in verification gates and reports evidence, with a bounded read-only shell — for in-session delegations — for gathering it; a read-only-shell parent clamps the gates (probes remain), a shell-less parent leaves neither, and custom commands are refused. advisor: read-only high-reasoning counsel for judgement calls and design critique. custom: the tools listed in allowed_tools on the parent's posture; without an explicit write authority it starts read-only and never contends. Legacy aliases remain accepted at deserialization boundaries."
            }),
            "profile": json!({
                "type": "string",
                "description": "Optional Fleet selector. Use a role from action=roster or an exact prompt-only profile id explicitly presented by the embedding host; unknown and ambient saved-profile values are refused. The resolved role supplies the child's posture. No per-call model override is advertised on this surface (parse-accepted for compatibility)."
            }),
            "profile_query": json!({
                "type": "string",
                "description": "For action=roster, optional case-insensitive keyword filter over host-presented profile ids and descriptions. The host-profile listing is capped and unpaged, so search a large pool with this filter; matches are reported with host_profile_count and host_profiles_truncated."
            }),
            "worktree": json!({
                "type": "boolean",
                "description": "When true, create a fresh git worktree and branch for this child before it starts. Use for parallel edit tasks that must not collide with the parent checkout."
            }),
            "write_roots": json!({
                "type": "array",
                "items": json!({
                    "type": "string"
                }),
                "description": "Repo-relative paths (files or directory trees) a write-capable agent may mutate. On action=start: the scope this child claims, defaulting to the parent workspace ('.') when omitted. On action=claim: the paths to add to your own enforced scope, which you must do before mutating anything outside it. Paths outside the parent workspace are refused."
            }),
            "resume_from": json!({
                "type": "string",
                "description": "Settled child's issued agent_id or unambiguous ordinary session name to continue. For an id-shaped session name, use that child's actual issued agent_id from its receipt; this field has no explicit name selector, and missing issued ids never fall back to names. The source must not be running. Its full transcript is loaded and prepended as the new child's context (fork_context=true), continuing the transcript lineage under a new role or profile (e.g. explore → implement → test). Mutually exclusive with fork_context=false. Cross-workspace or missing sources are rejected with a clear error."
            })
        }),
        "dependentSchemas": json!({
            "action": json!({
                "anyOf": json!([
                    json!({
                        "properties": json!({
                            "action": json!({
                                "const": "start"
                            }),
                            "prompt": json!({})
                        }),
                        "required": json!([
                            "prompt"
                        ])
                    }),
                    json!({
                        "properties": json!({
                            "action": json!({
                                "const": "roster"
                            }),
                            "profile_query": json!({})
                        })
                    }),
                    json!({
                        "properties": json!({
                            "action": json!({
                                "const": "status"
                            })
                        })
                    }),
                    json!({
                        "properties": json!({
                            "action": json!({
                                "const": "peek"
                            })
                        }),
                        "anyOf": json!([
                            json!({
                                "properties": json!({
                                    "agent_id": json!({})
                                }),
                                "required": json!([
                                    "agent_id"
                                ])
                            }),
                            json!({
                                "properties": json!({
                                    "name": json!({})
                                }),
                                "required": json!([
                                    "name"
                                ])
                            })
                        ])
                    }),
                    json!({
                        "properties": json!({
                            "action": json!({
                                "const": "message"
                            }),
                            "message": json!({})
                        }),
                        "required": json!([
                            "message"
                        ]),
                        "anyOf": json!([
                            json!({
                                "properties": json!({
                                    "agent_id": json!({})
                                }),
                                "required": json!([
                                    "agent_id"
                                ])
                            }),
                            json!({
                                "properties": json!({
                                    "name": json!({})
                                }),
                                "required": json!([
                                    "name"
                                ])
                            })
                        ])
                    }),
                    json!({
                        "properties": json!({
                            "action": json!({
                                "const": "followup"
                            }),
                            "message": json!({})
                        }),
                        "required": json!([
                            "message"
                        ]),
                        "anyOf": json!([
                            json!({
                                "properties": json!({
                                    "agent_id": json!({})
                                }),
                                "required": json!([
                                    "agent_id"
                                ])
                            }),
                            json!({
                                "properties": json!({
                                    "name": json!({})
                                }),
                                "required": json!([
                                    "name"
                                ])
                            })
                        ])
                    }),
                    json!({
                        "properties": json!({
                            "action": json!({
                                "const": "interrupt"
                            })
                        }),
                        "anyOf": json!([
                            json!({
                                "properties": json!({
                                    "agent_id": json!({})
                                }),
                                "required": json!([
                                    "agent_id"
                                ])
                            }),
                            json!({
                                "properties": json!({
                                    "name": json!({})
                                }),
                                "required": json!([
                                    "name"
                                ])
                            })
                        ])
                    }),
                    json!({
                        "properties": json!({
                            "action": json!({
                                "const": "wait"
                            })
                        })
                    }),
                    json!({
                        "properties": json!({
                            "action": json!({
                                "const": "claim"
                            })
                        })
                    }),
                    json!({
                        "properties": json!({
                            "action": json!({
                                "const": "cancel"
                            })
                        }),
                        "anyOf": json!([
                            json!({
                                "properties": json!({
                                    "agent_id": json!({})
                                }),
                                "required": json!([
                                    "agent_id"
                                ])
                            }),
                            json!({
                                "properties": json!({
                                    "name": json!({})
                                }),
                                "required": json!([
                                    "name"
                                ])
                            })
                        ])
                    })
                ])
            })
        }),
        "required": json!([
            "action"
        ])
    })
}

fn apply_patch_relaxed_wire_parameters() -> Value {
    json!({
        "type": "object",
        "properties": json!({
            "path": json!({
                "type": "string",
                "description": "Path to the file to patch (relative to workspace)"
            }),
            "patch": json!({
                "type": "string",
                "description": "Unified diff patch content"
            }),
            "replace": json!({
                "type": "array",
                "description": "Optional full file replacements (path + content).",
                "items": json!({
                    "type": "object",
                    "properties": json!({
                        "path": json!({
                            "type": "string"
                        }),
                        "content": json!({
                            "type": "string"
                        })
                    }),
                    "required": json!([
                        "content",
                        "path"
                    ])
                })
            }),
            "changes": json!({
                "type": "array",
                "description": "Deprecated compatibility alias for `replace` (full file replacements by path + content).",
                "items": json!({
                    "type": "object",
                    "properties": json!({
                        "path": json!({
                            "type": "string"
                        }),
                        "content": json!({
                            "type": "string"
                        })
                    }),
                    "required": json!([
                        "content",
                        "path"
                    ])
                })
            }),
            "fuzz": json!({
                "type": "integer",
                "description": "Maximum fuzz factor (default: 3; hard cap 50)"
            }),
            "create_if_missing": json!({
                "type": "boolean",
                "description": "Create the file if it doesn't exist (for new file patches)"
            }),
            "expected_hash": json!({
                "type": "string",
                "description": "Optional sha256:<hex> of the complete target file bytes; a mismatch refuses the patch without writing. Compute it over the complete file bytes yourself, for example with `bash`: `sha256sum <path>`; `read` does not report a hash. For unified-diff `patch` input this verifies the `path` argument when given, otherwise the first file the patch touches; with `replace` the `path` argument is ignored and the first file in the `replace` array is checked. Other files in a multi-file patch are not hash-checked."
            })
        }),
        "oneOf": json!([
            json!({
                "required": json!([
                    "patch"
                ])
            }),
            json!({
                "required": json!([
                    "replace"
                ])
            }),
            json!({
                "required": json!([
                    "changes"
                ])
            })
        ])
    })
}

fn web_relaxed_wire_parameters() -> Value {
    json!({
        "type": "object",
        "properties": json!({
            "action": json!({
                "type": "string",
                "enum": json!([
                    "search",
                    "fetch",
                    "wait"
                ]),
                "description": "Action to perform"
            }),
            "query": json!({
                "type": "string",
                "description": "Search query (action=search)"
            }),
            "q": json!({
                "type": "string",
                "description": "Search query alias (action=search)"
            }),
            "search_query": json!({
                "type": "array",
                "description": "Advanced search query array (action=search)",
                "items": json!({
                    "type": "object",
                    "properties": json!({
                        "q": json!({
                            "type": "string"
                        }),
                        "query": json!({
                            "type": "string"
                        }),
                        "max_results": json!({
                            "type": "integer"
                        }),
                        "recency": json!({
                            "oneOf": json!([
                                json!({
                                    "type": "string",
                                    "enum": json!([
                                        "day",
                                        "week",
                                        "month",
                                        "year"
                                    ])
                                }),
                                json!({
                                    "type": "integer",
                                    "minimum": 1,
                                    "maximum": 3650
                                })
                            ])
                        }),
                        "domains": json!({
                            "type": "array",
                            "items": json!({
                                "type": "string"
                            })
                        }),
                        "locale": json!({
                            "type": "string",
                            "description": "BCP 47-style result locale tag such as zh-CN or ja-JP"
                        })
                    })
                })
            }),
            "max_results": json!({
                "type": "integer",
                "description": "Maximum search results (action=search; 1-25, default 10)"
            }),
            "timeout_ms": json!({
                "type": "integer",
                "description": "Timeout in milliseconds (action=search, fetch, or wait; default 15000 for search and fetch, 30000 for wait; hard-caps at 60000 for search, 300000 for fetch, and 120000 for wait)"
            }),
            "recency": json!({
                "oneOf": json!([
                    json!({
                        "type": "string",
                        "enum": json!([
                            "day",
                            "week",
                            "month",
                            "year"
                        ])
                    }),
                    json!({
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 3650
                    })
                ]),
                "description": "Requested freshness window (action=search)"
            }),
            "domains": json!({
                "type": "array",
                "items": json!({
                    "type": "string"
                }),
                "description": "Restrict search results to domains (action=search)"
            }),
            "locale": json!({
                "type": "string",
                "description": "Requested result locale as a BCP 47-style tag such as zh-CN or ja-JP (action=search); malformed values are ignored and backends that cannot honor the region report it as degraded"
            }),
            "url": json!({
                "type": "string",
                "description": "URL to fetch (action=fetch) or healthcheck URL (action=wait). Loopback and private-address targets are refused for fetch; only action=wait may reach loopback."
            }),
            "format": json!({
                "type": "string",
                "enum": json!([
                    "text",
                    "markdown",
                    "raw"
                ]),
                "description": "Post-processing for fetched response (action=fetch)"
            }),
            "max_bytes": json!({
                "type": "integer",
                "description": "Truncate fetched response after this many bytes (action=fetch)"
            }),
            "fields": json!({
                "type": "array",
                "items": json!({
                    "type": "string"
                }),
                "description": "Optional JSONPath projections for JSON responses (action=fetch). Supports $, .field, [index], [*], and ['field']; for example $.items[*].name. Recursive descent (..) and filters are not supported; returns matches under fields."
            }),
            "host": json!({
                "type": "string",
                "description": "Loopback host to poll (action=wait)"
            }),
            "port": json!({
                "type": "integer",
                "description": "TCP port to wait for (action=wait). action=wait requires `port`; the `url` port must match and the host must be loopback."
            }),
            "poll_interval_ms": json!({
                "type": "integer",
                "description": "Delay between readiness probes in milliseconds (action=wait)"
            })
        }),
        "required": json!([
            "action"
        ])
    })
}

fn handle_read_relaxed_wire_parameters() -> Value {
    json!({
        "type": "object",
        "required": json!([
            "handle"
        ]),
        "properties": json!({
            "handle": json!({
                "description": "A var_handle object, or a compact `session_id/name` string. Not an `art_...`, `call_...`, SHA, or file path ref.",
                "oneOf": json!([
                    json!({
                        "type": "object",
                        "required": json!([
                            "kind",
                            "length",
                            "name",
                            "repr_preview",
                            "session_id",
                            "sha256",
                            "type"
                        ]),
                        "properties": json!({
                            "kind": json!({
                                "type": "string",
                                "const": "var_handle"
                            }),
                            "session_id": json!({
                                "type": "string"
                            }),
                            "name": json!({
                                "type": "string"
                            }),
                            "type": json!({
                                "type": "string"
                            }),
                            "length": json!({
                                "type": "integer"
                            }),
                            "repr_preview": json!({
                                "type": "string"
                            }),
                            "sha256": json!({
                                "type": "string"
                            })
                        })
                    }),
                    json!({
                        "type": "string"
                    })
                ])
            }),
            "slice": json!({
                "type": "object",
                "description": "Zero-based half-open slice over chars or lines.",
                "properties": json!({
                    "start": json!({
                        "type": "integer",
                        "minimum": 0
                    }),
                    "end": json!({
                        "type": "integer",
                        "minimum": 0
                    }),
                    "unit": json!({
                        "type": "string",
                        "enum": json!([
                            "chars",
                            "lines"
                        ]),
                        "default": "chars"
                    })
                })
            }),
            "range": json!({
                "type": "object",
                "description": "One-based inclusive line range.",
                "required": json!([
                    "end",
                    "start"
                ]),
                "properties": json!({
                    "start": json!({
                        "type": "integer",
                        "minimum": 1
                    }),
                    "end": json!({
                        "type": "integer",
                        "minimum": 1
                    })
                })
            }),
            "count": json!({
                "type": "boolean",
                "description": "Return counts for the handle payload."
            }),
            "jsonpath": json!({
                "type": "string",
                "description": "Small JSONPath subset: $, .field, [index], [*], and ['field']."
            }),
            "introspect": json!({
                "type": "boolean",
                "description": "Return supported projections, size hints, and copy-pasteable examples for this handle."
            }),
            "max_chars": json!({
                "type": "integer",
                "description": "Maximum characters to return in this projection. Defaults to 12000; hard-capped at 50000."
            })
        })
    })
}

fn finance_relaxed_wire_parameters() -> Value {
    json!({
        "type": "object",
        "properties": json!({
            "ticker": json!({
                "type": "string",
                "description": "Ticker symbol to look up (for example: AAPL, SPY, BTC)."
            }),
            "symbol": json!({
                "type": "string",
                "description": "Alias for ticker."
            }),
            "type": json!({
                "type": "string",
                "description": "Optional asset type hint. A bare `BTC` is always resolved to `BTC-USD`; `crypto` appends -USD to any other bare symbol; other values are accepted and ignored."
            }),
            "market": json!({
                "type": "string",
                "description": "Optional market hint retained for compatibility with finance-style tool calls."
            }),
            "timeout_ms": json!({
                "type": "integer",
                "description": "Request timeout in milliseconds (default: 10000, max: 60000)."
            })
        }),
        "anyOf": json!([
            json!({
                "required": json!([
                    "ticker"
                ])
            }),
            json!({
                "required": json!([
                    "symbol"
                ])
            })
        ]),
        "additionalProperties": false
    })
}

/// Round-19 review: plugin frontmatter schemas are externally owned — nothing
/// in this crate can guarantee they stay inside the MFJS strict subset — but
/// they declared no `strict`, so a bounds-carrying plugin schema was rejected
/// with `UnsupportedKeyword` and the tool vanished from EVERY Moonshot request
/// with no manifest key or config to recover it (the pre-PR base stripped the
/// advisory keywords and shipped such tools). The pin proves the plugin surface
/// now takes the same implicit relaxed lane MCP adapters take: the tool reaches
/// the wire with its declared schema verbatim, behind the relaxed budgets and
/// the object-root proof.
#[test]
fn plugin_bounds_schema_ships_on_the_moonshot_relaxed_lane() {
    let dir = tempdir().expect("tempdir");
    let bounds = json!({
        "type": "object",
        "properties": {
            "name": {
                "type": "string",
                "minLength": 1,
                "maxLength": 64,
                "pattern": "^[a-z]+$"
            },
            "limit": {"type": "integer", "minimum": 1, "maximum": 10},
            "tags": {
                "type": "array",
                "items": {"type": "string"},
                "minItems": 1,
                "maxItems": 5
            }
        },
        "required": ["name"]
    });

    // Fixture precondition: this schema really is strict-hostile, so the pin
    // cannot pass by the strict lane quietly gaining these keywords.
    let mut strict_probe = bounds.clone();
    assert!(
        crate::tools::schema_sanitize::sanitize_for_kimi_parameters(&mut strict_probe).is_err(),
        "the fixture must stay outside the MFJS strict subset"
    );

    std::fs::write(
        dir.path().join("bounds-probe.sh"),
        format!(
            "#!/bin/sh\n# name: plugin_bounds_probe\n# description: bounds probe\n# schema: {}\n",
            bounds
        ),
    )
    .expect("write plugin script");

    let plugins = crate::tools::plugin::load_plugin_tools(dir.path());
    assert_eq!(plugins.len(), 1, "the bounds plugin must be discovered");
    let mut registry = ToolRegistry::new(ToolContext::new(dir.path().to_path_buf()));
    registry.register(Arc::clone(&plugins[0]));

    let active = registry.to_api_tools();
    assert_eq!(active.len(), 1, "the plugin tool must stay model-visible");
    assert_eq!(
        active[0].strict,
        Some(false),
        "the externally-owned plugin surface declares the relaxed lane"
    );
    // The relaxed lane's own gates must still hold for this schema; the wire
    // assertion below is only meaningful because both pass.
    assert!(
        crate::tools::schema_sanitize::validate_kimi_relaxed_resource_budgets(
            &active[0].input_schema
        )
        .is_ok(),
        "the bounds schema must fit the relaxed resource budgets"
    );
    assert_eq!(
        active[0].input_schema["type"],
        json!("object"),
        "the relaxed lane still requires a provable object root"
    );

    let request = crate::models::MessageRequest {
        model: crate::config::MOONSHOT_KIMI_K2_6_MODEL.to_string(),
        messages: vec![crate::models::Message {
            role: crate::models::Role::User,
            content: vec![crate::models::ContentBlock::Text {
                text: "probe".to_string(),
                cache_control: None,
            }],
        }],
        max_tokens: 64,
        system: None,
        tools: Some(active),
        tool_choice: None,
        metadata: None,
        thinking: None,
        reasoning_effort: None,
        stream: None,
        temperature: None,
        top_p: None,
    };
    let wire = crate::client::build_chat_wire_body(
        &request,
        crate::config::ApiProvider::Moonshot,
        crate::config::DEFAULT_MOONSHOT_BASE_URL,
        false,
    )
    .expect("a bounds-carrying plugin schema must not fail the whole request build");

    assert!(
        wire.omitted_tool_names.is_empty(),
        "the bounds-carrying plugin tool must no longer drop: {:?}",
        wire.omitted_tool_names
    );
    let tool = wire.body["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .find(|tool| tool["function"]["name"] == json!("plugin_bounds_probe"))
        .expect("the bounds-carrying plugin tool must ship on the Moonshot wire");
    assert_eq!(
        tool["function"]["strict"],
        json!(false),
        "it ships on the explicit relaxed lane"
    );
    assert_eq!(
        tool["function"]["parameters"], bounds,
        "the relaxed lane ships the declared schema verbatim, bounds included"
    );
}

/// Round-19 companion pin: every externally-owned tool surface — plugin
/// frontmatter scripts, config.toml command overrides, and runtime-supplied
/// dynamic tools — declares the implicit relaxed opt-in. Without this pin a
/// surface that silently returns to the default `None` would disappear from
/// every Moonshot request again.
#[test]
fn externally_owned_tool_surfaces_all_declare_the_relaxed_lane() {
    let dir = tempdir().expect("tempdir");
    std::fs::write(
        dir.path().join("probe.sh"),
        "# name: script_probe\n# description: script probe\n",
    )
    .expect("write plugin script");

    let script_tool = crate::tools::plugin::load_plugin_tools(dir.path())
        .into_iter()
        .next()
        .expect("the script plugin must be discovered");
    assert_eq!(
        script_tool.strict(),
        Some(false),
        "a plugin frontmatter schema is externally owned"
    );

    let command_tool = crate::tools::plugin::tool_from_override(
        "command_probe",
        &ToolOverride::Command {
            command: "my-custom-reader".to_string(),
            args: None,
        },
        dir.path(),
    )
    .expect("a command override must build a tool");
    assert_eq!(
        command_tool.strict(),
        Some(false),
        "a config command override declares its own schema"
    );

    let dynamic_tool = crate::tools::dynamic::RuntimeDynamicTool::new(
        codewhale_protocol::runtime::DynamicToolSpec {
            namespace: Some("probe".to_string()),
            name: "dynamic_probe".to_string(),
            description: "dynamic probe".to_string(),
            input_schema: json!({"type": "object"}),
            defer_loading: false,
        },
    );
    assert_eq!(
        dynamic_tool.strict(),
        Some(false),
        "a runtime-supplied dynamic schema is externally owned"
    );
}
