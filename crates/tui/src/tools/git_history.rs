//! Git history tools: `git_log`, `git_show`, and `git_blame`.
//!
//! These tools provide read-only access to commit history and attribution
//! without exposing arbitrary shell execution.

use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use serde_json::{Value, json};

use super::git::MAX_OUTPUT_CHARS;
use super::process::drain_truncated;
use super::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    optional_bool, optional_str, optional_u64, required_str,
};

const DEFAULT_LOG_MAX_COUNT: u64 = 20;
const MAX_LOG_MAX_COUNT: u64 = 200;
const DEFAULT_UNIFIED: u64 = 3;
const MAX_UNIFIED: u64 = 50;
const DEFAULT_BLAME_START_LINE: u64 = 1;
const DEFAULT_BLAME_MAX_LINES: u64 = 200;
const MAX_BLAME_MAX_LINES: u64 = 2_000;

/// Tool for reading recent commit history.
pub struct GitLogTool;

#[async_trait]
impl ToolSpec for GitLogTool {
    fn name(&self) -> &'static str {
        "git_log"
    }

    fn model_visible(&self) -> bool {
        false
    }

    fn description(&self) -> &'static str {
        "Run `git log` in the workspace with optional path and author/date filters."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Optional subdirectory or file path to scope history to."
                },
                "max_count": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_LOG_MAX_COUNT,
                    "default": DEFAULT_LOG_MAX_COUNT,
                    "description": "Maximum number of commits to return."
                },
                "author": {
                    "type": "string",
                    "description": "Optional git author filter (same semantics as `git log --author`)."
                },
                "since": {
                    "type": "string",
                    "description": "Optional lower date bound, e.g. '2 weeks ago' or ISO date."
                },
                "until": {
                    "type": "string",
                    "description": "Optional upper date bound, e.g. 'yesterday' or ISO date."
                }
            },
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Sandboxable]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let git_ctx = resolve_git_context(context, optional_str(&input, "path")?)?;
        let max_count =
            optional_u64(&input, "max_count", DEFAULT_LOG_MAX_COUNT)?.clamp(1, MAX_LOG_MAX_COUNT);
        let author = optional_str(&input, "author")?.map(ToOwned::to_owned);
        let since = optional_str(&input, "since")?.map(ToOwned::to_owned);
        let until = optional_str(&input, "until")?.map(ToOwned::to_owned);

        let mut args = vec![
            "-c".to_string(),
            "core.quotepath=false".to_string(),
            "log".to_string(),
            "--no-color".to_string(),
            // Match diff/show: repo-configured external diff, textconv, and
            // submodule log helpers must not run from a nominal history read.
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "--submodule=short".to_string(),
            format!("--max-count={max_count}"),
            "--date=iso-strict".to_string(),
            "--pretty=format:%H%nAuthor: %an <%ae>%nDate: %ad%nSubject: %s%n".to_string(),
        ];
        if let Some(author) = &author {
            args.push(format!("--author={author}"));
        }
        if let Some(since) = &since {
            args.push(format!("--since={since}"));
        }
        if let Some(until) = &until {
            args.push(format!("--until={until}"));
        }
        if let Some(pathspec) = &git_ctx.pathspec {
            args.push("--".to_string());
            args.push(pathspec.display().to_string());
        }

        let command_str = format_command(&git_ctx.working_dir, &args);
        let output = super::git::run_git_command_with_workspace(
            &context.workspace,
            &git_ctx.working_dir,
            &args,
        )
        .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Ok(
                ToolResult::error(format!("git log failed: {}", stderr.trim())).with_metadata(
                    json!({
                        "command": command_str,
                        "exit_code": output.status.code(),
                        "stderr": stderr.trim(),
                    }),
                ),
            );
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let (content, truncated, omitted_chars) = truncate_with_note(&stdout, MAX_OUTPUT_CHARS);
        // A drain grace that gave up on a pipe still holding output means the
        // stdout above is partial; surface that like any other truncation.
        let truncated = truncated || drain_truncated(&output);
        Ok(ToolResult::success(content).with_metadata(json!({
            "command": command_str,
            "working_dir": git_ctx.working_dir,
            "pathspec": git_ctx.pathspec,
            "max_count": max_count,
            "author": author,
            "since": since,
            "until": until,
            "truncated": truncated,
            "omitted_chars": omitted_chars,
        })))
    }
}

