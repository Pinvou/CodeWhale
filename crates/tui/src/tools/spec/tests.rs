use super::*;
use serde_json::json;
#[cfg(unix)]
use std::os::unix::fs::symlink;
use tempfile::tempdir;

#[test]
#[cfg(unix)]
fn new_target_through_an_alias_of_another_declared_root_resolves() {
    // Round-43 P2-1: primary/link is a symlink into the attached root
    // (a declared root). Creating link/new.txt — a target that does not
    // exist yet, spelled through the alias — must resolve like the
    // direct attached-root/new.txt spelling: the deepest-existing
    // walk lands under the attached root and the containment check
    // accepts every declared root, not only the workspace pair.
    let temp = tempdir().expect("tempdir");
    let primary = temp.path().join("primary");
    let attached = temp.path().join("attached");
    std::fs::create_dir_all(&primary).expect("primary");
    std::fs::create_dir_all(&attached).expect("attached root");
    let alias = primary.join("link");
    symlink(&attached, &alias).expect("alias into the attached root");

    let context = ToolContext::new(primary.clone())
        .with_workspace_roots(vec![primary.clone(), attached.clone()]);
    let resolved = context
        .resolve_path(alias.join("new.txt").to_str().expect("utf8"))
        .expect("a new target inside a declared root resolves through the alias spelling");
    let normalized = normalize_path(&resolved);
    // R44-2: the expected prefix canonicalizes through the same walk — on
    // macOS the tempdir's /var spelling resolves to /private/var and
    // comparing a canonical result against the raw spelling fails.
    let attached_real = attached.canonicalize().unwrap_or_else(|_| attached.clone());
    assert!(
        normalized.starts_with(normalize_path(&attached_real)),
        "the alias-spelled creation resolves under the attached root: {normalized:?}"
    );

    // The direct spelling resolves to the same containment.
    let direct = context
        .resolve_path(attached.join("new.txt").to_str().expect("utf8"))
        .expect("the direct spelling resolves");
    assert_eq!(normalize_path(&direct), normalized);
}

#[test]
fn test_tool_result_success() {
    let result = ToolResult::success("hello");
    assert!(result.success);
    assert_eq!(result.content, "hello");
    assert!(result.metadata.is_none());
}

#[test]
fn test_tool_result_error() {
    let result = ToolResult::error("something failed");
    assert!(!result.success);
    assert_eq!(result.content, "something failed");
}

#[test]
fn test_tool_result_json() {
    let data = json!({"key": "value"});
    let result = ToolResult::json(&data).unwrap();
    assert!(result.success);
    assert!(result.content.contains("key"));
}

#[test]
fn test_tool_result_with_metadata() {
    let result = ToolResult::success("content").with_metadata(json!({"extra": true}));
    assert!(result.metadata.is_some());
}

#[test]
fn test_tool_context_resolve_path_relative() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    // Create a test file
    let test_file = tmp.path().join("test.txt");
    std::fs::write(&test_file, "test").expect("write");

    let resolved = ctx.resolve_path("test.txt").expect("resolve");
    assert!(resolved.ends_with("test.txt"));
}

#[test]
fn test_tool_context_resolve_path_escape() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    // Try to escape workspace
    let result = ctx.resolve_path("/etc/passwd");
    assert!(result.is_err());
}

#[test]
fn test_tool_context_resolve_path_parent_traversal() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let result = ctx.resolve_path("../escape.txt");
    assert!(result.is_err());
}

#[test]
fn test_tool_context_resolve_path_normalizes_parent() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf());

    let result = ctx.resolve_path("new/../safe.txt");
    assert!(result.is_ok());
}

#[test]
fn test_tool_context_resolve_path_allows_additional_workspace_roots() {
    let workspace = tempdir().expect("workspace tempdir");
    let shared = tempdir().expect("shared root tempdir");
    std::fs::write(shared.path().join("lib.rs"), "// shared\n").expect("write");
    let ctx = ToolContext::new(workspace.path().to_path_buf())
        .with_workspace_roots(vec![shared.path().to_path_buf()]);

    // Existing and not-yet-existing files under an additional root resolve.
    let existing = ctx
        .resolve_path(shared.path().join("lib.rs").to_string_lossy().as_ref())
        .expect("existing file under additional root");
    assert!(existing.ends_with("lib.rs"));
    let created = ctx
        .resolve_path(
            shared
                .path()
                .join("new/dir/file.rs")
                .to_string_lossy()
                .as_ref(),
        )
        .expect("new file under additional root");
    assert!(created.ends_with("file.rs"));

    // A genuine escape is still denied, and the same path is denied when the
    // root set is empty (the historical single-root boundary).
    let escape = ctx.resolve_path("/etc/passwd");
    assert!(matches!(escape, Err(ToolError::PathEscape { .. })));
    let single_root = ToolContext::new(workspace.path().to_path_buf());
    let denied = single_root.resolve_path(shared.path().join("lib.rs").to_string_lossy().as_ref());
    assert!(matches!(denied, Err(ToolError::PathEscape { .. })));
}

