use super::{
    CODE_EXECUTION_DESCRIPTION, DEFAULT_ACTIVE_NATIVE_TOOLS,
    allowlist_is_native_file_and_shell_only, apply_mcp_tool_deferral, apply_native_tool_deferral,
    apply_registry_first_shell_guidance, build_model_tool_catalog_with_surface,
    default_synthetic_catalog_tool_names, ensure_advanced_tooling, execute_tool_search_with_cache,
    initial_active_tools, is_synthetic_catalog_tool, remove_toolbox_drops,
    render_toolbox_eviction_notes, tool_matches_any_rule, touch_cached_tool_after_execution,
};
use crate::core::session::ToolActivationCache;
use crate::models::Tool;
use crate::tui::app::AppMode;
use serde_json::json;
use std::collections::{BTreeSet, HashSet};

fn tool(name: &str) -> Tool {
    Tool {
        tool_type: None,
        name: name.to_string(),
        description: format!("{name} test tool"),
        input_schema: json!({"type": "object", "properties": {}}),
        allowed_callers: None,
        defer_loading: None,
        input_examples: None,
        strict: None,
        cache_control: None,
    }
}

#[tokio::test]
async fn forkguard_live_native_availability_preserves_static_denials() {
    use crate::tools::spec::{ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct LiveTool(&'static str, Arc<AtomicBool>);

    #[async_trait::async_trait]
    impl ToolSpec for LiveTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "availability fixture"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({"type":"object"})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        fn runtime_availability(&self) -> Option<bool> {
            Some(self.1.load(Ordering::SeqCst))
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            _: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::success("executed"))
        }
    }

    struct StaticReadTool(&'static str);

    #[async_trait::async_trait]
    impl ToolSpec for StaticReadTool {
        fn name(&self) -> &str {
            self.0
        }
        fn description(&self) -> &str {
            "static read fixture"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({"type":"object"})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            _: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::success("executed"))
        }
    }

    let ready = Arc::new(AtomicBool::new(false));
    let dir = tempfile::tempdir().unwrap();
    let mut registry = crate::tools::ToolRegistry::new(ToolContext::new(dir.path().to_path_buf()));
    for name in ["live_tool", "denied_tool", "outside_command"] {
        registry.register(Arc::new(LiveTool(name, ready.clone())));
    }
    let mut deferred_first = tool("a_static");
    let mut deferred_last = tool("z_static");
    deferred_first.defer_loading = Some(true);
    deferred_last.defer_loading = Some(true);
    let mut policy = super::ToolSurfacePolicy::new(
        registry,
        Some(vec![
            deferred_first,
            tool("live_tool"),
            deferred_last,
            tool("denied_tool"),
            tool("outside_command"),
        ]),
        AppMode::Agent,
        &HashSet::new(),
        &[],
        false,
        crate::config::ToolSchemaPolicy::Auto,
        Some(vec![
            "a_static".into(),
            "live_tool".into(),
            "z_static".into(),
            "denied_tool".into(),
        ]),
        Some(vec!["denied_tool".into()]),
        None,
        crate::tui::approval::ApprovalMode::Suggest,
    );
    let mut catalog = std::mem::take(&mut policy.catalog);
    let mut active = std::mem::take(&mut policy.active_names);
    let mut fallback = policy.initial_live_fallback.take();
    let cache = ToolActivationCache::default();
    let names = |catalog: &[Tool]| {
        catalog
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(names(&catalog), ["a_static", "z_static"]);
    assert_eq!(active, HashSet::from(["a_static".into()]));
    assert!(
        policy
            .registry
            .execute_full("live_tool", json!({}))
            .await
            .is_err()
    );
    ready.store(true, Ordering::SeqCst);
    assert!(policy.refresh_native_tools(
        &mut catalog,
        &mut active,
        &cache,
        AppMode::Agent,
        &mut fallback
    ));
    assert_eq!(names(&catalog), ["a_static", "live_tool", "z_static"]);
    assert_eq!(active, HashSet::from(["live_tool".into()]));
    assert!(policy.denies_tool("denied_tool"));
    assert!(!policy.passes_allow_list("outside_command"));
    assert!(!policy.native_tool_unavailable("live_tool", &json!({}), &catalog));
    assert_eq!(
        policy
            .registry
            .execute_full("live_tool", json!({}))
            .await
            .unwrap()
            .content,
        "executed"
    );
    ready.store(false, Ordering::SeqCst);
    assert!(policy.native_tool_unavailable("live_tool", &json!({}), &catalog));
    assert!(
        policy
            .registry
            .execute_full("live_tool", json!({}))
            .await
            .is_err()
    );
    assert!(policy.refresh_native_tools(
        &mut catalog,
        &mut active,
        &cache,
        AppMode::Agent,
        &mut fallback
    ));
    assert_eq!(names(&catalog), ["a_static", "z_static"]);
    assert_eq!(active, HashSet::from(["a_static".into()]));

    // Hidden compatibility aliases must inherit the canonical host tool's
    // live availability; otherwise `Bash`/`read_file` bypass an unavailable
    // host `bash`/`read` implementation.
    let mut registry = crate::tools::ToolRegistry::new(ToolContext::new(dir.path().to_path_buf()));
    registry.register(Arc::new(LiveTool("bash", ready.clone())));
    let policy = super::ToolSurfacePolicy::new(
        registry,
        Some(vec![tool("bash")]),
        AppMode::Agent,
        &HashSet::new(),
        &[],
        false,
        crate::config::ToolSchemaPolicy::Auto,
        None,
        None,
        None,
        crate::tui::approval::ApprovalMode::Suggest,
    );
    assert!(
        policy.native_tool_unavailable("Bash", &json!({}), &policy.catalog),
        "hidden Bash alias must see canonical bash as unavailable"
    );
    ready.store(true, Ordering::SeqCst);
    let policy = super::ToolSurfacePolicy::new(
        {
            let mut registry =
                crate::tools::ToolRegistry::new(ToolContext::new(dir.path().to_path_buf()));
            registry.register(Arc::new(LiveTool("bash", ready.clone())));
            registry
        },
        Some(vec![tool("bash")]),
        AppMode::Agent,
        &HashSet::new(),
        &[],
        false,
        crate::config::ToolSchemaPolicy::Auto,
        None,
        None,
        None,
        crate::tui::approval::ApprovalMode::Suggest,
    );
    assert!(
        !policy.native_tool_unavailable("Bash", &json!({}), &policy.catalog),
        "hidden Bash alias can run while canonical bash is available"
    );
    ready.store(false, Ordering::SeqCst);

    // A live eager shell becoming available must leave Plan's ordinary
    // deferred fallback on the wire while the shell is hidden by that mode.
    let mut registry = crate::tools::ToolRegistry::new(ToolContext::new(dir.path().to_path_buf()));
    registry.register(Arc::new(LiveTool("bash", ready.clone())));
    registry.register(Arc::new(StaticReadTool("a_static")));
    let mut deferred = tool("a_static");
    deferred.defer_loading = Some(true);
    let mut policy = super::ToolSurfacePolicy::new(
        registry,
        Some(vec![deferred, tool("bash")]),
        AppMode::Plan,
        &HashSet::new(),
        &[],
        false,
        crate::config::ToolSchemaPolicy::Auto,
        Some(vec!["a_static".into(), "bash".into()]),
        None,
        None,
        crate::tui::approval::ApprovalMode::Suggest,
    );
    let mut catalog = std::mem::take(&mut policy.catalog);
    let mut active = std::mem::take(&mut policy.active_names);
    let mut fallback = policy.initial_live_fallback.take();
    ready.store(true, Ordering::SeqCst);
    assert!(policy.refresh_native_tools(
        &mut catalog,
        &mut active,
        &cache,
        AppMode::Plan,
        &mut fallback
    ));
    let plan = super::mode_visible_catalog(&catalog, AppMode::Plan, &policy.registry);
    assert_eq!(
        names(&super::active_tools_for_step(&plan, &active)),
        ["a_static"]
    );
    assert!(!policy.refresh_native_tools(
        &mut catalog,
        &mut active,
        &cache,
        AppMode::Agent,
        &mut fallback
    ));
    assert_eq!(
        names(&super::active_tools_for_step(&catalog, &active)),
        ["bash"]
    );
}

#[test]
fn native_availability_alias_and_action_identity_is_exact() {
    use crate::tools::spec::{ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct IdentTool {
        name: &'static str,
        ready: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl ToolSpec for IdentTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "identity availability fixture"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({"type":"object"})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        fn runtime_availability(&self) -> Option<bool> {
            Some(self.ready.load(Ordering::SeqCst))
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            _: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::success("executed"))
        }
    }

    let build_policy = |pairs: &[(&'static str, bool)], offered: &[&str]| {
        let dir = tempfile::tempdir().unwrap();
        let mut registry =
            crate::tools::ToolRegistry::new(ToolContext::new(dir.path().to_path_buf()));
        for (name, ready) in pairs {
            registry.register(Arc::new(IdentTool {
                name,
                ready: Arc::new(AtomicBool::new(*ready)),
            }));
        }
        let tools: Vec<_> = offered.iter().map(|name| tool(name)).collect();
        let policy = super::ToolSurfacePolicy::new(
            registry,
            Some(tools),
            AppMode::Agent,
            &HashSet::new(),
            &[],
            false,
            crate::config::ToolSchemaPolicy::Auto,
            None,
            None,
            None,
            crate::tui::approval::ApprovalMode::Suggest,
        );
        (dir, policy)
    };

    // An unavailable distinct `Bash` identity must not block lowercase `bash`.
    let (_dir, policy) = build_policy(&[("bash", true), ("Bash", false)], &["bash", "Bash"]);
    assert!(
        !policy.native_tool_unavailable("bash", &json!({}), &policy.catalog),
        "unavailable live `Bash` must not block lowercase `bash`"
    );
    assert!(
        policy.native_tool_unavailable("Bash", &json!({}), &policy.catalog),
        "exact unavailable `Bash` stays unavailable"
    );

    // Hidden Bash aliases and case variants inherit canonical `bash`.
    let (_dir, policy) = build_policy(&[("bash", false)], &["bash"]);
    for alias in ["bash", "Bash", "BASH"] {
        assert!(
            policy.native_tool_unavailable(alias, &json!({}), &policy.catalog),
            "unavailable canonical bash must block `{alias}`"
        );
    }

    // File action routing is action-aware for availability.
    let (_dir, policy) = build_policy(&[("read", true), ("write", false)], &["read", "write"]);
    assert!(
        policy.native_tool_unavailable("File", &json!({"action": "write"}), &policy.catalog),
        "unavailable host write must block File action=write"
    );
    assert!(
        policy.native_tool_unavailable("write_file", &json!({}), &policy.catalog),
        "write_file alias must see host write unavailable"
    );
    assert!(
        !policy.native_tool_unavailable("File", &json!({"action": "read"}), &policy.catalog),
        "available host read lets File action=read run"
    );
    assert!(
        !policy.native_tool_unavailable("read_file", &json!({}), &policy.catalog),
        "read_file alias sees available host read"
    );
    assert!(
        !policy.native_tool_unavailable("File", &json!({"action": "edit"}), &policy.catalog),
        "unrelated missing live edit target must not block File action=edit"
    );

    // todo_write replay aliases inherit canonical todo_write availability.
    let todo_aliases = [
        "todo_write",
        "TodoWrite",
        "work_update",
        "todo",
        "checklist_write",
        "checklist_update",
        "TODO_WRITE",
    ];
    let (_dir, policy) = build_policy(&[("todo_write", false)], &["todo_write"]);
    for alias in todo_aliases {
        assert!(
            policy.native_tool_unavailable(alias, &json!({}), &policy.catalog),
            "unavailable todo_write must block `{alias}`"
        );
    }
    let (_dir, policy) = build_policy(&[("todo_write", true)], &["todo_write"]);
    for alias in todo_aliases {
        assert!(
            !policy.native_tool_unavailable(alias, &json!({}), &policy.catalog),
            "available todo_write must allow `{alias}`"
        );
    }
}

#[test]
fn forkguard_preserved_output_activates_only_available_retrieval_schema() {
    use crate::tools::spec::ToolResult;

    let _workshop = crate::tools::large_output_router::active_workshop_test_guard();
    let _lock = crate::artifacts::TEST_ARTIFACT_SESSIONS_GUARD
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    let temporary = tempfile::tempdir().unwrap();
    struct Restore(Option<std::path::PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            crate::artifacts::set_test_artifact_sessions_root(self.0.take());
        }
    }
    let _restore = Restore(crate::artifacts::set_test_artifact_sessions_root(Some(
        temporary.path().join("sessions"),
    )));
    let mut retrieval = tool(super::TOOL_RESULT_RETRIEVAL_NAME);
    retrieval.defer_loading = Some(true);
    let catalog = vec![tool("read"), retrieval];
    let mut active = initial_active_tools(&catalog);
    let mut cache = ToolActivationCache::default();
    assert!(!active.contains(super::TOOL_RESULT_RETRIEVAL_NAME));
    let mut result = ToolResult::success("complete body".repeat(2_000));
    assert!(
        !super::activate_result_dependencies(&catalog, &mut active, &mut cache, &result).changed
    );
    assert!(!active.contains(super::TOOL_RESULT_RETRIEVAL_NAME));
    assert!(
        crate::tools::truncate::preserve_full_output_for_model_context(
            &mut result,
            "activation-call",
            "fetch_url",
            "activation-session",
        )
    );
    assert!(
        result
            .metadata
            .as_ref()
            .unwrap()
            .get("evidence_available")
            .is_none()
    );
    assert!(
        super::activate_result_dependencies(&catalog, &mut active, &mut cache, &result).changed
    );
    assert!(active.contains(super::TOOL_RESULT_RETRIEVAL_NAME));
    assert!(
        super::active_tools_for_step(&catalog, &active)
            .iter()
            .any(|definition| definition.name == super::TOOL_RESULT_RETRIEVAL_NAME)
    );
    // A result dependency must never add a tool removed by the turn's policy.
    let restricted = vec![tool("read")];
    let mut active = initial_active_tools(&restricted);
    let mut cache = ToolActivationCache::default();
    super::activate_result_dependencies(&restricted, &mut active, &mut cache, &result);
    assert!(!active.contains(super::TOOL_RESULT_RETRIEVAL_NAME));
    // Keep the older tool-time evidence-preview contract as well.
    let legacy = ToolResult::success("preview").with_metadata(json!({"evidence_available": true}));
    let mut active = initial_active_tools(&catalog);
    let mut cache = ToolActivationCache::default();
    assert!(
        super::activate_result_dependencies(&catalog, &mut active, &mut cache, &legacy).changed
    );
    assert!(active.contains(super::TOOL_RESULT_RETRIEVAL_NAME));
}

/// `code_execution` writes the script to a tempdir and runs it as a plain
/// child process in the workspace — no seccomp, no jail, no container. The
/// description is model-facing, so calling it a sandbox would tell the model
/// it has isolation the runtime never provides.
#[test]
fn code_execution_description_does_not_claim_process_sandboxing() {
    assert!(CODE_EXECUTION_DESCRIPTION.contains("local Python interpreter"));
    assert!(!CODE_EXECUTION_DESCRIPTION.contains("sandbox"));
}

/// The published synthetic-name list and the predicate that classifies a
/// catalog entry as synthetic must agree. A name that appears in the list
/// but is not classified synthetic would let the request projection report
/// a provenance the engine itself disputes.
#[test]
fn published_synthetic_names_agree_with_the_synthetic_predicate() {
    let names = default_synthetic_catalog_tool_names();
    assert!(!names.is_empty());
    for name in &names {
        assert!(
            is_synthetic_catalog_tool(name),
            "'{name}' is published as synthetic but the predicate disagrees"
        );
    }
    let mut sorted = names.clone();
    sorted.sort();
    sorted.dedup();
    assert_eq!(names, sorted, "the list must be sorted and deduplicated");

    // MCP names resolve through the real pool, so they are deliberately
    // absent here even though the predicate accepts them.
    assert!(!names.iter().any(|name| name.starts_with("mcp_")));

    // `multi_tool_use.parallel` is a call name, never a catalog entry, so
    // it has no catalog provenance and must not be published as synthetic.
    assert!(
        !names
            .iter()
            .any(|name| name == super::MULTI_TOOL_PARALLEL_NAME)
    );
}

#[test]
fn first_turn_surface_is_stable_across_plan_work_and_full_access() {
    assert_eq!(
        DEFAULT_ACTIVE_NATIVE_TOOLS,
        &["read", "write", "edit", "bash", "agent", "todo_write"]
    );
    let expected = [
        "agent",
        "bash",
        "edit",
        "read",
        "todo_write",
        "tool_search",
        "write",
    ]
    .into_iter()
    .map(str::to_string)
    .collect::<BTreeSet<_>>();
    for mode in [AppMode::Plan, AppMode::Agent] {
        let mut catalog = [
            "read",
            "write",
            "edit",
            "bash",
            "agent",
            "todo_write",
            "Git",
            "Run",
            "tasks",
            "load_skill",
        ]
        .into_iter()
        .map(tool)
        .collect::<Vec<_>>();
        let always_load = HashSet::new();
        apply_native_tool_deferral(&mut catalog, &always_load);
        ensure_advanced_tooling(&mut catalog, mode, &always_load);
        let active = initial_active_tools(&catalog)
            .into_iter()
            .collect::<BTreeSet<_>>();
        assert_eq!(active, expected, "{mode:?}");
    }
}

#[test]
fn mcp_tools_are_searchable_not_eager_in_every_mode() {
    for mode in [AppMode::Plan, AppMode::Agent] {
        let mut catalog = vec![tool("read_mcp_resource"), tool("mcp_acme_lookup")];
        apply_mcp_tool_deferral(&mut catalog, mode, &HashSet::new());
        assert!(
            catalog
                .iter()
                .all(|definition| definition.defer_loading == Some(true)),
            "{mode:?}: {catalog:?}"
        );
    }
}

#[test]
fn cache_eviction_does_not_hide_a_tool_that_became_eager() {
    let mut catalog = vec![tool("promoted")];
    catalog[0].defer_loading = Some(true);
    let mut cache = ToolActivationCache::default();
    cache.activate(&catalog, &["promoted".to_string()]);

    catalog[0].defer_loading = Some(false);
    let mut active = initial_active_tools(&catalog);
    let removals = cache.revalidate(&catalog);
    remove_toolbox_drops(&mut active, removals.dropped_names().map(str::to_string));

    assert!(active.contains("promoted"));
    assert_eq!(cache.names().count(), 0);
    // The promotion is not an unavailability: reporting it as gone would be
    // a false statement, so neither removal bucket may name it.
    assert!(removals.stale.is_empty());
    assert!(removals.bounds_evicted.is_empty());
}

#[test]
fn forkguard_cached_execution_keeps_every_activation_without_granting_uncached_names() {
    // Pinvou fork: the toolbox bounds are disabled, so activating a ninth
    // deferred tool no longer displaces the least-recently-used entry. The
    // recency touch and the uncached-name guarantee are unchanged.
    let catalog = (0..=8)
        .map(|index| {
            let mut definition = tool(&format!("deferred-{index}"));
            definition.defer_loading = Some(true);
            definition
        })
        .collect::<Vec<_>>();
    let mut cache = ToolActivationCache::default();
    let first = (0..8)
        .map(|index| format!("deferred-{index}"))
        .collect::<Vec<_>>();
    let mut active = HashSet::new();
    let delta = cache.activate(&catalog, &first);
    active.extend(delta.admitted);

    assert!(
        touch_cached_tool_after_execution(&catalog, &mut active, &mut cache, "deferred-0").changed
    );
    let delta = cache.activate(&catalog, &["deferred-8".to_string()]);
    remove_toolbox_drops(&mut active, delta.dropped_names().map(str::to_string));
    active.extend(delta.admitted);
    assert_eq!(cache.names().count(), 9);
    assert!(cache.names().any(|name| name == "deferred-0"));
    assert!(cache.names().any(|name| name == "deferred-1"));

    assert!(
        !touch_cached_tool_after_execution(&catalog, &mut active, &mut cache, "never-activated")
            .changed
    );
    assert!(!active.contains("never-activated"));
}

#[test]
fn searching_for_an_eager_tool_is_not_reported_as_cache_rejected() {
    let mut catalog = vec![tool("read")];
    catalog[0].defer_loading = Some(false);
    let mut active = initial_active_tools(&catalog);
    let mut cache = ToolActivationCache::default();

    let result = execute_tool_search_with_cache(
        super::TOOL_SEARCH_NAME,
        &json!({"query": "read"}),
        &catalog,
        &mut active,
        &mut cache,
        None,
    )
    .expect("tool search should succeed");

    let metadata = result.metadata.expect("search metadata");
    assert_eq!(metadata["tool_references"], json!([]));
    assert_eq!(metadata["unavailable_tool_references"], json!([]));
    assert!(active.contains("read"));
    assert_eq!(cache.names().count(), 0);
}

#[test]
fn allow_and_deny_rules_cover_visible_and_hidden_compat_aliases_symmetrically() {
    for family in [
        &["read", "read_file"][..],
        &["write", "write_file"][..],
        &["edit", "edit_file"][..],
        &["bash", "Bash", "exec_shell"][..],
    ] {
        for rule in family {
            let rules = vec![(*rule).to_string()];
            for tool_name in family {
                assert!(
                    tool_matches_any_rule(&rules, tool_name),
                    "rule {rule:?} should cover alias {tool_name:?}"
                );
            }
        }
    }

    assert!(tool_matches_any_rule(&["exec_shell*".to_string()], "bash"));
    assert!(tool_matches_any_rule(
        &["exec_shell*".to_string()],
        "exec_shell_wait"
    ));
    for primitive in ["read", "write", "edit"] {
        assert!(tool_matches_any_rule(&["File".to_string()], primitive));
    }
    assert!(!tool_matches_any_rule(&["read".to_string()], "write"));
}

#[test]
fn native_file_and_shell_allowlist_can_skip_mcp_startup() {
    let native = ["bash", "read", "write", "edit"].map(str::to_string);
    assert!(allowlist_is_native_file_and_shell_only(Some(&native)));
    assert!(!allowlist_is_native_file_and_shell_only(None));
}

#[test]
fn unknown_and_wildcard_allowlists_keep_mcp_startup() {
    for rule in ["mcp_github_list_prs", "mcp_*", "m*", "*", "other_tool"] {
        assert!(
            !allowlist_is_native_file_and_shell_only(Some(&[rule.to_string()])),
            "{rule} may admit an MCP-backed tool"
        );
    }
}

#[test]
fn compact_surface_keeps_the_exact_eager_agent_head() {
    let catalog = build_model_tool_catalog_with_surface(
        ["read", "write", "edit", "bash", "agent", "todo_write"]
            .into_iter()
            .map(tool)
            .collect(),
        Vec::new(),
        AppMode::Agent,
        &HashSet::new(),
        crate::model_profile::ToolSurfaceBudget::Compact,
    );

    assert_eq!(
        catalog
            .iter()
            .find(|definition| definition.name == "agent")
            .and_then(|definition| definition.defer_loading),
        Some(false)
    );
}

#[test]
fn registry_first_guidance_does_not_expand_contract_bash_schema_text() {
    let mut catalog = vec![tool("bash")];
    let description = catalog[0].description.clone();

    apply_registry_first_shell_guidance(&mut catalog);

    assert_eq!(catalog[0].description, description);
}

/// Boot-window status (#588): while MCP servers are still connecting, a miss
/// must read as "not yet", not "absent". The result therefore carries the
/// connecting server names and the retry contract.
#[test]
fn booting_search_result_names_the_still_connecting_servers() {
    let catalog = vec![tool("read")];
    let mut active = initial_active_tools(&catalog);
    let mut cache = ToolActivationCache::default();
    let connecting = vec!["canva_mcp".to_string(), "qcc-company".to_string()];

    let result = execute_tool_search_with_cache(
        super::TOOL_SEARCH_NAME,
        &json!({"query": "make pptx"}),
        &catalog,
        &mut active,
        &mut cache,
        Some(&connecting),
    )
    .expect("tool search should succeed");

    let payload: serde_json::Value =
        serde_json::from_str(&result.content).expect("payload is JSON");
    assert_eq!(payload["mcp_boot"]["status"], "connecting");
    assert_eq!(
        payload["mcp_boot"]["servers_pending"],
        json!(["canva_mcp", "qcc-company"])
    );
    let note = payload["mcp_boot"]["note"].as_str().expect("retry note");
    assert!(
        note.contains("still connecting") && note.contains("again"),
        "the note must state the boot window and the retry contract: {note}"
    );
    let metadata = result.metadata.expect("search metadata");
    assert_eq!(
        metadata["mcp_boot"]["servers_pending"],
        payload["mcp_boot"]["servers_pending"]
    );
}

/// A settled boot must keep the exact legacy result shape: no booting block
/// when no status is passed, and none for an empty connecting list either —
/// an empty list means everything settled, so "still connecting" would be a
/// lie.
#[test]
fn settled_search_result_carries_no_booting_block() {
    let catalog = vec![tool("read")];
    for status in [None, Some(&[] as &[String])] {
        let mut active = initial_active_tools(&catalog);
        let mut cache = ToolActivationCache::default();

        let result = execute_tool_search_with_cache(
            super::TOOL_SEARCH_NAME,
            &json!({"query": "read"}),
            &catalog,
            &mut active,
            &mut cache,
            status,
        )
        .expect("tool search should succeed");

        let payload: serde_json::Value =
            serde_json::from_str(&result.content).expect("payload is JSON");
        assert!(
            payload.get("mcp_boot").is_none(),
            "a settled boot must not attach a booting block: {payload}"
        );
    }
}
/// A search after the catalog shrank must report the dropped activation under
/// the unavailable vocabulary — the eviction note's "re-search to
/// re-activate" contract would be a false promise for a tool that is gone
/// from the catalog.
#[test]
fn search_reports_catalog_stale_evictions_as_unavailable_not_evicted() {
    let catalog_v1: Vec<Tool> = (0..3)
        .map(|index| {
            let mut definition = tool(&format!("deferred-{index}"));
            definition.defer_loading = Some(true);
            definition
        })
        .collect();
    let mut active = initial_active_tools(&catalog_v1);
    let mut cache = ToolActivationCache::default();
    execute_tool_search_with_cache(
        super::TOOL_SEARCH_NAME,
        &json!({"query": "deferred", "max_results": 8}),
        &catalog_v1,
        &mut active,
        &mut cache,
        None,
    )
    .expect("first search should succeed");
    assert_eq!(
        cache.names().count(),
        3,
        "premise: the first search must admit all three deferred tools into the cache — the \
         initial_active_tools empty-scan fallback already put deferred-0 into the active set \
         before any search ran, so the active-set assert below is vacuous and only the cache \
         proves admission"
    );
    assert!(active.contains("deferred-0"));

    let catalog_v2: Vec<Tool> = catalog_v1
        .into_iter()
        .filter(|definition| definition.name != "deferred-0")
        .collect();
    let second = execute_tool_search_with_cache(
        super::TOOL_SEARCH_NAME,
        &json!({"query": "^deferred-1", "match": "regex"}),
        &catalog_v2,
        &mut active,
        &mut cache,
        None,
    )
    .expect("second search should succeed");
    let payload: serde_json::Value =
        serde_json::from_str(&second.content).expect("payload is JSON");
    let unavailable = payload["unavailable_tool_references"]
        .as_array()
        .expect("unavailable references");
    let stale_entry = unavailable
        .iter()
        .find(|reference| reference["tool_name"] == "deferred-0")
        .expect("the stale eviction must be reported");
    assert_eq!(
        stale_entry["reason"],
        super::TOOLBOX_CATALOG_SHRINK_REASON,
        "the stale reason must be the catalog-shrink one, not the bounds one: {stale_entry}"
    );
    assert!(
        payload.get("evicted_tool_references").is_none() && payload.get("toolbox_note").is_none(),
        "a staleness eviction is not a bounds eviction: {payload}"
    );
    assert!(!active.contains("deferred-0"));
    let metadata = second.metadata.expect("search metadata");
    assert!(
        metadata["unavailable_tool_references"]
            .as_array()
            .expect("metadata unavailable references")
            .iter()
            .any(|reference| reference["tool_name"] == "deferred-0")
    );
}

/// A cached tool promoted to eager stays directly callable: the search that
/// forgets the cache entry must not report it as unavailable or evicted —
/// the same request already carries its schema in the tools head, so both
/// vocabularies would be false statements.
#[test]
fn search_does_not_report_an_eager_promotion_as_unavailable() {
    let mut catalog = vec![tool("promoted")];
    catalog[0].defer_loading = Some(true);
    let mut active = initial_active_tools(&catalog);
    let mut cache = ToolActivationCache::default();
    execute_tool_search_with_cache(
        super::TOOL_SEARCH_NAME,
        &json!({"query": "^promoted", "match": "regex"}),
        &catalog,
        &mut active,
        &mut cache,
        None,
    )
    .expect("first search should succeed");
    assert_eq!(
        cache.names().count(),
        1,
        "premise: the first search must activate the tool into the cache — the active set \
         already contains it via the initial_active_tools fallback, so only the cache proves \
         admission"
    );
    assert!(active.contains("promoted"));

    catalog[0].defer_loading = Some(false);
    let second = execute_tool_search_with_cache(
        super::TOOL_SEARCH_NAME,
        &json!({"query": "^promoted", "match": "regex"}),
        &catalog,
        &mut active,
        &mut cache,
        None,
    )
    .expect("second search should succeed");
    let payload: serde_json::Value =
        serde_json::from_str(&second.content).expect("payload is JSON");
    let unavailable = payload["unavailable_tool_references"]
        .as_array()
        .expect("unavailable references");
    assert!(
        !unavailable
            .iter()
            .any(|reference| reference["tool_name"] == "promoted"),
        "an eager promotion is not an unavailability: {unavailable:?}"
    );
    assert!(
        payload.get("evicted_tool_references").is_none() && payload.get("toolbox_note").is_none(),
        "an eager promotion is not a bounds eviction: {payload}"
    );
    assert!(active.contains("promoted"));
    assert_eq!(cache.names().count(), 0);
}
/// Ride-time netting: a parked note must not name a tool the riding result
/// hands back. Names back in the activation cache — or in the request's
/// active tool set, which a mid-turn MCP catalog refresh can repopulate
/// without re-activating the cache — are dropped from the note, a note
/// emptied by the netting is dropped entirely, and the surviving note keeps
/// its own trigger attribution.
#[test]
fn toolbox_note_rendering_nets_re_admitted_names_at_ride_time() {
    let mut deferred = tool("deferred-x");
    deferred.defer_loading = Some(true);
    let catalog = vec![deferred];
    let mut cache = ToolActivationCache::default();
    cache.activate(&catalog, &["deferred-x".to_string()]);
    // The ride-time catalog: every name below is still served by it, so the
    // notes keep the recovery vocabulary. The gone-name segment drops the
    // name from this catalog on purpose.
    let ride_catalog = vec![tool("deferred-x"), tool("deferred-y"), tool("deferred-z")];

    let note = |trigger, names| crate::core::session::PendingToolboxEviction {
        trigger,
        evicted: names,
    };
    use crate::core::session::ToolboxEvictionTrigger;
    let mut notes = vec![
        note(
            ToolboxEvictionTrigger::TurnStart,
            vec!["deferred-x".to_string(), "deferred-y".to_string()],
        ),
        note(ToolboxEvictionTrigger::Step, vec!["deferred-x".to_string()]),
    ];
    let rendered =
        render_toolbox_eviction_notes(&mut notes, &cache, &HashSet::new(), &ride_catalog)
            .expect("deferred-y is still evicted");
    assert!(
        rendered.contains("deferred-y") && !rendered.contains("deferred-x"),
        "re-admitted names must be netted out of the note: {rendered}"
    );
    assert!(
        rendered.contains("This turn's start evicted"),
        "the surviving note keeps its own trigger attribution: {rendered}"
    );
    assert_eq!(
        rendered
            .matches("evicted tools from the conversation toolbox")
            .count(),
        1,
        "a companion note the netting empties must contribute no prose: {rendered}"
    );

    // A note whose every name is re-admitted is fully absorbed: reporting
    // it would claim a callable tool is uncallable.
    let mut notes = vec![note(
        ToolboxEvictionTrigger::Step,
        vec!["deferred-x".to_string()],
    )];
    assert!(
        render_toolbox_eviction_notes(&mut notes, &cache, &HashSet::new(), &ride_catalog).is_none(),
        "a fully netted note must not ride at all"
    );

    // A name the mid-turn MCP refresh re-advertised into the active set is
    // callable even though the cache no longer holds it: the note must net
    // against the active set too, or it would contradict the next request,
    // which carries the tool.
    let mut active = HashSet::new();
    active.insert("deferred-y".to_string());
    let mut notes = vec![note(
        ToolboxEvictionTrigger::Step,
        vec!["deferred-y".to_string()],
    )];
    assert!(
        render_toolbox_eviction_notes(
            &mut notes,
            &ToolActivationCache::default(),
            &active,
            &ride_catalog,
        )
        .is_none(),
        "an active-set name is callable and must not be declared evicted"
    );
    assert!(
        notes.is_empty(),
        "the render consumes the notes whether or not anything rendered"
    );

    // A name an earlier note in the same ride already named must not be
    // repeated by a later note on the same result: the second mention is
    // redundant prose about the same eviction.
    let mut notes = vec![
        note(
            ToolboxEvictionTrigger::TurnStart,
            vec!["deferred-z".to_string()],
        ),
        note(ToolboxEvictionTrigger::Step, vec!["deferred-z".to_string()]),
    ];
    let rendered =
        render_toolbox_eviction_notes(&mut notes, &cache, &HashSet::new(), &ride_catalog)
            .expect("deferred-z is still evicted");
    assert_eq!(
        rendered.matches("deferred-z").count(),
        1,
        "a name already rendered by an earlier note must not be repeated: {rendered}"
    );
    assert!(
        rendered.contains("This turn's start evicted"),
        "first-note-wins: the surviving mention keeps the earlier note's attribution: {rendered}"
    );
    assert!(
        !rendered.contains("This step evicted"),
        "first-note-wins: the deduped later note contributes no attribution: {rendered}"
    );
    assert!(notes.is_empty());

    // A name that left the catalog between its eviction and this ride can
    // no longer be recovered by a search, so the note must report that
    // truth instead of promising a re-activating search — beside a name
    // the catalog still serves, which keeps the recovery contract.
    let mut gone_catalog = vec![tool("deferred-y")];
    gone_catalog[0].defer_loading = Some(true);
    let mut notes = vec![note(
        ToolboxEvictionTrigger::Step,
        vec!["deferred-y".to_string(), "gone-tool".to_string()],
    )];
    let rendered = render_toolbox_eviction_notes(
        &mut notes,
        &ToolActivationCache::default(),
        &HashSet::new(),
        &gone_catalog,
    )
    .expect("both names are still evicted");
    assert!(
        rendered.contains("no longer callable until a later search re-activates them: deferred-y"),
        "the served name keeps the recovery contract: {rendered}"
    );
    assert!(
        rendered.contains("evicted a tool that has since left the toolbox catalog")
            && rendered.contains("a search can no longer re-activate it: gone-tool"),
        "a catalog-departed name must not be promised a re-activating search: {rendered}"
    );

    // A note whose every name left the catalog renders the unrecoverable
    // sentence alone — never an empty recovery list.
    let mut notes = vec![note(
        ToolboxEvictionTrigger::Step,
        vec!["gone-tool".to_string()],
    )];
    let rendered = render_toolbox_eviction_notes(
        &mut notes,
        &ToolActivationCache::default(),
        &HashSet::new(),
        &gone_catalog,
    )
    .expect("gone-tool is still evicted");
    assert!(
        rendered.contains("evicted a tool that has since left the toolbox catalog")
            && !rendered.contains("no longer callable until a later search"),
        "a fully unrecoverable note must drop the recovery promise: {rendered}"
    );
}

/// Pinvou fork: the toolbox bounds are sentinel-disabled
/// (`TOOL_ACTIVATION_CACHE_MAX_*` are `usize::MAX / 2`), so no activation can
/// ever hit them and the oversize and eviction prose must claim no bound,
/// numeric or otherwise — a bound that never fires is a false statement
/// about the runtime.
#[test]
fn forkguard_toolbox_prose_claims_no_bound_under_the_disabled_sentinel() {
    let reason = super::toolbox_oversize_reason();
    assert_eq!(
        reason,
        "The serialized tool definition could not be measured for admission \
         to the conversation toolbox."
    );
    assert!(
        !reason.chars().any(|ch| ch.is_ascii_digit()),
        "the disabled-sentinel prose must name no numeric bound: {reason}"
    );

    use crate::core::session::ToolboxEvictionTrigger;
    let note =
        super::bounded_toolbox_eviction_note(ToolboxEvictionTrigger::Step, &["x".to_string()]);
    assert_eq!(
        note,
        "This step evicted tools from the conversation toolbox; the evicted tools are \
         no longer callable until a later search re-activates them: x"
    );
    assert!(
        !note.contains("bounded"),
        "the disabled-sentinel note must not claim a bound the fork disabled: {note}"
    );
}

/// The catalog oracle (`tools::registry::tests::every_builtin_schema_…`) walks
/// registry builders, so the two engine-synthesized interpreter tools never
/// pass through it: an MFJS-hostile keyword added to either schema would be
/// dropped from every Moonshot request with no CI signal. Pin both schemas
/// against the exact production strict gate here. The runtime-dependency
/// gates mirror `ensure_advanced_tooling`, so a tool is only pinned on a host
/// where the engine would actually advertise it.
#[test]
fn synthesized_interpreter_tool_schemas_pass_the_moonshot_strict_gate() {
    let mut catalog = build_model_tool_catalog_with_surface(
        Vec::new(),
        Vec::new(),
        AppMode::Agent,
        &HashSet::new(),
        crate::model_profile::ToolSurfaceBudget::Standard,
    );
    ensure_advanced_tooling(&mut catalog, AppMode::Agent, &HashSet::new());
    let strict_gate = |tool: &Tool| {
        let mut schema = tool.input_schema.clone();
        crate::tools::schema_sanitize::sanitize_for_kimi_parameters(&mut schema).unwrap_or_else(
            |error| {
                panic!(
                    "{} schema must survive the Moonshot strict gate: {error:?}",
                    tool.name
                )
            },
        );
    };
    // Floor (round-13 review): with neither interpreter the two arms below
    // both skip and the pin runs zero assertions — a hostile keyword added
    // to either synthesized schema would pass CI on exactly the machine
    // that could have caught it.
    assert!(
        crate::dependencies::resolve_python_interpreter().is_some()
            || crate::dependencies::resolve_node().is_some(),
        "this pin needs at least one interpreter on the host to exercise a synthesized schema; without one it asserts nothing"
    );
    if crate::dependencies::resolve_python_interpreter().is_some() {
        let code_execution = catalog
            .iter()
            .find(|tool| tool.name == super::CODE_EXECUTION_TOOL_NAME)
            .expect("python is available, so code_execution must be synthesized");
        strict_gate(code_execution);
    }
    if crate::dependencies::resolve_node().is_some() {
        let js_execution = catalog
            .iter()
            .find(|tool| tool.name == super::JS_EXECUTION_TOOL_NAME)
            .expect("node is available, so js_execution must be synthesized");
        strict_gate(js_execution);
    }
    // tool_search is synthesized but NOT interpreter-gated: it is always on
    // the Moonshot wire through the explicit `strict:false` relaxed lane,
    // so its gates run unconditionally and a drift to its inline schema
    // fails CI on every host — including interpreter-less runners, which
    // also removes the floor's zero-assertion corner for this tool
    // (round-16 review).
    let tool_search = catalog
        .iter()
        .find(|tool| super::is_tool_search_tool(&tool.name))
        .expect("tool_search is always synthesized");
    assert_eq!(
        tool_search.strict,
        Some(false),
        "tool_search rides the explicit relaxed lane"
    );
    let relaxed_schema = tool_search.input_schema.clone();
    crate::tools::schema_sanitize::validate_kimi_relaxed_resource_budgets(&relaxed_schema)
        .expect("tool_search schema must stay within the relaxed budgets");
    assert!(
        crate::client::moonshot_parameters_prove_object(&relaxed_schema),
        "tool_search schema must keep its provable object root"
    );
}

#[test]
fn plan_catalog_fails_closed_and_exempts_tool_search() {
    use crate::tools::spec::{ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec};
    use std::sync::Arc;

    // Deliberately does NOT override the Plan trait methods: proves the
    // default-false fail-closed behavior for plugin/extra/dynamic tools.
    struct DefaultCapabilityTool {
        name: &'static str,
        capabilities: Vec<ToolCapability>,
    }

    #[async_trait::async_trait]
    impl ToolSpec for DefaultCapabilityTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "default capability fixture"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            self.capabilities.clone()
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            _: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::success("executed"))
        }
    }

    struct ReviewedCapabilityTool {
        name: &'static str,
        capabilities: Vec<ToolCapability>,
        catalog_visible: bool,
        admitted: bool,
    }

    #[async_trait::async_trait]
    impl ToolSpec for ReviewedCapabilityTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "reviewed capability fixture"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({"type": "object", "properties": {}})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            self.capabilities.clone()
        }
        fn plan_mode_catalog_visible(&self) -> bool {
            self.catalog_visible
        }
        fn plan_mode_admits_non_read_only(&self) -> bool {
            self.admitted
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            _: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::success("executed"))
        }
    }

    let dir = tempfile::tempdir().unwrap();
    let mut registry = crate::tools::ToolRegistry::new(ToolContext::new(dir.path().to_path_buf()));
    registry.register(Arc::new(DefaultCapabilityTool {
        name: "plugin_exec",
        capabilities: vec![
            ToolCapability::ExecutesCode,
            ToolCapability::RequiresApproval,
        ],
    }));
    registry.register(Arc::new(DefaultCapabilityTool {
        name: "extra_write",
        capabilities: vec![ToolCapability::WritesFiles],
    }));
    registry.register(Arc::new(DefaultCapabilityTool {
        name: "dynamic_like",
        capabilities: Vec::new(),
    }));
    registry.register(Arc::new(DefaultCapabilityTool {
        name: "extra_read",
        capabilities: vec![ToolCapability::ReadOnly],
    }));
    registry.register(Arc::new(ReviewedCapabilityTool {
        name: "reviewed_visible",
        capabilities: vec![ToolCapability::WritesFiles],
        catalog_visible: true,
        admitted: false,
    }));
    registry.register(Arc::new(ReviewedCapabilityTool {
        name: "reviewed_admit",
        capabilities: vec![ToolCapability::RequiresApproval],
        catalog_visible: false,
        admitted: true,
    }));

    let mut catalog: Vec<_> = [
        "plugin_exec",
        "extra_write",
        "dynamic_like",
        "extra_read",
        "reviewed_visible",
        "reviewed_admit",
        "unregistered_entry",
        super::TOOL_SEARCH_NAME,
        "mcp_session-reader_read_session",
        "mcp_session-reader_create_session",
    ]
    .into_iter()
    .map(tool)
    .collect();
    for entry in &mut catalog {
        entry.defer_loading = Some(true);
    }
    let names = |tools: &[crate::models::Tool]| {
        tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&super::mode_visible_catalog(
            &catalog,
            AppMode::Plan,
            &registry
        )),
        [
            "extra_read",
            "reviewed_visible",
            "reviewed_admit",
            "tool_search",
            "mcp_session-reader_read_session",
        ],
        "unreviewed, unregistered, and write-capable MCP entries must fail closed"
    );
    let visible = super::mode_visible_catalog(&catalog, AppMode::Plan, &registry);
    let all_active: HashSet<String> = catalog.iter().map(|t| t.name.clone()).collect();
    let plan_request = super::active_tools_for_request(
        &visible,
        &all_active,
        false,
        crate::config::ToolSchemaPolicy::Auto,
    )
    .expect("visible plan tools");
    assert_eq!(
        names(&plan_request),
        [
            "extra_read",
            "reviewed_visible",
            "reviewed_admit",
            "tool_search",
            "mcp_session-reader_read_session",
        ]
    );
    assert_eq!(
        names(&super::mode_visible_catalog(
            &catalog,
            AppMode::Agent,
            &registry
        )),
        names(&catalog),
        "Work keeps the full catalog"
    );

    // Search starts from an empty activation set: only visible matches are
    // admitted, never every catalog name the query mentions.
    let mut active = HashSet::new();
    let mut cache = ToolActivationCache::default();
    let search = super::execute_tool_search_in_mode_with_cache(
        super::TOOL_SEARCH_NAME,
        &json!({
            "query": "plugin_exec|extra_write|dynamic_like|extra_read|reviewed_visible|reviewed_admit|unregistered_entry|tool_search|mcp_session-reader_read_session|mcp_session-reader_create_session",
            "match": "regex"
        }),
        &catalog,
        AppMode::Plan,
        &registry,
        &mut active,
        &mut cache,
        None,
    )
    .expect("plan search");
    let rendered = serde_json::to_string(&search).expect("serialize search");
    for hidden in [
        "plugin_exec",
        "extra_write",
        "dynamic_like",
        "unregistered_entry",
        "mcp_session-reader_create_session",
    ] {
        assert!(!rendered.contains(hidden), "{hidden} leaked: {rendered}");
        assert!(!active.contains(hidden), "{hidden} activated in Plan");
    }
    for visible in [
        "extra_read",
        "reviewed_visible",
        "reviewed_admit",
        "mcp_session-reader_read_session",
    ] {
        assert!(rendered.contains(visible), "{visible} missing: {rendered}");
        assert!(active.contains(visible), "{visible} not activated");
    }

    // Default trait methods are fail-closed; visibility and admission are
    // separate opt-ins.
    for name in ["plugin_exec", "extra_write", "dynamic_like"] {
        assert!(
            registry.get(name).is_some_and(|spec| !spec.is_read_only()
                && !spec.plan_mode_catalog_visible()
                && !spec.plan_mode_admits_non_read_only()),
            "{name} must inherit the default-false Plan gates"
        );
    }
    assert!(registry.get("reviewed_visible").is_some_and(|spec| {
        spec.plan_mode_catalog_visible() && !spec.plan_mode_admits_non_read_only()
    }));
    assert!(
        registry
            .get("reviewed_admit")
            .is_some_and(|spec| spec.plan_mode_admits_non_read_only())
    );
}