/// Tool for showing a specific commit with optional patch/stat output.
pub struct GitShowTool;

#[async_trait]
impl ToolSpec for GitShowTool {
    fn name(&self) -> &'static str {
        "git_show"
    }

    fn model_visible(&self) -> bool {
        false
    }

    fn description(&self) -> &'static str {
        "Run `git show` for a specific revision with optional patch and stats."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "rev": {
                    "type": "string",
                    "description": "Revision to show (commit SHA, tag, branch, or ref expression)."
                },
                "path": {
                    "type": "string",
                    "description": "Optional subdirectory or file path to scope output."
                },
                "patch": {
                    "type": "boolean",
                    "default": true,
                    "description": "Include patch hunks (default true)."
                },
                "stat": {
                    "type": "boolean",
                    "default": true,
                    "description": "Include --stat summary (default true)."
                },
                "unified": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_UNIFIED,
                    "default": DEFAULT_UNIFIED,
                    "description": "Context lines for patch output when patch=true."
                }
            },
            "required": ["rev"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Sandboxable]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let rev = validate_git_rev(required_str(&input, "rev")?)?;
        let git_ctx = resolve_git_context(context, optional_str(&input, "path")?)?;
        let patch = optional_bool(&input, "patch", true)?;
        let stat = optional_bool(&input, "stat", true)?;
        let unified = optional_u64(&input, "unified", DEFAULT_UNIFIED)?.min(MAX_UNIFIED);

        let mut args = vec![
            // Pin readable unicode paths, matching the status/diff pins: a repo config `core.quotepath=true` would otherwise C-quote non-ASCII filenames.
            "-c".to_string(),
            "core.quotepath=false".to_string(),
            "show".to_string(),
            // Explicit format: repository config `format.pretty` must not be
            // able to select `%G?`-style placeholders that invoke gpg helpers
            // during a nominally read-only show.
            "--format=medium".to_string(),
            "--no-color".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "--submodule=short".to_string(),
        ];
        if patch {
            args.push(format!("--unified={unified}"));
        } else {
            args.push("--no-patch".to_string());
        }
        if stat {
            args.push("--stat".to_string());
        }
        args.push(rev.to_string());
        let exclusions =
            super::git::guard_git_output_paths(context, &git_ctx.working_dir, Some(rev)).await?;
        if git_ctx.pathspec.is_some() || !exclusions.is_empty() {
            args.push("--".to_string());
            if let Some(pathspec) = &git_ctx.pathspec {
                args.push(pathspec.display().to_string());
            }
            args.extend(exclusions);
        }

        let command_str = format_command(&git_ctx.working_dir, &args);
        let output = super::git::run_git_command_with_workspace(
            &context.workspace,
            &git_ctx.working_dir,
            &args,
        )
        .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Ok(ToolResult::error(format!(
                "git show failed for '{rev}': {}",
                stderr.trim()
            ))
            .with_metadata(json!({
                "command": command_str,
                "exit_code": output.status.code(),
                "stderr": stderr.trim(),
            })));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let (content, truncated, omitted_chars) = truncate_with_note(&stdout, MAX_OUTPUT_CHARS);
        let truncated = truncated || drain_truncated(&output);
        Ok(ToolResult::success(content).with_metadata(json!({
            "command": command_str,
            "working_dir": git_ctx.working_dir,
            "pathspec": git_ctx.pathspec,
            "rev": rev,
            "patch": patch,
            "stat": stat,
            "unified": if patch { Some(unified) } else { None },
            "truncated": truncated,
            "omitted_chars": omitted_chars,
        })))
    }
}

/// Tool for attributing lines in a file to commits and authors.
pub struct GitBlameTool;