#[test]
fn test_tool_context_resolve_path_empty_string_root_stays_fail_closed() {
    // Regression pin: an empty-string root accepted at intake used to reach
    // boundary_roots() as ("", "") — Path::starts_with("") is true for every
    // path, so both containment checks passed and read_file (approval Auto,
    // no prompt in any posture) could read arbitrary filesystem paths.
    let workspace = tempdir().expect("workspace tempdir");
    let ctx = ToolContext::new(workspace.path().to_path_buf())
        .with_workspace_roots(vec![PathBuf::from("")]);

    let escape = ctx.resolve_path("/etc/passwd");
    assert!(
        matches!(escape, Err(ToolError::PathEscape { .. })),
        "an empty-string declared root must not null containment"
    );
    // The primary root still works: the filter drops the poison entry, not
    // the set.
    let inside = workspace.path().join("ok.txt");
    std::fs::write(&inside, "ok").expect("write");
    assert!(ctx.resolve_path(inside.to_string_lossy().as_ref()).is_ok());
}

#[test]
fn forkguard_workspace_roots_resolve_path_spans_attached_roots() {
    let workspace = tempdir().expect("workspace tempdir");
    let attached = tempdir().expect("attached root tempdir");
    std::fs::write(attached.path().join("lib.rs"), "// attached\n").expect("write");
    let ctx = ToolContext::new(workspace.path().to_path_buf())
        .with_workspace_roots(vec![attached.path().to_path_buf()]);

    // Attached root: existing and not-yet-existing targets resolve.
    assert!(
        ctx.resolve_path(attached.path().join("lib.rs").to_string_lossy().as_ref())
            .is_ok()
    );
    assert!(
        ctx.resolve_path(
            attached
                .path()
                .join("new/file.rs")
                .to_string_lossy()
                .as_ref()
        )
        .is_ok()
    );

    // A path outside every root still fails closed.
    assert!(matches!(
        ctx.resolve_path("/etc/passwd"),
        Err(ToolError::PathEscape { .. })
    ));

    // Empty root set = the exact historical single-root boundary: the same
    // attached-root path is rejected.
    let single_root = ToolContext::new(workspace.path().to_path_buf());
    assert!(matches!(
        single_root.resolve_path(attached.path().join("lib.rs").to_string_lossy().as_ref()),
        Err(ToolError::PathEscape { .. })
    ));
}

#[test]
fn forkguard_workspace_roots_relative_target_resolves_against_primary_root() {
    // Execution-layer pin: a relative target joins onto the PRIMARY root
    // even when attached roots exist (ToolContext::resolve_path), never
    // onto an attached root that happens to carry the same name. The
    // approval layers rely on exactly this join.
    let workspace = tempdir().expect("workspace tempdir");
    let attached = tempdir().expect("attached root tempdir");
    std::fs::write(workspace.path().join("note.txt"), "primary").expect("write");
    std::fs::write(attached.path().join("note.txt"), "attached").expect("write");
    let ctx = ToolContext::new(workspace.path().to_path_buf())
        .with_workspace_roots(vec![attached.path().to_path_buf()]);

    let resolved = ctx.resolve_path("note.txt").expect("resolve");
    assert_eq!(
        resolved,
        workspace
            .path()
            .join("note.txt")
            .canonicalize()
            .expect("canonical"),
        "a relative target must resolve against the primary root"
    );
}

#[cfg(unix)]
#[test]
fn test_tool_context_resolve_path_follow_symlinks_spans_additional_roots() {
    let workspace = tempdir().expect("workspace tempdir");
    let shared = tempdir().expect("shared root tempdir");
    let outside = tempdir().expect("outside tempdir");
    symlink(outside.path(), shared.path().join("link-out")).expect("symlink");
    let ctx = ToolContext::new(workspace.path().to_path_buf())
        .with_workspace_roots(vec![shared.path().to_path_buf()])
        .with_follow_symlinks(true);

    // In follow-symlinks mode the symlink's location is the gate; a link
    // inside an additional root is accepted just like one in the primary.
    let resolved = ctx
        .resolve_path(shared.path().join("link-out").to_string_lossy().as_ref())
        .expect("symlink inside additional root");
    assert!(resolved.ends_with("link-out") || resolved == outside.path().canonicalize().unwrap());
}

#[test]
fn test_tool_context_trust_mode() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path().to_path_buf()).with_trust_mode(true);

    // In trust mode, absolute paths should work
    let result = ctx.resolve_path("/tmp");
    assert!(result.is_ok());
}