#[test]
fn plan_catalog_keeps_per_action_read_only_families_visible() {
    let dir = tempfile::tempdir().unwrap();
    let context = crate::tools::spec::ToolContext::new(dir.path().to_path_buf());
    let registry = crate::tools::ToolRegistryBuilder::new()
        .with_file_tools()
        .with_runtime_task_tools()
        .with_harness_tool()
        .with_rlm_tool(None, "test-model".to_string())
        .build(context.clone());
    let catalog = registry.to_api_tools();
    let names = |tools: &[crate::models::Tool]| {
        tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>()
    };
    let visible = super::mode_visible_catalog(&catalog, AppMode::Plan, &registry);
    let visible_names = names(&visible);
    for expected in [
        "tasks",
        "github",
        "automation",
        "send_later",
        "harness",
        "write",
        "edit",
        "read",
    ] {
        assert!(
            visible_names.iter().any(|name| name == expected),
            "Plan must keep {expected} discoverable: {visible_names:?}"
        );
    }
    for family in ["tasks", "github", "automation", "send_later", "harness"] {
        assert!(
            registry.get(family).is_some_and(|spec| {
                spec.plan_mode_catalog_visible() && !spec.plan_mode_admits_non_read_only()
            }),
            "{family} keeps catalog visibility without admitting mutating actions"
        );
    }
    assert!(
        registry
            .get("rlm")
            .is_some_and(|spec| spec.plan_mode_catalog_visible())
    );

    // A fresh Plan turn registers the read-only variants; they stay visible
    // through the normal read-only predicate.
    let fresh_registry = crate::tools::ToolRegistryBuilder::new()
        .with_runtime_read_only_task_tools()
        .build(context);
    let fresh_catalog = fresh_registry.to_api_tools();
    let fresh_visible = super::mode_visible_catalog(&fresh_catalog, AppMode::Plan, &fresh_registry);
    let fresh_names = names(&fresh_visible);
    for expected in ["tasks", "github", "automation", "send_later"] {
        assert!(
            fresh_names.iter().any(|name| name == expected),
            "fresh Plan must keep {expected}: {fresh_names:?}"
        );
    }
}