#[async_trait]
impl ToolSpec for GitBlameTool {
    fn name(&self) -> &'static str {
        "git_blame"
    }

    fn model_visible(&self) -> bool {
        false
    }

    fn description(&self) -> &'static str {
        "Run `git blame` on a file with optional revision and line-range controls."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Path to a tracked file within the workspace."
                },
                "rev": {
                    "type": "string",
                    "description": "Optional revision to blame against (default: HEAD)."
                },
                "start_line": {
                    "type": "integer",
                    "minimum": 1,
                    "default": DEFAULT_BLAME_START_LINE,
                    "description": "First line to include in blame output."
                },
                "max_lines": {
                    "type": "integer",
                    "minimum": 1,
                    "maximum": MAX_BLAME_MAX_LINES,
                    "default": DEFAULT_BLAME_MAX_LINES,
                    "description": "Maximum number of lines to include."
                },
                "porcelain": {
                    "type": "boolean",
                    "default": false,
                    "description": "When true, emit `--line-porcelain` output."
                }
            },
            "required": ["path"],
            "additionalProperties": false
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::ReadOnly, ToolCapability::Sandboxable]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn supports_parallel(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let path_str = required_str(&input, "path")?;
        let resolved_path = context.resolve_path(path_str)?;
        let metadata = fs::metadata(&resolved_path).map_err(|e| {
            ToolError::invalid_input(format!(
                "Path does not exist or is not accessible: {path_str} ({e})"
            ))
        })?;
        if !metadata.is_file() {
            return Err(ToolError::invalid_input(format!(
                "Path must point to a file: {path_str}"
            )));
        }

        let working_dir = resolved_path.parent().ok_or_else(|| {
            ToolError::invalid_input(format!("Path has no parent directory: {path_str}"))
        })?;
        let pathspec = pathspec_from(working_dir, &resolved_path);
        let rev = validate_git_rev(optional_str(&input, "rev")?.unwrap_or("HEAD"))?;
        let start_line = optional_u64(&input, "start_line", DEFAULT_BLAME_START_LINE)?.max(1);
        let max_lines = optional_u64(&input, "max_lines", DEFAULT_BLAME_MAX_LINES)?
            .clamp(1, MAX_BLAME_MAX_LINES);
        let end_line = start_line.saturating_add(max_lines.saturating_sub(1));
        let porcelain = optional_bool(&input, "porcelain", false)?;

        let mut args = vec![
            "-c".to_string(),
            "core.quotepath=false".to_string(),
            "blame".to_string(),
            "--date=iso".to_string(),
            // Repo-configured textconv must not inject protected transcript
            // bytes through an ordinary blamed file, matching diff/show.
            "--no-textconv".to_string(),
            // Do not print historical filenames from before a rename out of
            // the protected archive (e.g. `^abc .codewhale/state/... (…)`).
            "--no-follow".to_string(),
            format!("-L{start_line},{end_line}"),
        ];
        if porcelain {
            args.push("--line-porcelain".to_string());
        }
        args.push(rev.to_string());
        args.push("--".to_string());
        args.push(pathspec.display().to_string());

        let command_str = format_command(working_dir, &args);
        let output =
            super::git::run_git_command_with_workspace(&context.workspace, working_dir, &args)
                .await?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Ok(ToolResult::error(format!(
                "git blame failed for '{path_str}' at '{rev}': {}",
                stderr.trim()
            ))
            .with_metadata(json!({
                "command": command_str,
                "exit_code": output.status.code(),
                "stderr": stderr.trim(),
            })));
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        let (content, truncated, omitted_chars) = truncate_with_note(&stdout, MAX_OUTPUT_CHARS);
        let truncated = truncated || drain_truncated(&output);
        Ok(ToolResult::success(content).with_metadata(json!({
            "command": command_str,
            "working_dir": working_dir,
            "pathspec": pathspec,
            "rev": rev,
            "start_line": start_line,
            "max_lines": max_lines,
            "porcelain": porcelain,
            "truncated": truncated,
            "omitted_chars": omitted_chars,
        })))
    }
}

struct GitContext {
    working_dir: PathBuf,
    pathspec: Option<PathBuf>,
}