#[test]
fn tool_context_keeps_execution_state_grouped_and_value_cloned() {
    let mut context = ToolContext::new(".");
    context.auto_approve = true;
    context.state_namespace = "session-a".to_string();

    assert!(context.execution.auto_approve);
    assert_eq!(context.execution.state_namespace, "session-a");

    let mut cloned = context.clone();
    cloned.state_namespace = "session-b".to_string();
    assert_eq!(context.state_namespace, "session-a");
    assert_eq!(cloned.execution.state_namespace, "session-b");
}

#[test]
fn tool_context_top_level_stays_slim_as_services_grow() {
    assert!(
        std::mem::size_of::<ToolContext>()
            <= std::mem::size_of::<PathBuf>() + 2 * std::mem::size_of::<usize>(),
        "ToolContext should contain only the workspace and boxed execution group"
    );
}

/// Issue #29: paths under a user-trusted external directory resolve
/// successfully even though they fall outside the workspace, while
/// untrusted external paths still error with `PathEscape`.
#[test]
fn test_tool_context_trusted_external_path_allows_escape() {
    let workspace = tempdir().expect("workspace tempdir");
    let trusted_root = tempdir().expect("trusted tempdir");
    let trusted_file = trusted_root.path().join("notes.md");
    std::fs::write(&trusted_file, "shared notes").unwrap();

    let ctx = ToolContext::new(workspace.path().to_path_buf()).with_trusted_external_paths(vec![
        trusted_root
            .path()
            .canonicalize()
            .unwrap_or_else(|_| trusted_root.path().to_path_buf()),
    ]);

    let resolved = ctx
        .resolve_path(trusted_file.to_str().unwrap())
        .expect("trusted path should resolve");
    assert!(resolved.ends_with("notes.md"));

    // Path outside workspace AND outside the trust list should still fail.
    let other = tempdir().expect("untrusted tempdir");
    let other_file = other.path().join("secret.md");
    std::fs::write(&other_file, "x").unwrap();
    let err = ctx
        .resolve_path(other_file.to_str().unwrap())
        .expect_err("untrusted path must error");
    assert!(matches!(err, ToolError::PathEscape { .. }));
}

#[test]
#[cfg(unix)]
fn test_tool_context_follow_symlinks_allows_nonexistent_path_under_workspace_symlink() {
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().join("workspace");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&workspace).expect("mkdir workspace");
    std::fs::create_dir_all(outside.join("target")).expect("mkdir outside target");
    symlink(outside.join("target"), workspace.join("linked")).expect("symlink");

    let ctx = ToolContext::new(workspace).with_follow_symlinks(true);
    let resolved = ctx
        .resolve_path("linked/new.txt")
        .expect("path under workspace symlink should resolve");

    let expected = outside
        .join("target")
        .canonicalize()
        .expect("canonical target")
        .join("new.txt");
    assert_eq!(resolved, normalize_path(&expected));
}

#[test]
#[cfg(unix)]
fn test_tool_context_default_mode_rejects_nonexistent_path_under_workspace_symlink() {
    let tmp = tempdir().expect("tempdir");
    let workspace = tmp.path().join("workspace");
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&workspace).expect("mkdir workspace");
    std::fs::create_dir_all(outside.join("target")).expect("mkdir outside target");
    symlink(outside.join("target"), workspace.join("linked")).expect("symlink");

    let ctx = ToolContext::new(workspace);
    let err = ctx
        .resolve_path("linked/new.txt")
        .expect_err("default mode should still reject workspace symlink escapes");

    assert!(matches!(err, ToolError::PathEscape { .. }));
}

fn scoped_authority(roots: &[&str], files: &[&str]) -> ToolAuthorityEnvelope {
    ToolAuthorityEnvelope {
        schema_version: 1,
        owner: "fleet-worker-1".to_string(),
        authority: ToolMutationAuthority::ScopedWrite,
        network_access: None,
        shell: ToolShellAuthority::None,
        verification: ToolVerificationAuthority::None,
        writable_roots: roots.iter().map(|value| (*value).to_string()).collect(),
        writable_files: files.iter().map(|value| (*value).to_string()).collect(),
        coordination_contracts: Vec::new(),
    }
    .normalized()
    .expect("valid test authority")
}

#[test]
fn tool_authority_allows_normal_nonexistent_children_only_inside_scope() {
    let tmp = tempdir().expect("tempdir");
    std::fs::create_dir(tmp.path().join("src")).expect("src");
    let context = ToolContext::new(tmp.path().to_path_buf());
    let authority = scoped_authority(&["src"], &[]);

    assert!(
        authority
            .permits_mutation_path(&context, "src/new/nested.rs")
            .expect("normal nonexistent child")
    );
    assert!(
        !authority
            .permits_mutation_path(&context, "docs/outside.md")
            .expect("ordinary out-of-scope path")
    );
}