/// Live-native refresh/fallback in Plan must keep an unreviewed live tool
/// hidden from the Plan view and fall back only to a reviewed visible tool.
#[test]
fn plan_live_refresh_hides_unreviewed_live_tools_and_falls_back_to_visible() {
    use crate::tools::spec::{ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    struct UnreviewedLiveTool {
        name: &'static str,
        ready: Arc<AtomicBool>,
    }

    #[async_trait::async_trait]
    impl ToolSpec for UnreviewedLiveTool {
        fn name(&self) -> &str {
            self.name
        }
        fn description(&self) -> &str {
            "unreviewed live fixture"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({"type": "object"})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ExecutesCode]
        }
        fn runtime_availability(&self) -> Option<bool> {
            Some(self.ready.load(Ordering::SeqCst))
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            _: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::success("executed"))
        }
    }

    struct ReviewedReadTool;

    #[async_trait::async_trait]
    impl ToolSpec for ReviewedReadTool {
        fn name(&self) -> &str {
            "reviewed_read"
        }
        fn description(&self) -> &str {
            "reviewed read fixture"
        }
        fn input_schema(&self) -> serde_json::Value {
            json!({"type": "object"})
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![ToolCapability::ReadOnly]
        }
        async fn execute(
            &self,
            _: serde_json::Value,
            _: &ToolContext,
        ) -> Result<ToolResult, ToolError> {
            Ok(ToolResult::success("executed"))
        }
    }

    let ready = Arc::new(AtomicBool::new(true));
    let dir = tempfile::tempdir().unwrap();
    let mut registry = crate::tools::ToolRegistry::new(ToolContext::new(dir.path().to_path_buf()));
    registry.register(Arc::new(UnreviewedLiveTool {
        name: "live_unreviewed",
        ready: ready.clone(),
    }));
    registry.register(Arc::new(ReviewedReadTool));
    let mut reviewed = tool("reviewed_read");
    reviewed.defer_loading = Some(true);
    let mut live = tool("live_unreviewed");
    live.defer_loading = Some(true);
    let policy = super::ToolSurfacePolicy::new(
        registry,
        Some(vec![reviewed, live]),
        AppMode::Plan,
        &HashSet::new(),
        &[],
        false,
        crate::config::ToolSchemaPolicy::Auto,
        Some(vec!["reviewed_read".into(), "live_unreviewed".into()]),
        None,
        None,
        crate::tui::approval::ApprovalMode::Suggest,
    );
    let names = |tools: &[Tool]| {
        tools
            .iter()
            .map(|tool| tool.name.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        names(&super::mode_visible_catalog(
            &policy.catalog,
            AppMode::Plan,
            &policy.registry
        )),
        ["reviewed_read"]
    );
    assert_eq!(
        names(&policy.active.clone().unwrap_or_default()),
        ["reviewed_read"]
    );
    let cache = ToolActivationCache::default();
    let mut catalog = policy.catalog.clone();
    let mut active = policy.active_names.clone();
    let mut fallback = policy.initial_live_fallback.clone();
    ready.store(false, Ordering::SeqCst);
    assert!(policy.refresh_native_tools(
        &mut catalog,
        &mut active,
        &cache,
        AppMode::Plan,
        &mut fallback
    ));
    assert_eq!(names(&catalog), ["reviewed_read"]);
    assert_eq!(fallback.as_deref(), Some("reviewed_read"));
    ready.store(true, Ordering::SeqCst);
    assert!(policy.refresh_native_tools(
        &mut catalog,
        &mut active,
        &cache,
        AppMode::Plan,
        &mut fallback
    ));
    assert!(names(&catalog).contains(&"live_unreviewed".to_string()));
    assert_eq!(
        names(&super::mode_visible_catalog(
            &catalog,
            AppMode::Plan,
            &policy.registry
        )),
        ["reviewed_read"],
        "re-ready unreviewed live tool must stay hidden from Plan"
    );
    assert_eq!(fallback.as_deref(), Some("reviewed_read"));
    assert_eq!(
        names(&super::active_tools_for_step(
            &super::mode_visible_catalog(&catalog, AppMode::Plan, &policy.registry),
            &active
        )),
        ["reviewed_read"]
    );
}