fn resolve_git_context(context: &ToolContext, path: Option<&str>) -> Result<GitContext, ToolError> {
    let workspace = canonical_or_workspace(&context.workspace);
    let mut working_dir = workspace.clone();
    let mut pathspec = None;
    let mut single_file_scope = false;

    if let Some(raw) = path {
        let resolved = context.resolve_path(raw)?;
        let metadata = fs::metadata(&resolved).map_err(|e| {
            ToolError::invalid_input(format!(
                "Path does not exist or is not accessible: {raw} ({e})"
            ))
        })?;

        if metadata.is_dir() {
            working_dir = resolved;
            pathspec = Some(PathBuf::from("."));
        } else {
            single_file_scope = metadata.is_file();
            let parent = resolved.parent().ok_or_else(|| {
                ToolError::invalid_input(format!("Path has no parent directory: {raw}"))
            })?;
            working_dir = parent.to_path_buf();
            pathspec = Some(pathspec_from(&working_dir, &resolved));
        }
    }

    // Directory-scoped `log`/`show` runs rooted at or below the protected
    // transcript subtree are refused for parity with the status resolver: the
    // gating belongs at the resolver so a future pathspec cannot walk the
    // archive. As with the status resolver, the reach predicate canonicalizes
    // (and lexically normalizes) both sides so a symlinked/non-normalized
    // state root still fires. A single ordinary file inside the state
    // directory (for example a tracked `.codewhale/state/constitution.json`)
    // stays admitted: its narrow pathspec names only that file, and protected
    // files are already refused by `context.resolve_path` before this line.
    // `git blame` does not go through this resolver at all — it resolves the
    // file path directly through `context.resolve_path`, which likewise
    // refuses protected archive and state-file paths.
    if !single_file_scope
        && let Some(transcripts) = context.protected_subagent_transcripts()
        && transcripts.scoped_status_reveals_transcripts(&working_dir)
    {
        return Err(ToolError::permission_denied(
            "The raw sub-agent transcript is reserved for the host.",
        ));
    }

    if !working_dir.exists() {
        return Err(ToolError::invalid_input(format!(
            "Working directory does not exist: {}",
            working_dir.display()
        )));
    }

    Ok(GitContext {
        working_dir,
        pathspec,
    })
}

fn validate_git_rev(rev: &str) -> Result<&str, ToolError> {
    let trimmed = rev.trim();
    if trimmed.is_empty() {
        return Err(ToolError::invalid_input(
            "git revision must not be empty".to_string(),
        ));
    }
    if trimmed.starts_with('-') {
        return Err(ToolError::invalid_input(
            "git revision must not start with '-'".to_string(),
        ));
    }
    if trimmed.chars().any(char::is_whitespace) {
        return Err(ToolError::invalid_input(
            "git revision must not contain whitespace".to_string(),
        ));
    }
    if trimmed
        .chars()
        .any(|ch| ch == '\0' || ch.is_ascii_control())
    {
        return Err(ToolError::invalid_input(
            "git revision must not contain control characters".to_string(),
        ));
    }
    // Return the normalized spelling so callers pass exactly the revision
    // that was validated (leading/trailing whitespace never reaches git).
    Ok(trimmed)
}

fn canonical_or_workspace(workspace: &Path) -> PathBuf {
    workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf())
}

fn pathspec_from(working_dir: &Path, resolved: &Path) -> PathBuf {
    match resolved.strip_prefix(working_dir) {
        Ok(rel) if rel.as_os_str().is_empty() => PathBuf::from("."),
        Ok(rel) => rel.to_path_buf(),
        Err(_) => PathBuf::from("."),
    }
}

fn format_command(working_dir: &Path, args: &[String]) -> String {
    format!(
        "git -C {} {}",
        working_dir.display(),
        args.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(" ")
    )
}

fn truncate_with_note(text: &str, max_chars: usize) -> (String, bool, usize) {
    if text.chars().count() <= max_chars {
        return (text.to_string(), false, 0);
    }
    let end = char_boundary_index(text, max_chars);
    let truncated = &text[..end];
    let omitted_chars = text
        .chars()
        .count()
        .saturating_sub(truncated.chars().count());
    let note = format!(
        "\n\n[output truncated to {max_chars} characters; {omitted_chars} characters omitted]"
    );
    (format!("{truncated}{note}"), true, omitted_chars)
}