#[cfg(unix)]
#[test]
fn tool_authority_rejects_exact_file_symlink_aliases() {
    let tmp = tempdir().expect("tempdir");
    std::fs::create_dir(tmp.path().join("src")).expect("src");
    std::fs::create_dir(tmp.path().join("other")).expect("other");
    std::fs::write(tmp.path().join("other/target.rs"), "outside scope\n").expect("target");
    symlink("../other/target.rs", tmp.path().join("src/alias.rs")).expect("alias");
    let context = ToolContext::new(tmp.path().to_path_buf());
    let authority = scoped_authority(&[], &["src/alias.rs"]);

    let error = authority
        .permits_mutation_path(&context, "src/alias.rs")
        .expect_err("an exact-file claim must not authorize a symlink target")
        .to_string();
    assert!(error.contains("must not traverse symlinks"), "{error}");
}

#[cfg(unix)]
#[test]
fn tool_authority_rejects_claimed_root_and_child_symlink_aliases() {
    let tmp = tempdir().expect("tempdir");
    std::fs::create_dir(tmp.path().join("real")).expect("real");
    symlink("real", tmp.path().join("linked")).expect("linked root");
    let context = ToolContext::new(tmp.path().to_path_buf());
    let claimed_alias = scoped_authority(&["linked"], &[]);
    let claimed_real = scoped_authority(&["real"], &[]);

    for (authority, path) in [
        (&claimed_alias, "linked/new.rs"),
        (&claimed_real, "linked/new.rs"),
    ] {
        let error = authority
            .permits_mutation_path(&context, path)
            .expect_err("symlinked roots and mutation paths must fail closed")
            .to_string();
        assert!(error.contains("must not traverse symlinks"), "{error}");
    }
}

#[test]
fn nested_tool_authority_may_only_narrow_the_outer_cap() {
    let tmp = tempdir().expect("tempdir");
    let outer = scoped_authority(&["src"], &["Cargo.toml"]);
    let narrower = scoped_authority(&["src/parser"], &[]);
    let expansion = scoped_authority(&["docs"], &[]);
    ToolContext::new(tmp.path().to_path_buf())
        .with_tool_authority(outer.clone())
        .unwrap()
        .with_tool_authority(narrower)
        .expect("nested scope may narrow");
    let error = ToolContext::new(tmp.path().to_path_buf())
        .with_tool_authority(outer.clone())
        .unwrap()
        .with_tool_authority(expansion)
        .err()
        .expect("nested scope expansion must fail closed");
    assert!(error.contains("cannot expand"), "{error}");

    let read_only = ToolAuthorityEnvelope {
        schema_version: 1,
        owner: "read-only-child".to_string(),
        authority: ToolMutationAuthority::ReadOnly,
        network_access: None,
        shell: ToolShellAuthority::None,
        verification: ToolVerificationAuthority::None,
        writable_roots: Vec::new(),
        writable_files: Vec::new(),
        coordination_contracts: Vec::new(),
    };
    ToolContext::new(tmp.path().to_path_buf())
        .with_tool_authority(outer.clone())
        .unwrap()
        .with_tool_authority(read_only)
        .expect("read-only always narrows a write cap");

    let shell_expansion = ToolAuthorityEnvelope {
        schema_version: 1,
        owner: "shell-expansion".to_string(),
        authority: ToolMutationAuthority::ReadOnly,
        network_access: None,
        shell: ToolShellAuthority::ReadOnly,
        verification: ToolVerificationAuthority::None,
        writable_roots: Vec::new(),
        writable_files: Vec::new(),
        coordination_contracts: Vec::new(),
    };
    ToolContext::new(tmp.path().to_path_buf())
        .with_tool_authority(outer)
        .unwrap()
        .with_tool_authority(shell_expansion)
        .err()
        .expect("nested authority cannot add a shell cap the outer process lacks");
}

#[test]
fn legacy_v1_authority_envelopes_default_to_shell_none() {
    let authority = ToolAuthorityEnvelope::from_json(
        r#"{"schema_version":1,"owner":"legacy-worker","authority":"read_only"}"#,
    )
    .expect("pre-shell v1 envelope remains readable");
    assert_eq!(authority.shell, ToolShellAuthority::None);
    assert_eq!(authority.verification, ToolVerificationAuthority::None);
}

#[test]
fn headless_fleet_registers_bash_only_when_the_clamped_ceiling_keeps_it() {
    assert!(fleet_exec_shell_enabled(
        true,
        ToolShellAuthority::ReadOnly,
        None
    ));
    assert!(!fleet_exec_shell_enabled(
        true,
        ToolShellAuthority::ReadOnly,
        Some(&["ba*".into()])
    ));
    assert!(!fleet_exec_shell_enabled(
        true,
        ToolShellAuthority::None,
        None
    ));
}

