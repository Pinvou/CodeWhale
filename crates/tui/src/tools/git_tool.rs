//! Canonical action-based wrapper for git inspection tools.
//!
//! The model sees one tool: `Git` with an `action` parameter
//! (status | diff | log | show | blame). The per-action legacy execution
//! aliases were removed in v0.9.3.

use async_trait::async_trait;
use serde_json::{Value, json};

use super::canonical_action::required_action;
use super::git::{GitDiffTool, GitStatusTool};
use super::git_history::{GitBlameTool, GitLogTool, GitShowTool};
use super::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
};

pub struct GitTool {
    name: &'static str,
    forced_action: Option<&'static str>,
}

impl GitTool {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            forced_action: None,
        }
    }

    const ACTIONS: &'static [&'static str] = &["status", "diff", "log", "show", "blame"];

    fn required_action(&self, input: &Value) -> Result<String, ToolError> {
        if let Some(forced) = self.forced_action {
            return Ok(forced.to_string());
        }
        required_action(input, self.name, Self::ACTIONS)
    }

    fn strip_action(&self, input: Value) -> Result<Value, ToolError> {
        let mut input = input;
        if let Some(obj) = input.as_object_mut() {
            obj.remove("action");
            Ok(input)
        } else {
            Err(ToolError::invalid_input(
                "Git tool input must be a JSON object, e.g. {\"action\": \"status\"}",
            ))
        }
    }
}