fn char_boundary_index(text: &str, max_chars: usize) -> usize {
    if max_chars == 0 {
        return 0;
    }
    for (count, (idx, _)) in text.char_indices().enumerate() {
        if count == max_chars {
            return idx;
        }
    }
    text.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dependencies::ExternalTool as _;
    use std::fs;
    use std::path::Path;
    use tempfile::tempdir;

    fn git_available() -> bool {
        crate::dependencies::Git::available()
    }

    fn run_git(root: &Path, args: &[&str]) {
        let status = crate::dependencies::Git::status(args, root).expect("git should spawn");
        assert!(status.success(), "git {args:?} failed");
    }

    fn init_git_repo(root: &Path) {
        run_git(root, &["init", "-q"]);
        run_git(root, &["config", "core.autocrlf", "false"]);
        run_git(root, &["config", "user.email", "test@example.com"]);
        run_git(root, &["config", "user.name", "Test User"]);
    }

    fn commit_all(root: &Path, message: &str) {
        run_git(root, &["add", "."]);
        run_git(root, &["commit", "-q", "-m", message]);
    }

    #[tokio::test]
    async fn git_log_lists_recent_commits() {
        if !git_available() {
            return;
        }

        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());
        fs::write(tmp.path().join("file.txt"), "one\n").expect("write");
        commit_all(tmp.path(), "first");
        fs::write(tmp.path().join("file.txt"), "two\n").expect("write");
        commit_all(tmp.path(), "second");

        let ctx = ToolContext::new(tmp.path());
        let result = GitLogTool
            .execute(json!({ "max_count": 1 }), &ctx)
            .await
            .expect("execute");
        assert!(result.success);
        assert!(result.content.contains("Subject: second"));
    }

    #[tokio::test]
    async fn git_show_returns_patch_for_revision() {
        if !git_available() {
            return;
        }

        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());
        fs::write(tmp.path().join("file.txt"), "one\n").expect("write");
        commit_all(tmp.path(), "first");
        fs::write(tmp.path().join("file.txt"), "one\ntwo\n").expect("write");
        commit_all(tmp.path(), "second");

        let ctx = ToolContext::new(tmp.path());
        let result = GitShowTool
            .execute(json!({ "rev": "HEAD", "stat": false }), &ctx)
            .await
            .expect("execute");
        assert!(result.success);
        assert!(result.content.contains("diff --git"));
        assert!(result.content.contains("+two"));
    }

    #[tokio::test]
    async fn git_show_rejects_option_like_revision() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path());
        let err = GitShowTool
            .execute(json!({ "rev": "--stat" }), &ctx)
            .await
            .expect_err("option-shaped rev should fail before git runs");
        assert!(matches!(err, ToolError::InvalidInput { .. }));
        assert!(err.to_string().contains("must not start with '-'"));
    }

    #[tokio::test]
    async fn git_show_rejects_whitespace_revision_payload() {
        let tmp = tempdir().expect("tempdir");
        let ctx = ToolContext::new(tmp.path());
        let err = GitShowTool
            .execute(
                json!({ "rev": "HEAD --output=/tmp/codewhale-git-show" }),
                &ctx,
            )
            .await
            .expect_err("whitespace rev payload should fail before git runs");
        assert!(matches!(err, ToolError::InvalidInput { .. }));
        assert!(err.to_string().contains("must not contain whitespace"));
    }

    #[tokio::test]
    async fn git_blame_reports_author_for_range() {
        if !git_available() {
            return;
        }

        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());
        let src = tmp.path().join("src");
        fs::create_dir_all(&src).expect("mkdir");
        let file = src.join("lib.rs");
        fs::write(&file, "pub fn one() -> i32 { 1 }\n").expect("write");
        commit_all(tmp.path(), "first");
        fs::write(&file, "pub fn one() -> i32 { 2 }\n").expect("write");
        commit_all(tmp.path(), "second");

        let ctx = ToolContext::new(tmp.path());
        let result = GitBlameTool
            .execute(
                json!({
                    "path": "src/lib.rs",
                    "start_line": 1,
                    "max_lines": 1
                }),
                &ctx,
            )
            .await
            .expect("execute");
        assert!(result.success);
        assert!(result.content.contains("Test User"));
    }

    #[tokio::test]
    async fn git_blame_rejects_option_like_revision() {
        let tmp = tempdir().expect("tempdir");
        let file = tmp.path().join("file.txt");
        fs::write(&file, "one\n").expect("write");
        let ctx = ToolContext::new(tmp.path());
        let err = GitBlameTool
            .execute(
                json!({ "path": "file.txt", "rev": "--contents=/tmp/x" }),
                &ctx,
            )
            .await
            .expect_err("option-shaped rev should fail before git runs");
        assert!(matches!(err, ToolError::InvalidInput { .. }));
        assert!(err.to_string().contains("must not start with '-'"));
    }

    #[tokio::test]
    async fn git_blame_rejects_whitespace_revision_payload() {
        let tmp = tempdir().expect("tempdir");
        let file = tmp.path().join("file.txt");
        fs::write(&file, "one\n").expect("write");
        let ctx = ToolContext::new(tmp.path());
        let err = GitBlameTool
            .execute(
                json!({ "path": "file.txt", "rev": "HEAD --contents=/tmp/codewhale-git-blame" }),
                &ctx,
            )
            .await
            .expect_err("whitespace rev payload should fail before git runs");
        assert!(matches!(err, ToolError::InvalidInput { .. }));
        assert!(err.to_string().contains("must not contain whitespace"));
    }

    #[tokio::test]
    async fn git_history_scoped_into_the_state_directory_refuses() {
        use crate::compaction::ModelHistoryProjection;

        let workspace = tempdir().expect("tempdir");
        let root = workspace.path();
        let state = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&state).expect("mkdir");
        fs::write(state.join("abc123.jsonl"), "{}").expect("write");
        fs::write(root.join(".codewhale/state/constitution.json"), "{}\n").expect("write");
        if git_available() {
            init_git_repo(root);
        }

        let state_root = root.to_path_buf();
        let mut context = ToolContext::new(root.to_path_buf()).with_state_namespace("host-session");
        context.model_history_projection = Some(
            ModelHistoryProjection::new(|_| {}).with_protected_subagent_transcripts(
                state_root.clone(),
                context.state_namespace.clone(),
            ),
        );

        let err = resolve_git_context(&context, Some(".codewhale/state"))
            .err()
            .expect("scoped history at the state directory must refuse");
        assert!(
            matches!(err, ToolError::PermissionDenied { .. }),
            "expected a permission refusal, got: {err:?}"
        );
        assert!(
            err.to_string().contains("reserved for the host"),
            "scoped history at the state directory must refuse: {err:?}"
        );

        let err = resolve_git_context(
            &context,
            Some(".codewhale/state/subagent-transcripts/abc123.jsonl"),
        )
        .err()
        .expect("a file inside the archive must refuse");
        assert!(
            err.to_string().contains("reserved for the host"),
            "a file inside the archive must refuse: {err:?}"
        );

        resolve_git_context(&context, None).expect("workspace-root history stays admitted");
        resolve_git_context(&context, Some(".codewhale"))
            .expect("`.codewhale`-scoped history stays admitted");

        // A single ordinary tracked state file narrows the pathspec to that
        // file, so it stays admitted even though its parent is the state
        // directory.
        resolve_git_context(&context, Some(".codewhale/state/constitution.json"))
            .expect("a scoped ordinary state file stays admitted for history");

        let bare = ToolContext::new(root.to_path_buf()).with_state_namespace("host-session");
        resolve_git_context(&bare, Some(".codewhale/state"))
            .expect("a projection-less context keeps the historical behavior");
    }

    #[tokio::test]
    async fn git_blame_refuses_protected_transcript_archive_and_state_file() {
        use crate::compaction::ModelHistoryProjection;

        let workspace = tempdir().expect("tempdir");
        let root = workspace.path();
        let archive = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&archive).expect("mkdir");
        fs::write(archive.join("abc123.jsonl"), "{}").expect("write transcript");
        fs::write(root.join(".codewhale/state/subagents.v1.json"), "{}").expect("write state");

        let state_root = root.to_path_buf();
        let mut context = ToolContext::new(root.to_path_buf()).with_state_namespace("host-session");
        context.model_history_projection = Some(
            ModelHistoryProjection::new(|_| {})
                .with_protected_subagent_transcripts(state_root, context.state_namespace.clone()),
        );

        for path in [
            ".codewhale/state/subagent-transcripts/abc123.jsonl",
            ".codewhale/state/subagents.v1.json",
        ] {
            let err = GitBlameTool
                .execute(json!({ "path": path }), &context)
                .await
                .expect_err("blame on a protected file must refuse");
            assert!(
                err.to_string().contains("reserved for the host"),
                "blame on {path} must refuse: {err:?}"
            );
        }

        if !git_available() {
            return;
        }
        // A sibling ordinary state file stays blamed normally.
        let ordinary = root.join(".codewhale/state/constitution.json");
        fs::write(&ordinary, "line one\n").expect("write ordinary");
        init_git_repo(root);
        commit_all(root, "init");
        let result = GitBlameTool
            .execute(
                json!({ "path": ".codewhale/state/constitution.json" }),
                &context,
            )
            .await
            .expect("ordinary state file blame executes");
        assert!(result.success, "{}", result.content);
    }

    #[tokio::test]
    async fn git_log_pins_diff_helper_defenses_and_normalizes_revision() {
        assert_eq!(validate_git_rev("  HEAD \n").expect("trimmed rev"), "HEAD");
        assert!(validate_git_rev(" \t ").is_err());
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());
        fs::write(tmp.path().join("file.txt"), "one\n").expect("write");
        commit_all(tmp.path(), "first");
        let ctx = ToolContext::new(tmp.path());
        let result = GitLogTool.execute(json!({}), &ctx).await.expect("execute");
        assert!(result.success, "{}", result.content);
        let command = result
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("command"))
            .and_then(Value::as_str)
            .expect("command metadata");
        for flag in ["--no-ext-diff", "--no-textconv", "--submodule=short"] {
            assert!(
                command.contains(flag),
                "git log argv must pin {flag}: {command}"
            );
        }
    }

    #[tokio::test]
    async fn git_blame_errors_for_non_file_path() {
        if !git_available() {
            return;
        }

        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());

        let ctx = ToolContext::new(tmp.path());
        let result = GitBlameTool
            .execute(json!({ "path": "." }), &ctx)
            .await
            .expect_err("directory path should fail");
        assert!(matches!(result, ToolError::InvalidInput { .. }));
    }

    #[tokio::test]
    async fn git_show_overrides_repository_format_pretty() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());
        fs::write(tmp.path().join("file.txt"), "one\n").expect("write");
        commit_all(tmp.path(), "first");
        run_git(
            tmp.path(),
            &["config", "format.pretty", "format:REPO_FORMAT_INJECTED%n"],
        );

        let ctx = ToolContext::new(tmp.path());
        let result = GitShowTool
            .execute(json!({ "rev": "HEAD", "stat": false }), &ctx)
            .await
            .expect("execute");
        assert!(result.success, "{}", result.content);
        assert!(
            !result.content.contains("REPO_FORMAT_INJECTED"),
            "repository format.pretty must not control git show output: {}",
            result.content
        );
        assert!(result.content.contains("first"), "{}", result.content);
    }

    #[tokio::test]
    async fn git_blame_refuses_repo_ignore_revs_file_pointing_at_protected_state() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());
        let state = tmp.path().join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&state).expect("mkdir");
        fs::write(
            state.join("abc.jsonl"),
            "{\"agent_id\":\"SECRET_AGENT_ID_XYZ\"}\n",
        )
        .expect("write transcript");
        fs::write(tmp.path().join("file.txt"), "one\n").expect("write");
        commit_all(tmp.path(), "first");
        run_git(
            tmp.path(),
            &[
                "config",
                "blame.ignoreRevsFile",
                ".codewhale/state/subagent-transcripts/abc.jsonl",
            ],
        );

        let ctx = ToolContext::new(tmp.path());
        let err = GitBlameTool
            .execute(
                json!({ "path": "file.txt", "start_line": 1, "max_lines": 10 }),
                &ctx,
            )
            .await
            .expect_err("repo config reading protected state must fail closed");
        let msg = err.to_string();
        assert!(msg.contains("protected sub-agent state"), "{msg}");
        assert!(
            !msg.contains("SECRET_AGENT_ID_XYZ"),
            "protected content must not echo through blame: {msg}"
        );
    }

    #[tokio::test]
    async fn git_show_excludes_dynamic_temp_ledger_paths() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());
        let state = tmp.path().join(".codewhale/state");
        fs::create_dir_all(&state).expect("mkdir");
        fs::write(state.join("subagents.v1.999.1.tmp"), "TEMP_LEDGER_SECRET").expect("write temp");
        commit_all(tmp.path(), "add temp ledger");
        fs::remove_file(state.join("subagents.v1.999.1.tmp")).expect("remove temp");
        commit_all(tmp.path(), "remove temp");

        let ctx = ToolContext::new(tmp.path().to_path_buf()).with_default_protected_state();
        let result = GitShowTool
            .execute(json!({ "rev": "HEAD", "stat": false }), &ctx)
            .await
            .expect("execute");
        assert!(result.success, "{}", result.content);
        assert!(
            !result.content.contains("TEMP_LEDGER_SECRET"),
            "temp ledger content leaked: {}",
            result.content
        );
        assert!(
            !result.content.contains("subagents.v1.999.1.tmp"),
            "temp ledger path leaked: {}",
            result.content
        );
    }
}