#[test]
fn bounded_verification_is_typed_and_cannot_smuggle_bash_authority() {
    let bounded = ToolAuthorityEnvelope::from_json(
        r#"{"schema_version":1,"owner":"verifier","authority":"read_only","verification":"bounded"}"#,
    )
    .expect("bounded verifier authority");
    assert_eq!(bounded.verification, ToolVerificationAuthority::Bounded);

    let widened = ToolAuthorityEnvelope {
        shell: ToolShellAuthority::ReadOnly,
        ..bounded
    };
    assert!(
        widened.normalized().is_err(),
        "bounded verification and Bash authority are separate, non-composable caps"
    );
}

#[test]
fn read_only_machine_authority_clamps_live_shell_policy() {
    let tmp = tempdir().expect("tempdir");
    let read_only = ToolAuthorityEnvelope {
        schema_version: 1,
        owner: "scout".to_string(),
        authority: ToolMutationAuthority::ReadOnly,
        network_access: Some(true),
        shell: ToolShellAuthority::ReadOnly,
        verification: ToolVerificationAuthority::None,
        writable_roots: Vec::new(),
        writable_files: Vec::new(),
        coordination_contracts: Vec::new(),
    };
    let mut context = ToolContext::new(tmp.path().to_path_buf())
        .with_tool_authority(read_only)
        .expect("read-only authority");

    assert_eq!(context.shell_policy, ShellPolicy::ReadOnly);
    context.set_shell_policy(ShellPolicy::Full);
    assert_eq!(
        context.shell_policy,
        ShellPolicy::ReadOnly,
        "a live mode refresh must not widen the process authority cap"
    );

    let scoped = ToolContext::new(tmp.path().to_path_buf())
        .with_tool_authority(scoped_authority(&["src"], &[]))
        .expect("scoped authority")
        .with_shell_policy(ShellPolicy::Full);
    assert_eq!(scoped.shell_policy, ShellPolicy::None);
}