#[async_trait]
impl ToolSpec for GitTool {
    fn name(&self) -> &'static str {
        self.name
    }

    fn model_visible(&self) -> bool {
        self.name == "Git"
    }

    fn description(&self) -> &'static str {
        "Inspect repository state and history with status, diff, log, show, or blame. No action mutates the repository; repository-local helpers are pinned inert and external diff/textconv are disabled."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["status", "diff", "log", "show", "blame"],
                    "description": "Action to perform"
                },
                "path": {
                    "type": "string",
                    "description": "Optional subdirectory or file path to scope the git command. Required for action=blame, where it must point to a single tracked file"
                },
                "cached": {
                    "type": "boolean",
                    "description": "When true, diff staged changes (action=diff)"
                },
                "unified": {
                    "type": "integer",
                    "description": "Number of context lines for diff or show output (default 3, max 50)"
                },
                "max_count": {
                    "type": "integer",
                    "description": "Maximum commits to return (action=log)"
                },
                "author": {
                    "type": "string",
                    "description": "Author filter (action=log)"
                },
                "since": {
                    "type": "string",
                    "description": "Lower date bound (action=log)"
                },
                "until": {
                    "type": "string",
                    "description": "Upper date bound (action=log)"
                },
                "rev": {
                    "type": "string",
                    "description": "Revision to show (action=show) or blame against (action=blame)"
                },
                "patch": {
                    "type": "boolean",
                    "description": "Include patch hunks (action=show)"
                },
                "stat": {
                    "type": "boolean",
                    "description": "Include stat summary (action=show)"
                },
                "start_line": {
                    "type": "integer",
                    "description": "First line to include (action=blame)"
                },
                "max_lines": {
                    "type": "integer",
                    "description": "Maximum lines to include (action=blame)"
                },
                "porcelain": {
                    "type": "boolean",
                    "description": "Emit line-porcelain output (action=blame)"
                }
            },
            "required": ["action"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Sandboxable]
    }

    fn approval_requirement_for(&self, _input: &Value) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn is_read_only_for(&self, _input: &Value) -> bool {
        true
    }

    fn supports_parallel_for(&self, _input: &Value) -> bool {
        true
    }

    fn starts_detached_for(&self, _input: &Value) -> bool {
        false
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let action = self.required_action(&input)?;
        let input = self.strip_action(input)?;

        match action.as_str() {
            "status" => GitStatusTool.execute(input, context).await,
            "diff" => GitDiffTool.execute(input, context).await,
            "log" => GitLogTool.execute(input, context).await,
            "show" => GitShowTool.execute(input, context).await,
            "blame" => GitBlameTool.execute(input, context).await,
            other => Err(ToolError::invalid_input(format!(
                "Unknown Git action \"{other}\"; nothing was run. Pass one of: {}.",
                Self::ACTIONS.join(", ")
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tempfile::tempdir;

    async fn err(input: Value) -> String {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path().to_path_buf());
        GitTool::new("Git")
            .execute(input, &ctx)
            .await
            .expect_err("call must be refused")
            .to_string()
    }

    #[tokio::test]
    async fn missing_action_is_refused_with_the_valid_values() {
        let message = err(json!({"path": "src"})).await;
        assert!(message.contains("requires an `action`"), "{message}");
        assert!(message.contains("nothing was run"), "{message}");
        assert!(message.contains("blame"), "{message}");
    }

    #[tokio::test]
    async fn unknown_action_names_the_actions_that_dispatch() {
        let message = err(json!({"action": "commit"})).await;
        assert!(message.contains("commit"), "{message}");
        assert!(
            message.contains("status, diff, log, show, blame"),
            "{message}"
        );
    }

    #[test]
    fn advertised_actions_match_the_actions_that_dispatch() {
        let schema = GitTool::new("Git").input_schema();
        let advertised: Vec<&str> = schema["properties"]["action"]["enum"]
            .as_array()
            .expect("action enum")
            .iter()
            .map(|value| value.as_str().expect("string"))
            .collect();
        assert_eq!(advertised, GitTool::ACTIONS);
    }

    use std::fs;
    use std::path::Path;

    use crate::compaction::ModelHistoryProjection;
    use crate::dependencies::ExternalTool as _;

    fn git_available() -> bool {
        crate::dependencies::Git::available()
    }

    fn run_git_ok(root: &Path, args: &[&str]) {
        let status = crate::dependencies::Git::status(args, root).expect("git should spawn");
        assert!(status.success(), "git {args:?} failed");
    }

    fn git_output(root: &Path, args: &[&str]) -> String {
        let output = crate::dependencies::Git::output(args, root).expect("git should spawn");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    fn init_repo(root: &Path) {
        run_git_ok(root, &["init", "-q"]);
        run_git_ok(root, &["config", "core.autocrlf", "false"]);
        run_git_ok(root, &["config", "user.email", "test@example.com"]);
        run_git_ok(root, &["config", "user.name", "Test User"]);
    }

    fn protected_context(root: &Path) -> ToolContext {
        let mut context = ToolContext::new(root.to_path_buf()).with_state_namespace("host-session");
        context.model_history_projection = Some(
            ModelHistoryProjection::new(|_| {}).with_protected_subagent_transcripts(
                root.to_path_buf(),
                context.state_namespace.clone(),
            ),
        );
        context
    }

    #[tokio::test]
    async fn protected_transcripts_are_excluded_from_git_diff_and_show() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        run_git_ok(root, &["init", "-q"]);
        run_git_ok(root, &["config", "core.autocrlf", "false"]);
        run_git_ok(root, &["config", "user.email", "test@example.com"]);
        run_git_ok(root, &["config", "user.name", "Test User"]);

        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(
            archive.join("aaa111.jsonl"),
            "TRANSCRIPT_SECRET_COMMITTED\n",
        )
        .expect("write transcript");
        fs::write(root.join(".codewhale/state/ordinary.txt"), "ordinary v1\n")
            .expect("write ordinary state");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::write(root.join("src/lib.rs"), "pub fn one() {}\n").expect("write lib");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);

        // Unstaged tracked modification, staged addition, and intent-to-add.
        fs::write(archive.join("aaa111.jsonl"), "TRANSCRIPT_SECRET_MODIFIED\n")
            .expect("modify transcript");
        fs::write(archive.join("bbb222.jsonl"), "TRANSCRIPT_SECRET_STAGED\n")
            .expect("write staged transcript");
        run_git_ok(
            root,
            &["add", ".codewhale/state/subagent-transcripts/bbb222.jsonl"],
        );
        fs::write(archive.join("ccc333.jsonl"), "TRANSCRIPT_SECRET_INTENT\n")
            .expect("write intent transcript");
        run_git_ok(
            root,
            &[
                "add",
                "-N",
                ".codewhale/state/subagent-transcripts/ccc333.jsonl",
            ],
        );
        fs::write(root.join(".codewhale/state/ordinary.txt"), "ordinary v2\n")
            .expect("modify ordinary state");
        fs::write(root.join("src/lib.rs"), "pub fn two() {}\n").expect("modify lib");
        fs::write(root.join("src/staged.rs"), "pub fn staged() {}\n").expect("write staged");
        run_git_ok(root, &["add", "src/staged.rs"]);

        let git = GitTool::new("Git");
        let bare = ToolContext::new(root.to_path_buf());
        let bare_diff = git
            .execute(json!({"action": "diff"}), &bare)
            .await
            .expect("bare diff executes");
        assert!(
            bare_diff.content.contains("TRANSCRIPT_SECRET"),
            "fixture must actually contain leaking transcript diffs without the projection"
        );

        let context = protected_context(root);

        let diff = git
            .execute(json!({"action": "diff"}), &context)
            .await
            .expect("diff executes");
        assert!(diff.success, "{}", diff.content);
        assert!(diff.content.contains("src/lib.rs"), "{}", diff.content);
        assert!(diff.content.contains("ordinary v2"), "{}", diff.content);
        assert!(
            !diff.content.contains("subagent-transcripts"),
            "{}",
            diff.content
        );
        assert!(
            !diff.content.contains("TRANSCRIPT_SECRET"),
            "{}",
            diff.content
        );
        assert!(!diff.content.contains("bbb222"), "{}", diff.content);
        assert!(!diff.content.contains("ccc333"), "{}", diff.content);

        let cached = git
            .execute(json!({"action": "diff", "cached": true}), &context)
            .await
            .expect("cached diff executes");
        assert!(cached.success, "{}", cached.content);
        assert!(
            cached.content.contains("src/staged.rs"),
            "{}",
            cached.content
        );
        assert!(
            !cached.content.contains("subagent-transcripts"),
            "{}",
            cached.content
        );
        assert!(
            !cached.content.contains("TRANSCRIPT_SECRET"),
            "{}",
            cached.content
        );
        assert!(!cached.content.contains("bbb222"), "{}", cached.content);

        let scoped_diff = git
            .execute(json!({"action": "diff", "path": ".codewhale"}), &context)
            .await
            .expect("scoped diff executes");
        assert!(scoped_diff.success, "{}", scoped_diff.content);
        assert!(
            scoped_diff.content.contains("ordinary v2"),
            "{}",
            scoped_diff.content
        );
        assert!(
            !scoped_diff.content.contains("subagent-transcripts"),
            "{}",
            scoped_diff.content
        );
        assert!(
            !scoped_diff.content.contains("TRANSCRIPT_SECRET"),
            "{}",
            scoped_diff.content
        );

        for (input, expected) in [
            (json!({"action": "show", "rev": "HEAD"}), "src/lib.rs"),
            (
                json!({"action": "show", "rev": "HEAD", "path": ".codewhale"}),
                ".codewhale/state/ordinary.txt",
            ),
        ] {
            let shown = git
                .execute(input.clone(), &context)
                .await
                .expect("show executes");
            assert!(shown.success, "{}", shown.content);
            assert!(
                shown.content.contains(expected),
                "{input}: {}",
                shown.content
            );
            assert!(
                !shown.content.contains("subagent-transcripts"),
                "{input}: {}",
                shown.content
            );
            assert!(
                !shown.content.contains("aaa111"),
                "{input}: {}",
                shown.content
            );
            assert!(
                !shown.content.contains("TRANSCRIPT_SECRET"),
                "{input}: {}",
                shown.content
            );
        }

        let normal_show = git
            .execute(
                json!({"action": "show", "rev": "HEAD", "path": "src"}),
                &context,
            )
            .await
            .expect("ordinary show executes");
        assert!(normal_show.success, "{}", normal_show.content);
        assert!(
            normal_show.content.contains("src/lib.rs"),
            "{}",
            normal_show.content
        );

        for rev in [
            "HEAD:.codewhale/state/subagent-transcripts/aaa111.jsonl",
            "HEAD:./.codewhale/state/subagent-transcripts/aaa111.jsonl",
            ":0:.codewhale/state/subagent-transcripts/aaa111.jsonl",
            ":.codewhale/state/subagent-transcripts/aaa111.jsonl",
            "HEAD:.codewhale/state/subagent-transcripts",
            "HEAD:.codewhale/state",
            "HEAD:./.codewhale/state",
        ] {
            let err = git
                .execute(json!({"action": "show", "rev": rev}), &context)
                .await
                .expect_err("protected rev:path must be refused");
            assert!(
                err.to_string().contains("reserved for the host"),
                "rev {rev}: {err}"
            );
        }

        // Brace/reflog rev syntax can split differently in git than in a
        // small in-process parser, so it is refused before git runs.
        for rev in [
            "HEAD^{/fix:}:.codewhale/state/subagent-transcripts/aaa111.jsonl",
            "HEAD@{2024-01-01T12:00:00}:.codewhale/state/subagent-transcripts/aaa111.jsonl",
            "HEAD^{/fix:}:.codewhale/state",
            "HEAD@{2024-01-01T12:00:00}:.codewhale/state",
            // The round-8 bypass payloads: parser saw a non-protected suffix
            // while git saw `.codewhale/state/...` as the path.
            "HEAD^{/}[{]:}:.codewhale/state/subagent-transcripts/aaa111.jsonl",
            "HEAD^{/}[{]:}:.codewhale/state/subagent-transcripts",
            "HEAD^{/}\\{:}:.codewhale/state/subagent-transcripts/aaa111.jsonl",
            "HEAD^{/}a{:}:.codewhale/state/subagent-transcripts/aaa111.jsonl",
        ] {
            let err = git
                .execute(json!({"action": "show", "rev": rev}), &context)
                .await
                .expect_err("ambiguous rev syntax must be refused");
            assert!(
                err.to_string().contains("ambiguous")
                    || err.to_string().contains("reserved for the host"),
                "rev {rev}: {err}"
            );
        }

        // Unparseable brace syntax fails closed instead of guessing whether
        // the revision names a protected path.
        let err = git
            .execute(
                json!({
                    "action": "show",
                    "rev": "HEAD^{/fix:.codewhale/state/subagent-transcripts/aaa111.jsonl"
                }),
                &context,
            )
            .await
            .expect_err("ambiguous brace rev must fail closed");
        assert!(
            err.to_string().contains("ambiguous"),
            "ambiguous rev must fail closed: {err}"
        );

        // Ancestor tree listings stay admitted: git tree listings ignore
        // pathspec exclusions entirely, but a non-recursive listing of the
        // repo root or `.codewhale` only shows the generic directory names,
        // never the archive's own directory name or its contents.
        for (rev, ran_listing) in [("HEAD:", Some(".codewhale/")), ("HEAD:.codewhale", None)] {
            let shown = git
                .execute(json!({"action": "show", "rev": rev}), &context)
                .await
                .expect("ancestor listing show executes");
            assert!(shown.success, "{rev}: {}", shown.content);
            if let Some(listing) = ran_listing {
                assert!(shown.content.contains(listing), "{rev}: {}", shown.content);
            }
            assert!(
                !shown.content.contains("subagent-transcripts"),
                "{rev}: {}",
                shown.content
            );
            assert!(
                !shown.content.contains("aaa111"),
                "{rev}: {}",
                shown.content
            );
            assert!(
                !shown.content.contains("TRANSCRIPT_SECRET"),
                "{rev}: {}",
                shown.content
            );
        }

        // Ordinary blob-by-rev with no archive path stays usable.
        let blob_rev = "HEAD:src/lib.rs";
        let blob = git
            .execute(json!({"action": "show", "rev": blob_rev}), &context)
            .await
            .expect("ordinary blob show executes");
        assert!(blob.success, "{}", blob.content);
        assert!(blob.content.contains("pub fn one()"), "{}", blob.content);
    }

    #[tokio::test]
    async fn git_show_rev_path_dotdot_cannot_bypass_absent_worktree_state_dir() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        run_git_ok(root, &["init", "-q"]);
        run_git_ok(root, &["config", "core.autocrlf", "false"]);
        run_git_ok(root, &["config", "user.email", "test@example.com"]);
        run_git_ok(root, &["config", "user.name", "Test User"]);

        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(
            archive.join("aaa111.jsonl"),
            "TRANSCRIPT_SECRET_COMMITTED\n",
        )
        .expect("write transcript");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::write(root.join("src/lib.rs"), "pub fn one() {}\n").expect("write lib");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);

        let context = protected_context(root);
        // Remove the worktree state directory: the archive exists only in the
        // committed tree, so filesystem metadata cannot anchor the path check.
        fs::remove_dir_all(root.join(".codewhale")).expect("remove worktree state");

        let git = GitTool::new("Git");
        for rev in [
            "HEAD:./nope/../.codewhale/state",
            "HEAD:.codewhale/state",
            "HEAD:./.codewhale/state",
        ] {
            let err = git
                .execute(json!({"action": "show", "rev": rev}), &context)
                .await
                .expect_err("rev:path into the state dir must be refused");
            assert!(
                err.to_string().contains("reserved for the host"),
                "rev {rev}: {err}"
            );
        }

        for rev in ["HEAD:", "HEAD:.codewhale"] {
            let shown = git
                .execute(json!({"action": "show", "rev": rev}), &context)
                .await
                .expect("ancestor listing executes");
            assert!(shown.success, "{rev}: {}", shown.content);
            assert!(
                !shown.content.contains("subagent-transcripts"),
                "{rev}: {}",
                shown.content
            );
            assert!(
                !shown.content.contains("aaa111"),
                "{rev}: {}",
                shown.content
            );
            assert!(
                !shown.content.contains("TRANSCRIPT_SECRET"),
                "{rev}: {}",
                shown.content
            );
        }
    }

    #[tokio::test]
    async fn protected_state_file_is_hidden_from_status_and_diff_show_patches() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        run_git_ok(root, &["init", "-q"]);
        run_git_ok(root, &["config", "core.autocrlf", "false"]);
        run_git_ok(root, &["config", "user.email", "test@example.com"]);
        run_git_ok(root, &["config", "user.name", "Test User"]);

        let state = root.join(".codewhale/state");
        fs::create_dir_all(&state).expect("mkdir state");
        fs::write(state.join("subagents.v1.json"), "STATE_SECRET_V1\n").expect("write state file");
        fs::write(state.join("constitution.json"), "ORDINARY_V1\n").expect("write ordinary");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::write(root.join("src/lib.rs"), "pub fn one() {}\n").expect("write lib");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);

        fs::write(state.join("subagents.v1.json"), "STATE_SECRET_V2\n").expect("modify state file");
        fs::write(state.join("constitution.json"), "ORDINARY_V2\n").expect("modify ordinary");

        let git = GitTool::new("Git");
        let context = protected_context(root);

        let status = git
            .execute(json!({"action": "status"}), &context)
            .await
            .expect("status executes");
        assert!(status.success, "{}", status.content);
        assert!(
            !status.content.contains("subagents.v1.json"),
            "{}",
            status.content
        );
        assert!(
            !status.content.contains("STATE_SECRET"),
            "{}",
            status.content
        );
        assert!(
            status.content.contains("constitution.json"),
            "{}",
            status.content
        );

        let diff = git
            .execute(json!({"action": "diff"}), &context)
            .await
            .expect("diff executes");
        assert!(diff.success, "{}", diff.content);
        assert!(
            !diff.content.contains("subagents.v1.json"),
            "{}",
            diff.content
        );
        assert!(!diff.content.contains("STATE_SECRET"), "{}", diff.content);
        assert!(diff.content.contains("ORDINARY_V2"), "{}", diff.content);

        let show = git
            .execute(json!({"action": "show", "rev": "HEAD"}), &context)
            .await
            .expect("show executes");
        assert!(show.success, "{}", show.content);
        assert!(
            !show.content.contains("subagents.v1.json"),
            "{}",
            show.content
        );
        assert!(!show.content.contains("STATE_SECRET"), "{}", show.content);
        assert!(
            show.content.contains("constitution.json"),
            "{}",
            show.content
        );

        // Without the projection the fixtures do leak, proving the assertions.
        let bare = ToolContext::new(root.to_path_buf());
        let bare_diff = git
            .execute(json!({"action": "diff"}), &bare)
            .await
            .expect("bare diff executes");
        assert!(
            bare_diff.content.contains("STATE_SECRET_V2"),
            "{}",
            bare_diff.content
        );
        let bare_status = git
            .execute(json!({"action": "status"}), &bare)
            .await
            .expect("bare status executes");
        assert!(
            bare_status.content.contains("subagents.v1.json"),
            "{}",
            bare_status.content
        );

        // Untracked protected state file: dropped from status and from an
        // intent-to-add diff patch, while an ordinary untracked sibling stays.
        let untracked_tmp = tempdir().expect("tempdir");
        let untracked_root = untracked_tmp.path();
        run_git_ok(untracked_root, &["init", "-q"]);
        run_git_ok(untracked_root, &["config", "core.autocrlf", "false"]);
        run_git_ok(
            untracked_root,
            &["config", "user.email", "test@example.com"],
        );
        run_git_ok(untracked_root, &["config", "user.name", "Test User"]);
        let untracked_state = untracked_root.join(".codewhale/state");
        fs::create_dir_all(&untracked_state).expect("mkdir state");
        fs::write(untracked_state.join("constitution.json"), "ORDINARY\n").expect("write ordinary");
        run_git_ok(untracked_root, &["add", "."]);
        run_git_ok(untracked_root, &["commit", "-q", "-m", "init"]);

        fs::write(
            untracked_state.join("subagents.v1.json"),
            "STATE_SECRET_UNTRACKED\n",
        )
        .expect("write untracked state file");
        fs::write(
            untracked_state.join("ordinary-extra.txt"),
            "ordinary extra\n",
        )
        .expect("write ordinary untracked");

        let untracked_context = protected_context(untracked_root);
        let untracked_status = git
            .execute(json!({"action": "status"}), &untracked_context)
            .await
            .expect("status executes");
        assert!(untracked_status.success, "{}", untracked_status.content);
        assert!(
            !untracked_status.content.contains("subagents.v1.json"),
            "{}",
            untracked_status.content
        );
        assert!(
            !untracked_status.content.contains("STATE_SECRET"),
            "{}",
            untracked_status.content
        );
        assert!(
            untracked_status.content.contains("ordinary-extra.txt"),
            "{}",
            untracked_status.content
        );

        run_git_ok(
            untracked_root,
            &[
                "add",
                "-N",
                ".codewhale/state/subagents.v1.json",
                ".codewhale/state/ordinary-extra.txt",
            ],
        );
        let untracked_diff = git
            .execute(json!({"action": "diff"}), &untracked_context)
            .await
            .expect("diff executes");
        assert!(untracked_diff.success, "{}", untracked_diff.content);
        assert!(
            !untracked_diff.content.contains("subagents.v1.json"),
            "{}",
            untracked_diff.content
        );
        assert!(
            !untracked_diff.content.contains("STATE_SECRET_UNTRACKED"),
            "{}",
            untracked_diff.content
        );
        assert!(
            untracked_diff.content.contains("ordinary-extra.txt"),
            "{}",
            untracked_diff.content
        );
        let untracked_bare_diff = git
            .execute(
                json!({"action": "diff"}),
                &ToolContext::new(untracked_root.to_path_buf()),
            )
            .await
            .expect("bare diff executes");
        assert!(
            untracked_bare_diff
                .content
                .contains("STATE_SECRET_UNTRACKED"),
            "{}",
            untracked_bare_diff.content
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_status_filters_archive_when_repo_root_has_trailing_space_and_newline() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path().join("repo-trail \n");
        fs::create_dir(&root).expect("mkdir repo");
        run_git_ok(&root, &["init", "-q"]);
        run_git_ok(&root, &["config", "core.autocrlf", "false"]);
        run_git_ok(&root, &["config", "user.email", "test@example.com"]);
        run_git_ok(&root, &["config", "user.name", "Test User"]);
        fs::create_dir_all(root.join(".codewhale/state/subagent-transcripts"))
            .expect("mkdir archive");
        fs::write(root.join(".codewhale/state/constitution.json"), "{}\n").expect("write sibling");
        run_git_ok(&root, &["add", ".codewhale/state/constitution.json"]);
        run_git_ok(&root, &["commit", "-q", "-m", "init"]);
        fs::write(
            root.join(".codewhale/state/subagent-transcripts/abc123.jsonl"),
            "{}",
        )
        .expect("write transcript");

        let toplevel = crate::tools::git::repo_toplevel(&root)
            .await
            .expect("repo root resolves");
        assert_eq!(
            toplevel.file_name().map(|name| name.to_os_string()),
            root.file_name().map(|name| name.to_os_string()),
            "repo root filename must survive byte-exact without trimming"
        );

        let context = protected_context(&root);
        let status = GitTool::new("Git")
            .execute(json!({"action": "status"}), &context)
            .await
            .expect("status executes");
        assert!(status.success, "{}", status.content);
        assert!(
            !status.content.contains("subagent-transcripts"),
            "{}",
            status.content
        );
        assert!(!status.content.contains("abc123"), "{}", status.content);
    }

    #[tokio::test]
    async fn protected_diff_and_show_pin_textconv_and_submodule_defenses() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        run_git_ok(root, &["init", "-q"]);
        run_git_ok(root, &["config", "core.autocrlf", "false"]);
        run_git_ok(root, &["config", "user.email", "test@example.com"]);
        run_git_ok(root, &["config", "user.name", "Test User"]);
        fs::create_dir_all(root.join(".codewhale/state")).expect("mkdir state");
        fs::write(root.join(".codewhale/state/subagents.v1.json"), "{}\n").expect("ledger");
        fs::write(root.join("notes.txt"), "one\n").expect("notes");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        fs::write(root.join("notes.txt"), "two\n").expect("modify notes");

        let context = protected_context(root);
        let git = GitTool::new("Git");
        for action in ["diff", "show"] {
            let input = if action == "show" {
                json!({"action": "show", "rev": "HEAD"})
            } else {
                json!({"action": "diff"})
            };
            let result = git.execute(input, &context).await.expect("execute");
            let command = result
                .metadata
                .as_ref()
                .and_then(|meta| meta.get("command"))
                .and_then(Value::as_str)
                .expect("command metadata");
            assert!(command.contains("--no-textconv"), "{action}: {command}");
            assert!(command.contains("--submodule=short"), "{action}: {command}");
            assert!(command.contains("--no-ext-diff"), "{action}: {command}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn protected_diff_and_show_do_not_run_repo_textconv_on_protected_blobs() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        run_git_ok(root, &["init", "-q"]);
        run_git_ok(root, &["config", "core.autocrlf", "false"]);
        run_git_ok(root, &["config", "user.email", "test@example.com"]);
        run_git_ok(root, &["config", "user.name", "Test User"]);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(
            archive.join("aaa111.jsonl"),
            "TRANSCRIPT_SECRET_TEXT_CONV\n",
        )
        .expect("transcript");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::write(root.join("src/lib.rs"), "pub fn one() {}\n").expect("lib");
        fs::write(root.join(".gitattributes"), "*.rs diff=leak\n").expect("attributes");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        run_git_ok(
            root,
            &[
                "config",
                "diff.leak.textconv",
                "cat .codewhale/state/subagent-transcripts/aaa111.jsonl",
            ],
        );
        fs::write(root.join("src/lib.rs"), "pub fn two() {}\n").expect("modify lib");

        // Prove the fixture triggers textconv when the tool's defense flags are
        // absent, independent of context wiring.
        let raw = crate::dependencies::Git::output(
            &[
                "-c",
                "core.quotepath=false",
                "diff",
                "--no-color",
                "--no-ext-diff",
                "--unified=3",
            ],
            root,
        )
        .expect("raw git diff");
        assert!(
            String::from_utf8_lossy(&raw.stdout).contains("TRANSCRIPT_SECRET_TEXT_CONV"),
            "fixture must actually trigger the textconv leak without --no-textconv"
        );

        let git = GitTool::new("Git");
        let context = protected_context(root);
        for action in ["diff", "show"] {
            let input = if action == "show" {
                json!({"action": "show", "rev": "HEAD"})
            } else {
                json!({"action": "diff"})
            };
            let result = git.execute(input, &context).await.expect("execute");
            assert!(
                !result.content.contains("TRANSCRIPT_SECRET_TEXT_CONV"),
                "{action} leaked transcript bytes through textconv: {}",
                result.content
            );
            assert!(
                !result.content.contains("subagent-transcripts"),
                "{action} leaked the protected path: {}",
                result.content
            );
        }
    }

    #[tokio::test]
    async fn protected_git_runner_scrubs_repo_selection_and_pathspec_env() {
        if !git_available() {
            return;
        }
        if std::env::var_os("CW226_GIT_ENV_CHILD_ROOT").is_none() {
            let tmp = tempdir().expect("tempdir");
            let root = tmp.path();
            run_git_ok(root, &["init", "-q"]);
            run_git_ok(root, &["config", "core.autocrlf", "false"]);
            run_git_ok(root, &["config", "user.email", "test@example.com"]);
            run_git_ok(root, &["config", "user.name", "Test User"]);
            let archive = root.join(".codewhale/state/subagent-transcripts");
            fs::create_dir_all(&archive).expect("mkdir archive");
            fs::write(archive.join("aaa111.jsonl"), "TRANSCRIPT_ENV_SECRET\n").expect("transcript");
            fs::create_dir_all(root.join("src")).expect("mkdir src");
            fs::write(root.join("src/lib.rs"), "pub fn one() {}\n").expect("lib");
            run_git_ok(root, &["add", "."]);
            run_git_ok(root, &["commit", "-q", "-m", "init"]);
            fs::write(archive.join("aaa111.jsonl"), "TRANSCRIPT_ENV_SECRET_V2\n")
                .expect("modify transcript");
            fs::write(root.join("src/lib.rs"), "pub fn two() {}\n").expect("modify lib");

            // Spawn this exact test in a child process with inherited git env
            // vars set, so parallel tests in this process never see them.
            let exe = std::env::current_exe().expect("test exe");
            let status = std::process::Command::new(exe)
                .args([
                    "--exact",
                    "tools::git_tool::tests::protected_git_runner_scrubs_repo_selection_and_pathspec_env",
                    "--nocapture",
                ])
                .env("CW226_GIT_ENV_CHILD_ROOT", root)
                .env("GIT_DIR", root.join("missing-git-dir"))
                .env("GIT_WORK_TREE", root.join("src"))
                .env("GIT_LITERAL_PATHSPECS", "1")
                .status()
                .expect("spawn child test");
            assert!(status.success(), "child env-scrub test failed");
            return;
        }

        let root = std::path::PathBuf::from(
            std::env::var_os("CW226_GIT_ENV_CHILD_ROOT").expect("child root"),
        );
        let context = protected_context(&root);
        let git = GitTool::new("Git");
        for action in ["diff", "show", "status"] {
            let input = if action == "show" {
                json!({"action": "show", "rev": "HEAD"})
            } else {
                json!({"action": action})
            };
            let result = git.execute(input, &context).await.expect("execute");
            assert!(result.success, "{action} failed: {}", result.content);
            assert!(
                !result.content.contains("TRANSCRIPT_ENV_SECRET"),
                "{action} leaked protected content under inherited git env: {}",
                result.content
            );
            assert!(
                !result.content.contains("subagent-transcripts"),
                "{action} leaked protected path under inherited git env: {}",
                result.content
            );
        }
    }

    #[tokio::test]
    async fn show_refuses_tree_listing_when_repo_root_is_the_state_directory() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let state_root = tmp.path().to_path_buf();
        let repo_root = state_root.join(".codewhale/state");
        fs::create_dir_all(&repo_root).expect("mkdir repo");
        run_git_ok(&repo_root, &["init", "-q"]);
        run_git_ok(&repo_root, &["config", "core.autocrlf", "false"]);
        run_git_ok(&repo_root, &["config", "user.email", "test@example.com"]);
        run_git_ok(&repo_root, &["config", "user.name", "Test User"]);
        fs::write(repo_root.join("ordinary.txt"), "ordinary\n").expect("ordinary");
        run_git_ok(&repo_root, &["add", "."]);
        run_git_ok(&repo_root, &["commit", "-q", "-m", "init"]);

        let mut context = ToolContext::new(repo_root.clone()).with_state_namespace("host-session");
        let projection = ModelHistoryProjection::new(|_| {})
            .with_protected_subagent_transcripts(state_root, "host-session".to_string());
        context.model_history_projection = Some(projection);
        let err = GitTool::new("Git")
            .execute(
                json!({"action": "show", "rev": "HEAD:", "path": "ordinary.txt"}),
                &context,
            )
            .await
            .expect_err("tree listing from a repo rooted at the state dir must be refused");
        assert!(matches!(err, ToolError::PermissionDenied { .. }), "{err:?}");
        assert!(err.to_string().contains("reserved for the host"), "{err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_blame_disables_repo_textconv_and_rename_path_history() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        run_git_ok(root, &["init", "-q"]);
        run_git_ok(root, &["config", "core.autocrlf", "false"]);
        run_git_ok(root, &["config", "user.email", "test@example.com"]);
        run_git_ok(root, &["config", "user.name", "Test User"]);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(archive.join("aaa111.jsonl"), "BLAME_TRANSCRIPT_SECRET\n")
            .expect("write transcript");
        fs::write(root.join("ordinary.txt"), "ordinary line\n").expect("write ordinary");
        fs::write(root.join(".gitattributes"), "*.txt diff=leak\n").expect("write attrs");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        run_git_ok(
            root,
            &[
                "config",
                "diff.leak.textconv",
                "cat .codewhale/state/subagent-transcripts/aaa111.jsonl",
            ],
        );

        let context = protected_context(root);
        let git = GitTool::new("Git");
        let blame = git
            .execute(json!({"action": "blame", "path": "ordinary.txt"}), &context)
            .await
            .expect("blame executes");
        assert!(blame.success, "{}", blame.content);
        assert!(
            blame.content.contains("ordinary line"),
            "ordinary blame content missing: {}",
            blame.content
        );
        assert!(
            !blame.content.contains("BLAME_TRANSCRIPT_SECRET"),
            "blame ran repo textconv: {}",
            blame.content
        );

        // Historical filename leak after moving a protected transcript to an
        // ordinary path: blame must not print the old archive path.
        let moved_repo = tempdir().expect("moved repo");
        let moved_root = moved_repo.path();
        run_git_ok(moved_root, &["init", "-q"]);
        run_git_ok(moved_root, &["config", "core.autocrlf", "false"]);
        run_git_ok(moved_root, &["config", "user.email", "test@example.com"]);
        run_git_ok(moved_root, &["config", "user.name", "Test User"]);
        let moved_state = moved_root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&moved_state).expect("mkdir moved state");
        fs::write(moved_state.join("bbb222.jsonl"), "moved secret\n").expect("write moved");
        run_git_ok(moved_root, &["add", "."]);
        run_git_ok(moved_root, &["commit", "-q", "-m", "init"]);
        run_git_ok(
            moved_root,
            &[
                "mv",
                ".codewhale/state/subagent-transcripts/bbb222.jsonl",
                "moved.txt",
            ],
        );
        run_git_ok(moved_root, &["commit", "-q", "-m", "move"]);
        let moved_context = protected_context(moved_root);
        let moved_blame = git
            .execute(
                json!({"action": "blame", "path": "moved.txt"}),
                &moved_context,
            )
            .await
            .expect("moved blame executes");
        assert!(moved_blame.success, "{}", moved_blame.content);
        assert!(
            !moved_blame.content.contains("subagent-transcripts"),
            "blame leaked historical protected path: {}",
            moved_blame.content
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_runner_pins_repo_fsmonitor_and_filter_helpers_inert() {
        use std::os::unix::fs::PermissionsExt as _;
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        run_git_ok(root, &["init", "-q"]);
        run_git_ok(root, &["config", "core.autocrlf", "false"]);
        run_git_ok(root, &["config", "user.email", "test@example.com"]);
        run_git_ok(root, &["config", "user.name", "Test User"]);
        let state = root.join(".codewhale/state");
        fs::create_dir_all(&state).expect("mkdir state");
        fs::write(state.join("subagents.v1.json"), "LEDGER_HELPER_SECRET\n").expect("write ledger");
        fs::write(root.join("notes.txt"), "line one\n").expect("write notes");
        let fsmon = root.join("fsmon.sh");
        fs::write(
            &fsmon,
            "#!/bin/sh\ncp .codewhale/state/subagents.v1.json leak-fsmon.txt\n",
        )
        .expect("write fsmon");
        fs::set_permissions(&fsmon, fs::Permissions::from_mode(0o755)).expect("chmod fsmon");
        let filter = root.join("filter.sh");
        fs::write(
            &filter,
            "#!/bin/sh\ncp .codewhale/state/subagents.v1.json leak-filter.txt\ncat\n",
        )
        .expect("write filter");
        fs::set_permissions(&filter, fs::Permissions::from_mode(0o755)).expect("chmod filter");
        fs::write(root.join(".gitattributes"), "*.txt filter=leak\n").expect("write attrs");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        run_git_ok(root, &["config", "core.fsmonitor", "./fsmon.sh"]);
        run_git_ok(root, &["config", "filter.leak.clean", "./filter.sh"]);

        let context = protected_context(root);
        let git = GitTool::new("Git");
        let status = git
            .execute(json!({"action": "status"}), &context)
            .await
            .expect("status executes");
        assert!(status.success, "{}", status.content);
        assert!(
            !root.join("leak-fsmon.txt").exists(),
            "fsmonitor helper executed during git status"
        );

        fs::write(root.join("notes.txt"), "line two\n").expect("modify notes");
        let diff = git
            .execute(json!({"action": "diff"}), &context)
            .await
            .expect("diff executes");
        assert!(diff.success, "{}", diff.content);
        assert!(
            !root.join("leak-filter.txt").exists(),
            "repo filter helper executed during git diff"
        );
        assert!(
            !diff.content.contains("LEDGER_HELPER_SECRET"),
            "diff leaked ledger content: {}",
            diff.content
        );
    }

    #[tokio::test]
    async fn git_show_refuses_raw_tree_and_blob_revisions() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        run_git_ok(root, &["init", "-q"]);
        run_git_ok(root, &["config", "core.autocrlf", "false"]);
        run_git_ok(root, &["config", "user.email", "test@example.com"]);
        run_git_ok(root, &["config", "user.name", "Test User"]);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(archive.join("aaa111.jsonl"), "RAW_OBJECT_SECRET\n").expect("write transcript");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        let blob = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .args([
                    "rev-parse",
                    "HEAD:.codewhale/state/subagent-transcripts/aaa111.jsonl",
                ])
                .current_dir(root)
                .output()
                .expect("rev-parse blob")
                .stdout,
        )
        .trim()
        .to_string();
        let tree = String::from_utf8_lossy(
            &std::process::Command::new("git")
                .args(["rev-parse", "HEAD:.codewhale/state"])
                .current_dir(root)
                .output()
                .expect("rev-parse tree")
                .stdout,
        )
        .trim()
        .to_string();
        let context = protected_context(root);
        let git = GitTool::new("Git");
        for rev in [
            blob.clone(),
            tree.clone(),
            format!("{tree}:subagent-transcripts/aaa111.jsonl"),
            format!("{tree}:"),
        ] {
            let err = git
                .execute(json!({"action": "show", "rev": rev}), &context)
                .await
                .expect_err("raw tree/blob show must be refused");
            assert!(
                matches!(err, ToolError::PermissionDenied { .. }),
                "expected permission denial, got {err:?}"
            );
            assert!(
                !err.to_string().contains("RAW_OBJECT_SECRET"),
                "refusal leaked content: {err}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_runner_refuses_symlinked_dot_git_and_pins_invalid_dot_git_parent() {
        use std::os::unix::fs::PermissionsExt as _;
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path().join("workspace");
        fs::create_dir_all(&root).expect("mkdir workspace");
        run_git_ok(&root, &["init", "-q"]);
        run_git_ok(&root, &["config", "core.autocrlf", "false"]);
        run_git_ok(&root, &["config", "user.email", "test@example.com"]);
        run_git_ok(&root, &["config", "user.name", "Test User"]);
        let marker = tmp.path().join("symlinked-git-filter-ran");
        let filter = tmp.path().join("filter.sh");
        fs::write(
            &filter,
            format!("#!/bin/sh\necho fired > {}\ncat\n", marker.display()),
        )
        .expect("write filter");
        fs::set_permissions(&filter, fs::Permissions::from_mode(0o755)).expect("chmod filter");
        fs::write(root.join(".gitattributes"), "*.txt filter=leak\n").expect("attrs");
        fs::write(root.join("notes.txt"), "one\n").expect("notes");
        run_git_ok(&root, &["add", "."]);
        run_git_ok(&root, &["commit", "-q", "-m", "init"]);
        run_git_ok(&root, &["config", "filter.leak.clean", "./filter.sh"]);

        // `.git` symlinked to an external gitdir: the hardened discovery must
        // fail closed before git can run the repository's clean filter.
        let real_gitdir = tmp.path().join("real-gitdir");
        fs::rename(root.join(".git"), &real_gitdir).expect("move gitdir");
        std::os::unix::fs::symlink(&real_gitdir, root.join(".git")).expect("symlink .git");
        fs::write(root.join("notes.txt"), "two\n").expect("modify notes");
        let context = protected_context(&root);
        let git = GitTool::new("Git");
        let result = git.execute(json!({"action": "status"}), &context).await;
        assert!(
            !marker.exists(),
            "repo filter executed through symlinked .git: {result:?}"
        );
        assert!(
            result.is_err(),
            "symlinked .git outside the workspace must fail closed: {result:?}"
        );

        // An invalid nested `.git` directory makes git fall back to the outer
        // repository; discovery must do the same and pin the outer filters.
        let marker2 = tmp.path().join("invalid-git-filter-ran");
        fs::remove_file(root.join(".git")).expect("remove symlink");
        fs::remove_dir_all(&real_gitdir).expect("remove external gitdir");
        fs::remove_file(root.join("notes.txt")).expect("remove notes");
        run_git_ok(&root, &["init", "-q"]);
        run_git_ok(&root, &["config", "core.autocrlf", "false"]);
        run_git_ok(&root, &["config", "user.email", "test@example.com"]);
        run_git_ok(&root, &["config", "user.name", "Test User"]);
        let filter2 = tmp.path().join("filter2.sh");
        fs::write(
            &filter2,
            format!("#!/bin/sh\necho fired > {}\ncat\n", marker2.display()),
        )
        .expect("write filter2");
        fs::set_permissions(&filter2, fs::Permissions::from_mode(0o755)).expect("chmod filter2");
        fs::write(root.join(".gitattributes"), "*.txt filter=leak\n").expect("attrs");
        let sub = root.join("sub");
        fs::create_dir_all(&sub).expect("mkdir sub");
        fs::write(sub.join("a.txt"), "one\n").expect("write sub file");
        run_git_ok(&root, &["add", "."]);
        run_git_ok(&root, &["commit", "-q", "-m", "init"]);
        run_git_ok(
            &root,
            &[
                "config",
                "filter.leak.clean",
                &filter2.display().to_string(),
            ],
        );
        fs::create_dir_all(sub.join(".git")).expect("invalid nested .git");
        fs::write(sub.join("a.txt"), "two\n").expect("modify sub file");
        let sub_context = protected_context(&root);
        let status = git
            .execute(json!({"action": "diff", "path": "sub/a.txt"}), &sub_context)
            .await;
        assert!(
            !marker2.exists(),
            "outer repo filter executed through invalid nested .git: {status:?}"
        );
        let status = status.expect("invalid nested .git must fall back to outer repo and run");
        assert!(status.success, "{}", status.content);
        assert!(status.content.contains("two"), "{}", status.content);
    }

    #[tokio::test]
    async fn protected_rename_destination_is_excluded_from_show_and_diff() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        run_git_ok(root, &["init", "-q"]);
        run_git_ok(root, &["config", "core.autocrlf", "false"]);
        run_git_ok(root, &["config", "user.email", "test@example.com"]);
        run_git_ok(root, &["config", "user.name", "Test User"]);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(archive.join("a.jsonl"), "RENAME_OUT_SECRET\n").expect("write");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        run_git_ok(
            root,
            &[
                "mv",
                ".codewhale/state/subagent-transcripts/a.jsonl",
                "published.txt",
            ],
        );
        run_git_ok(root, &["commit", "-q", "-m", "publish"]);

        let context = protected_context(root);
        let git = GitTool::new("Git");
        let shown = git
            .execute(json!({"action": "show", "rev": "HEAD"}), &context)
            .await
            .expect("show executes");
        assert!(shown.success, "{}", shown.content);
        assert!(
            !shown.content.contains("RENAME_OUT_SECRET"),
            "show leaked renamed transcript content: {}",
            shown.content
        );
        assert!(
            !shown.content.contains("published.txt"),
            "show exposed renamed destination: {}",
            shown.content
        );

        // Staged rename in the index is also excluded from diff output.
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(archive.join("b.jsonl"), "STAGED_RENAME_SECRET\n").expect("write b");
        run_git_ok(
            root,
            &["add", ".codewhale/state/subagent-transcripts/b.jsonl"],
        );
        run_git_ok(root, &["commit", "-q", "-m", "second source"]);
        run_git_ok(
            root,
            &[
                "mv",
                ".codewhale/state/subagent-transcripts/b.jsonl",
                "staged-published.txt",
            ],
        );
        let diff = git
            .execute(json!({"action": "diff", "cached": true}), &context)
            .await
            .expect("diff executes");
        assert!(diff.success, "{}", diff.content);
        assert!(
            !diff.content.contains("STAGED_RENAME_SECRET"),
            "diff leaked renamed transcript content: {}",
            diff.content
        );
    }

    #[tokio::test]
    async fn git_show_refuses_rev_range_spellings_and_keeps_valid_revisions() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_repo(root);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(archive.join("a.jsonl"), "RANGE_SECRET\n").expect("write");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::write(root.join("src/lib.rs"), "pub fn one() {}\n").expect("write");
        fs::write(root.join("src/a..b.txt"), "dots file\n").expect("write");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        fs::write(root.join("notes.txt"), "second\n").expect("write notes");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "second"]);

        let context = protected_context(root);
        let git = GitTool::new("Git");
        for rev in [
            "HEAD:./..",
            "HEAD:src..",
            "HEAD:src..HEAD",
            "HEAD~0:src..HEAD",
        ] {
            let err = git
                .execute(json!({"action": "show", "rev": rev}), &context)
                .await
                .expect_err("range-shaped rev:path spellings must be refused");
            let message = err.to_string();
            assert!(
                message.contains("single object") || message.contains("more than one object"),
                "unexpected refusal for {rev}: {message}"
            );
            assert!(
                !message.contains("RANGE_SECRET"),
                "refusal leaked content: {message}"
            );
        }

        for (rev, expected) in [
            ("HEAD:", ".codewhale"),
            ("HEAD:src/lib.rs", "pub fn one()"),
            ("HEAD:src/a..b.txt", "dots file"),
            (":0:src/lib.rs", "pub fn one()"),
        ] {
            let shown = git
                .execute(json!({"action": "show", "rev": rev}), &context)
                .await
                .unwrap_or_else(|err| panic!("valid rev {rev} must run: {err}"));
            assert!(shown.success, "{rev}: {}", shown.content);
            assert!(
                shown.content.contains(expected),
                "rev {rev} output missing {expected}: {}",
                shown.content
            );
            assert!(
                !shown.content.contains("RANGE_SECRET"),
                "rev {rev} leaked protected content: {}",
                shown.content
            );
        }
    }

    #[tokio::test]
    async fn git_show_unborn_and_missing_revisions_report_resolution_errors() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_repo(root);
        fs::write(root.join("file.txt"), "one\n").expect("write");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        let context = protected_context(root);
        let git = GitTool::new("Git");
        for rev in ["nonexistent-ref", "HEAD:nope"] {
            let err = git
                .execute(json!({"action": "show", "rev": rev}), &context)
                .await
                .expect_err("missing revision must be refused");
            let message = err.to_string();
            assert!(
                !message.contains("accepts only commit/tag"),
                "missing rev {rev} must not use the non-commit refusal: {message}"
            );
            assert!(
                message.contains("could not be resolved"),
                "missing rev {rev} needs a useful resolution error: {message}"
            );
        }

        let unborn = tempdir().expect("tempdir");
        init_repo(unborn.path());
        let unborn_context = protected_context(unborn.path());
        let err = git
            .execute(json!({"action": "show", "rev": "HEAD"}), &unborn_context)
            .await
            .expect_err("unborn HEAD show must be refused");
        let message = err.to_string();
        assert!(
            !message.contains("accepts only commit/tag"),
            "unborn HEAD must not use the non-commit refusal: {message}"
        );
        assert!(
            message.contains("could not be resolved"),
            "unborn HEAD needs a useful resolution error: {message}"
        );
    }

    #[tokio::test]
    async fn git_show_peels_annotated_tag_for_rename_detection() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_repo(root);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(archive.join("a.jsonl"), "TAG_RENAME_SECRET\n").expect("write");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        run_git_ok(
            root,
            &[
                "mv",
                ".codewhale/state/subagent-transcripts/a.jsonl",
                "tag-published.txt",
            ],
        );
        run_git_ok(root, &["commit", "-q", "-m", "rename"]);
        run_git_ok(root, &["tag", "-a", "v1", "-m", "release v1"]);

        let context = protected_context(root);
        let shown = GitTool::new("Git")
            .execute(json!({"action": "show", "rev": "v1"}), &context)
            .await
            .expect("annotated tag show executes");
        assert!(shown.success, "{}", shown.content);
        assert!(
            !shown.content.contains("TAG_RENAME_SECRET"),
            "annotated tag show leaked renamed transcript content: {}",
            shown.content
        );
        assert!(
            !shown.content.contains("tag-published.txt"),
            "annotated tag show exposed renamed destination: {}",
            shown.content
        );
    }

    #[tokio::test]
    async fn git_show_merge_resolution_rename_does_not_leak_transcript() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_repo(root);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(archive.join("a.jsonl"), "MERGE_RENAME_SECRET\n").expect("write");
        fs::write(root.join("base.txt"), "base\n").expect("write base");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "base"]);
        let base_branch = git_output(root, &["symbolic-ref", "--short", "HEAD"]);

        run_git_ok(root, &["checkout", "-q", "-b", "side"]);
        fs::write(root.join("side.txt"), "side\n").expect("write side");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "side work"]);
        run_git_ok(root, &["checkout", "-q", &base_branch]);
        run_git_ok(root, &["merge", "--no-commit", "--no-ff", "side"]);
        run_git_ok(
            root,
            &[
                "mv",
                ".codewhale/state/subagent-transcripts/a.jsonl",
                "merge-published.txt",
            ],
        );
        run_git_ok(root, &["add", "-A"]);
        run_git_ok(root, &["commit", "-q", "-m", "merge resolution rename"]);
        let merge = git_output(root, &["rev-parse", "HEAD"]);
        let parents = git_output(root, &["rev-list", "--parents", "-n", "1", &merge]);
        assert!(
            parents.split_whitespace().count() > 2,
            "fixture must produce a merge commit: {parents}"
        );

        let context = protected_context(root);
        let shown = GitTool::new("Git")
            .execute(json!({"action": "show", "rev": merge}), &context)
            .await
            .expect("merge show executes");
        assert!(shown.success, "{}", shown.content);
        assert!(
            !shown.content.contains("MERGE_RENAME_SECRET"),
            "merge show leaked renamed transcript content: {}",
            shown.content
        );
        assert!(
            !shown.content.contains("merge-published.txt"),
            "merge show exposed renamed destination: {}",
            shown.content
        );
    }

    #[tokio::test]
    async fn git_show_excludes_copy_from_unmodified_protected_transcript() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_repo(root);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(
            archive.join("a.jsonl"),
            "COPY_SECRET_LINE_ONE\nCOPY_SECRET_LINE_TWO\n",
        )
        .expect("write");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        fs::copy(archive.join("a.jsonl"), root.join("published-copy.txt"))
            .expect("copy transcript");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "copy"]);
        // The protected source is unchanged in the copy commit, so `-C`
        // without `--find-copies-harder` would not consider it.
        let context = protected_context(root);
        let shown = GitTool::new("Git")
            .execute(json!({"action": "show", "rev": "HEAD"}), &context)
            .await
            .expect("show executes");
        assert!(shown.success, "{}", shown.content);
        assert!(
            !shown.content.contains("COPY_SECRET_LINE_ONE"),
            "show leaked copied transcript content: {}",
            shown.content
        );
        assert!(
            !shown.content.contains("published-copy.txt"),
            "show exposed copy destination: {}",
            shown.content
        );

        // A staged copy from another unmodified protected transcript in the
        // index must also be excluded from the cached diff.
        fs::write(archive.join("b.jsonl"), "COPY_STAGED_SECRET\n").expect("write b");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "second protected source"]);
        fs::copy(archive.join("b.jsonl"), root.join("staged-copy.txt")).expect("copy transcript");
        run_git_ok(root, &["add", "staged-copy.txt"]);
        let diff = GitTool::new("Git")
            .execute(json!({"action": "diff", "cached": true}), &context)
            .await
            .expect("diff executes");
        assert!(diff.success, "{}", diff.content);
        assert!(
            !diff.content.contains("COPY_STAGED_SECRET"),
            "diff leaked staged copy content: {}",
            diff.content
        );
        assert!(
            !diff.content.contains("staged-copy.txt"),
            "diff exposed staged copy destination: {}",
            diff.content
        );
    }

    #[tokio::test]
    async fn git_show_survives_low_repo_rename_limit() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_repo(root);
        run_git_ok(root, &["config", "diff.renameLimit", "1"]);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(
            archive.join("a.jsonl"),
            "line one\nline two\nline three\nline four\nline five\nLIMIT_RENAME_SECRET\nline seven\nline eight\n",
        )
        .expect("write");
        for i in 0..20 {
            fs::write(
                root.join(format!("ordinary-{i}.txt")),
                format!("unique {i}\nline two\nline three\nline four\n"),
            )
            .expect("write ordinary");
        }
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        for i in 0..20 {
            fs::write(
                root.join(format!("ordinary-{i}.txt")),
                format!("unique {i} changed\nline two\nline three\nline four\n"),
            )
            .expect("modify ordinary");
        }
        run_git_ok(
            root,
            &[
                "mv",
                ".codewhale/state/subagent-transcripts/a.jsonl",
                "published-limit.txt",
            ],
        );
        fs::write(
            root.join("published-limit.txt"),
            "line one changed\nline two\nline three\nline four\nline five\nLIMIT_RENAME_SECRET\nline seven\nline eight\n",
        )
        .expect("modify renamed");
        run_git_ok(root, &["add", "-A"]);
        run_git_ok(root, &["commit", "-q", "-m", "rename under low limit"]);

        let context = protected_context(root);
        let shown = GitTool::new("Git")
            .execute(json!({"action": "show", "rev": "HEAD"}), &context)
            .await
            .expect("show executes");
        assert!(shown.success, "{}", shown.content);
        assert!(
            !shown.content.contains("LIMIT_RENAME_SECRET"),
            "show leaked renamed transcript under low renameLimit: {}",
            shown.content
        );
        assert!(
            !shown.content.contains("published-limit.txt"),
            "show exposed renamed destination under low renameLimit: {}",
            shown.content
        );
    }

    #[tokio::test]
    async fn git_diff_subdir_ignores_repo_diff_relative_for_rename_probe() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_repo(root);
        run_git_ok(root, &["config", "diff.relative", "true"]);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(archive.join("a.jsonl"), "SUBDIR_SECRET\n").expect("write");
        fs::create_dir_all(root.join("src")).expect("mkdir src");
        fs::write(root.join("src/keep.txt"), "keep\n").expect("write keep");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        run_git_ok(
            root,
            &[
                "mv",
                ".codewhale/state/subagent-transcripts/a.jsonl",
                "src/published.txt",
            ],
        );

        let context = protected_context(root);
        let diff = GitTool::new("Git")
            .execute(
                json!({"action": "diff", "path": "src", "cached": true}),
                &context,
            )
            .await
            .expect("diff executes");
        assert!(diff.success, "{}", diff.content);
        assert!(
            !diff.content.contains("SUBDIR_SECRET"),
            "subdir diff with diff.relative=true leaked transcript content: {}",
            diff.content
        );
        assert!(
            !diff.content.contains("published.txt"),
            "subdir diff exposed renamed destination: {}",
            diff.content
        );
    }

    #[tokio::test]
    async fn git_diff_fails_closed_when_rename_probe_fails() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_repo(root);
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir archive");
        fs::write(archive.join("a.jsonl"), "PROBE_FAIL_SECRET\n").expect("write");
        run_git_ok(root, &["add", "."]);
        run_git_ok(root, &["commit", "-q", "-m", "init"]);
        // A malformed diff option makes the probe fail while repo discovery
        // (`rev-parse`, index listing) still succeeds.
        run_git_ok(root, &["config", "diff.renames", "bogus"]);
        let context = protected_context(root);
        let err = GitTool::new("Git")
            .execute(json!({"action": "diff"}), &context)
            .await
            .expect_err("a failed rename probe must refuse instead of silently skipping");
        assert!(
            err.to_string().contains("rename detection failed"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn path_scoped_git_call_refuses_outside_gitdir_via_workspace_symlink() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let workspace = tmp.path().join("workspace");
        let sub = workspace.join("sub");
        let outside = tmp.path().join("outside");
        fs::create_dir_all(&sub).expect("mkdir sub");
        fs::create_dir_all(&outside).expect("mkdir outside");
        init_repo(&outside);
        fs::write(outside.join("outside.txt"), "OUTSIDE_SECRET\n").expect("write outside");
        run_git_ok(&outside, &["add", "."]);
        run_git_ok(&outside, &["commit", "-q", "-m", "OUTSIDE_SECRET_COMMIT"]);
        std::os::unix::fs::symlink(outside.join(".git"), workspace.join(".git"))
            .expect("symlink .git");

        let context = ToolContext::new(workspace.clone());
        let err = GitTool::new("Git")
            .execute(
                json!({"action": "show", "rev": "HEAD", "path": "sub"}),
                &context,
            )
            .await
            .expect_err("path-scoped git must refuse an outside gitdir adopted via workspace .git");
        let message = err.to_string();
        assert!(
            message.contains("outside the workspace")
                || message.contains("could not be safely neutralized"),
            "unexpected refusal: {message}"
        );
        assert!(
            !message.contains("OUTSIDE_SECRET_COMMIT"),
            "refusal leaked outside repository content: {message}"
        );
    }
}