#[test]
fn process_tool_authority_inherits_into_all_context_constructors() {
    const CHILD_ENV: &str = "CODEWHALE_TEST_PROCESS_TOOL_AUTHORITY_CHILD";
    if std::env::var_os(CHILD_ENV).is_some() {
        let tmp = tempdir().expect("tempdir");
        install_process_tool_authority(ToolAuthorityEnvelope {
            schema_version: 1,
            owner: "fleet-worker-child-process".to_string(),
            authority: ToolMutationAuthority::ReadOnly,
            network_access: None,
            shell: ToolShellAuthority::ReadOnly,
            verification: ToolVerificationAuthority::None,
            writable_roots: Vec::new(),
            writable_files: Vec::new(),
            coordination_contracts: Vec::new(),
        })
        .expect("install process authority once in isolated child");
        let notes = tmp.path().join("notes.md");
        let mcp = tmp.path().join("mcp.json");
        let contexts = [
            ToolContext::new(tmp.path().to_path_buf()),
            ToolContext::with_options(tmp.path().to_path_buf(), false, notes.clone(), mcp.clone()),
            ToolContext::with_auto_approve(tmp.path().to_path_buf(), false, notes, mcp, true),
        ];
        for context in contexts {
            let authority = context
                .tool_authority
                .as_ref()
                .expect("every constructor inherits process authority");
            assert_eq!(authority.owner, "fleet-worker-child-process");
            assert_eq!(authority.authority, ToolMutationAuthority::ReadOnly);
            assert_eq!(context.shell_policy, ShellPolicy::ReadOnly);
        }
        return;
    }

    let output = std::process::Command::new(std::env::current_exe().expect("test binary"))
        .arg("--exact")
        .arg("tools::spec::tests::process_tool_authority_inherits_into_all_context_constructors")
        .arg("--nocapture")
        .env(CHILD_ENV, "1")
        .output()
        .expect("spawn isolated authority test child");
    assert!(
        output.status.success(),
        "child failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn test_required_str() {
    let input = json!({"name": "test", "count": 42});
    assert_eq!(required_str(&input, "name").unwrap(), "test");
    assert!(required_str(&input, "missing").is_err());
    assert!(required_str(&input, "count").is_err()); // not a string
}

#[test]
fn test_optional_str() {
    let input = json!({"name": "test", "count": 7});
    assert_eq!(optional_str(&input, "name").unwrap(), Some("test"));
    assert_eq!(optional_str(&input, "missing").unwrap(), None);
    // An explicit null is the wire spelling of "absent", not a type error.
    assert_eq!(optional_str(&json!({"name": null}), "name").unwrap(), None);
    let err = optional_str(&input, "count").expect_err("a number is not a string");
    let err = err.to_string();
    assert!(
        err.contains("count") && err.contains("number") && err.contains("string"),
        "{err}"
    );
}

#[test]
fn test_required_u64() {
    let input = json!({"count": 42});
    assert_eq!(required_u64(&input, "count").unwrap(), 42);
    assert!(required_u64(&input, "missing").is_err());
}

#[test]
fn test_optional_u64() {
    let input = json!({"count": 42});
    assert_eq!(optional_u64(&input, "count", 0).unwrap(), 42);
    assert_eq!(optional_u64(&input, "missing", 100).unwrap(), 100);
    assert_eq!(
        optional_u64(&json!({"count": null}), "count", 9).unwrap(),
        9
    );
    // A stringy number keeps its default today only because the harness
    // never noticed; it must be an error instead.
    for bad in [json!("42"), json!(-1), json!(2.5), json!([42])] {
        let err = optional_u64(&json!({"count": bad}), "count", 100)
            .expect_err("a non-integer must not fall back to the default")
            .to_string();
        assert!(
            err.contains("count") && err.contains("non-negative integer"),
            "{err}"
        );
    }
}

#[test]
fn test_optional_bool() {
    let input = json!({"flag": true});
    assert!(optional_bool(&input, "flag", false).unwrap());
    assert!(!optional_bool(&input, "missing", false).unwrap());
    assert!(optional_bool(&json!({"flag": null}), "flag", true).unwrap());
    // The whole point: "true" must never become the default `false`.
    for bad in [json!("true"), json!("false"), json!(1), json!(0), json!([])] {
        let err = optional_bool(&json!({"flag": bad}), "flag", false)
            .expect_err("a non-boolean must not fall back to the default")
            .to_string();
        assert!(err.contains("flag") && err.contains("boolean"), "{err}");
    }
}

#[test]
fn test_tool_error_display() {
    let err = ToolError::missing_field("path");
    assert_eq!(
        format!("{err}"),
        "Failed to validate input: missing required field 'path'"
    );

    let err = ToolError::execution_failed("boom");
    assert_eq!(format!("{err}"), "Failed to execute tool: boom");
}

#[test]
fn test_approval_requirement_default() {
    let level = ApprovalRequirement::default();
    assert_eq!(level, ApprovalRequirement::Auto);
}

#[test]
fn rebased_roots_drop_the_parent_filled_boundary_memo() {
    // Round-26 B26-1: a cloned context shares the parent's boundary memo
    // Arc. The worktree spawn/resume sites used to clear/replace the root
    // pair IN PLACE, so a parent that had already called resolve_path
    // (filling the memo with the PARENT's boundary) left the child judging
    // file-tool containment against the parent workspace plus its attached
    // roots — the child could read the whole parent checkout through the
    // exact isolation the worktree contract promises. `rebase_roots` swaps
    // the pair AND the memo; this pin fills the parent memo first, exactly
    // the shape the production probes showed was falsely covered before.
    let base = tempfile::tempdir().expect("base tempdir");
    let parent_ws = base.path().join("parent-ws");
    std::fs::create_dir_all(&parent_ws).expect("parent dir");
    let attached = base.path().join("attached");
    std::fs::create_dir_all(&attached).expect("attached dir");
    let secret = attached.join("secret.txt");
    std::fs::write(&secret, "x").expect("secret");

    // Parent: primary + attached root; one resolve_path FILLS the memo.
    let parent = ToolContext::new(parent_ws.clone()).with_workspace_roots(vec![attached.clone()]);
    let ok = parent
        .resolve_path(secret.to_string_lossy().as_ref())
        .expect("the attached root admits the path for the parent");
    // M27-1: resolve_path canonicalizes its return — compare against the
    // canonical spelling so the pin survives a symlinked temp root (macOS
    // /var vs /private/var), instead of aborting before the isolation
    // assertions on every stock macOS box.
    let attached_canonical = attached.canonicalize().expect("canonical attached");
    assert!(ok.starts_with(&attached_canonical));

    // Child: a clone of the parent runtime's context, rebased onto a fresh
    // worktree (the production spawn/resume shape).
    let worktree = base.path().join("wt");
    std::fs::create_dir_all(&worktree).expect("worktree dir");
    let mut child = parent.clone();
    child.rebase_roots(worktree.clone(), Vec::new());

    let inside = worktree.join("file.txt");
    std::fs::write(&inside, "x").expect("inside file");
    assert!(
        child
            .resolve_path(inside.to_string_lossy().as_ref())
            .is_ok(),
        "the rebased child still resolves inside its own worktree"
    );
    assert!(
        matches!(
            child.resolve_path(secret.to_string_lossy().as_ref()),
            Err(ToolError::PathEscape { .. })
        ),
        "the parent-filled memo must NOT survive the rebase: the parent's attached root is outside the child boundary"
    );
    assert!(
        matches!(
            child.resolve_path(
                parent_ws
                    .join("src")
                    .join("lib.rs")
                    .to_string_lossy()
                    .as_ref()
            ),
            Err(ToolError::PathEscape { .. })
        ),
        "the parent's own workspace is outside the worktree child's boundary"
    );

    // Control: the untouched parent still admits the attached root (the
    // rebase did not mutate the shared-clone parent's judgment).
    assert!(
        parent
            .resolve_path(secret.to_string_lossy().as_ref())
            .is_ok()
    );
}

#[test]
fn forkguard_host_path_policy_limits_native_workspace_resolution() {
    let fixture = tempdir().unwrap();
    let path = fixture.path().join("selected.txt");
    std::fs::write(&path, "selected work").unwrap();
    let allowed = path.canonicalize().unwrap();
    let context = ToolContext::new(fixture.path())
        .with_trust_mode(true)
        .with_host_path_policy(HostPathPolicy::new(move |path| {
            path.canonicalize().is_ok_and(|path| path == allowed)
        }));
    assert_eq!(
        context.resolve_path("selected.txt").unwrap(),
        path.canonicalize().unwrap()
    );
    assert!(matches!(
        context.resolve_path("other.txt"),
        Err(ToolError::PermissionDenied { .. })
    ));
}

#[tokio::test]
async fn forkguard_host_path_policy_filters_native_discovery() {
    use crate::tools::{file::ListDirTool, file_search::FileSearchTool, search::GrepFilesTool};

    let fixture = tempdir().unwrap();
    let workspace = fixture.path().canonicalize().unwrap();
    let selected = workspace.join("selected");
    let drafts = workspace.join("drafts");
    let reserved = workspace.join(".env");
    for directory in [&selected, &drafts, &reserved] {
        std::fs::create_dir(directory).unwrap();
        std::fs::write(directory.join("report.txt"), "ready for review").unwrap();
    }
    let context = ToolContext::new(workspace.clone())
        .with_host_path_policy(HostPathPolicy::new(move |path| !path.starts_with(&drafts)));

    let listing = ListDirTool.execute(json!({}), &context).await.unwrap();
    let entries: serde_json::Value = serde_json::from_str(&listing.content).unwrap();
    assert_eq!(entries, json!([{"name": "selected", "is_dir": true}]));

    let search = FileSearchTool
        .execute(json!({"query": "report"}), &context)
        .await
        .unwrap();
    let names: serde_json::Value = serde_json::from_str(&search.content).unwrap();
    assert_eq!(names.as_array().unwrap().len(), 1);
    assert_eq!(names[0]["path"], "selected/report.txt");

    let grep = GrepFilesTool
        .execute(json!({"pattern": "ready for review"}), &context)
        .await
        .unwrap();
    let contents: serde_json::Value = serde_json::from_str(&grep.content).unwrap();
    assert_eq!(contents["total_matches"], 1);
    assert_eq!(contents["files_searched"], 1);
}

#[test]
fn forkguard_read_refusal_uses_the_requested_spelling() {
    use crate::tools::file::{enforce_read_denylist_for_request, resolve_read_path};

    let fixture = tempdir().unwrap();
    let workspace = fixture.path().canonicalize().unwrap();
    let context = ToolContext::new(workspace.clone());
    let allowed = workspace.join("report.txt");
    std::fs::write(&allowed, "ordinary report").unwrap();
    assert_eq!(
        resolve_read_path(&context, "report.txt", "grep_files").unwrap(),
        allowed
    );

    let requested = Path::new("project-settings");
    let refusal =
        enforce_read_denylist_for_request(&workspace.join(".env"), requested, "grep_files")
            .unwrap_err()
            .to_string();
    assert!(refusal.contains("project-settings"));
    assert!(!refusal.contains(workspace.to_string_lossy().as_ref()));
}

#[test]
fn with_default_protected_state_refuses_standalone_context_reads() {
    let fixture = tempdir().expect("tempdir");
    let workspace = fixture.path().to_path_buf();
    let archive = workspace.join(".codewhale/state/subagent-transcripts");
    std::fs::create_dir_all(&archive).expect("mkdir archive");
    std::fs::write(archive.join("aaa111.jsonl"), "STANDALONE_SECRET").expect("write transcript");
    std::fs::write(workspace.join(".codewhale/state/subagents.v1.json"), "{}").expect("ledger");
    let nested_archive = workspace.join("sub/.codewhale/state/subagent-transcripts");
    std::fs::create_dir_all(&nested_archive).expect("mkdir nested archive");
    std::fs::write(nested_archive.join("nested.jsonl"), "NESTED_SECRET").expect("write nested");
    std::fs::write(
        workspace.join("sub/.codewhale/state/subagents.v1.json"),
        "{}",
    )
    .expect("nested ledger");
    let context = ToolContext::new(workspace.clone()).with_default_protected_state();
    assert!(context.protected_subagent_transcripts().is_some());
    for path in [
        ".codewhale/state/subagents.v1.json",
        ".codewhale/state/subagent-transcripts/aaa111.jsonl",
        "sub/.codewhale/state/subagents.v1.json",
        "sub/.codewhale/state/subagent-transcripts/nested.jsonl",
    ] {
        let err = context
            .resolve_path(path)
            .expect_err("standalone default scope must refuse protected state");
        assert!(err.to_string().contains("reserved for the host"), "{err}");
    }
    assert!(
        !super::can_discover_path(
            &workspace.join("sub/.codewhale/state/subagents.v1.json"),
            None,
            context.protected_subagent_transcripts().as_deref(),
        ),
        "nested protected state must not be discovered"
    );
    let mask = context
        .shell_manager
        .lock()
        .expect("shell manager lock")
        .denied_read_subpaths_for_test()
        .to_vec();
    let archive_canonical = crate::sandbox::read_guard::canonicalize_for_check(&archive);
    assert!(
        mask.contains(&archive) || mask.contains(&archive_canonical),
        "standalone shell manager must receive the protected paths: {mask:?}"
    );
}

#[test]
fn with_default_protected_state_extends_existing_shell_masks() {
    let fixture = tempdir().expect("tempdir");
    let workspace = fixture.path().to_path_buf();
    let manager = crate::tools::shell::new_shared_shell_manager(workspace.clone());
    let preexisting = fixture.path().join("host-secret");
    std::fs::write(&preexisting, "secret").expect("write host secret");
    manager
        .lock()
        .expect("shell manager lock")
        .set_denied_read_subpaths(vec![preexisting.clone()]);
    let context = ToolContext::new(workspace.clone())
        .with_shell_manager(manager)
        .with_default_protected_state();
    let mask = context
        .shell_manager
        .lock()
        .expect("shell manager lock")
        .denied_read_subpaths_for_test()
        .to_vec();
    assert!(
        mask.contains(&preexisting),
        "pre-existing host shell masks must be preserved: {mask:?}"
    );
    let ledger = workspace.join(".codewhale/state/subagents.v1.json");
    let ledger_canonical = crate::sandbox::read_guard::canonicalize_for_check(&ledger);
    assert!(
        mask.contains(&ledger) || mask.contains(&ledger_canonical),
        "protected state paths must be appended: {mask:?}"
    );
}

#[test]
fn with_configured_read_denylist_extends_shell_masks_and_process_guard() {
    let fixture = tempdir().expect("tempdir");
    let workspace = fixture.path().to_path_buf();
    let secret = fixture.path().join("configured-secret");
    std::fs::write(&secret, "CONFIGURED_SECRET").expect("write configured secret");
    let manager = crate::tools::shell::new_shared_shell_manager(workspace.clone());
    let preexisting = fixture.path().join("host-mask");
    manager
        .lock()
        .expect("shell manager lock")
        .set_denied_read_subpaths(vec![preexisting.clone()]);
    let denylist =
        crate::sandbox::read_guard::ReadDenylist::build(true, std::slice::from_ref(&secret), &[]);
    let context = ToolContext::new(workspace.clone())
        .with_shell_manager(manager)
        .with_default_protected_state()
        .with_configured_read_denylist(&denylist);
    let mask = context
        .shell_manager
        .lock()
        .expect("shell manager lock")
        .denied_read_subpaths_for_test()
        .to_vec();
    assert!(
        mask.contains(&preexisting),
        "pre-existing shell masks must be preserved: {mask:?}"
    );
    let secret_canonical = crate::sandbox::read_guard::canonicalize_for_check(&secret);
    assert!(
        mask.contains(&secret) || mask.contains(&secret_canonical),
        "configured denied path must be added to shell masks: {mask:?}"
    );
    let ledger = workspace.join(".codewhale/state/subagents.v1.json");
    let ledger_canonical = crate::sandbox::read_guard::canonicalize_for_check(&ledger);
    assert!(
        mask.contains(&ledger) || mask.contains(&ledger_canonical),
        "default protected state masks must still be present: {mask:?}"
    );
    crate::sandbox::read_guard::set_active(denylist);
    let denial = crate::sandbox::read_guard::active()
        .check(&secret)
        .expect_err("configured denied path must be refused in-process");
    assert!(!denial.message("read_file").is_empty());
}
