//! Git power tools: `git_status` and `git_diff`.
//!
//! These tools are read-only wrappers around common git inspection commands,
//! scoped to the workspace and optionally to a sub-path within it.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::dependencies::ExternalTool;

use super::process::drain_truncated;
use super::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
    optional_bool, optional_str, optional_u64,
};

/// Inline cap on git stdout, in characters. The shell-tool spillover helpers
/// are not a drop-in here: `shell_output::truncate_with_meta` is hard-wired to
/// the shell tools' 30KB budget and their cargo/rustc preserved-summary
/// heuristics, and the spill writers in `truncate.rs` need a tool-call id plus
/// ownership publication these call sites do not carry. Oversized results are
/// still spilled engine-side by the evidence router (`truncate.rs`, applied to
/// every tool result before fan-out) at its own thresholds, so raising this cap
/// only moves when the transcript copy condenses. Shared with `git_history`,
/// which applies the same cap to the same kind of output.
pub(super) const MAX_OUTPUT_CHARS: usize = 100_000;
const DEFAULT_UNIFIED: u64 = 3;
const MAX_UNIFIED: u64 = 50;

/// Total wall-clock budget for one git subprocess. Pathological repositories
/// (textconv/diff-driver helpers, huge worktrees, network-backed remotes
/// reached by innocent-looking reads) previously could hang the turn forever.
const GIT_COMMAND_BUDGET: Duration = Duration::from_secs(120);

// === GitStatusTool ===

/// Tool for reading the concise git status of the workspace.
pub struct GitStatusTool;

#[async_trait]
impl ToolSpec for GitStatusTool {
    fn name(&self) -> &'static str {
        "git_status"
    }

    fn model_visible(&self) -> bool {
        false
    }

    fn description(&self) -> &'static str {
        "Run `git status --porcelain=v1 -b` in the workspace (optionally scoped to a path)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Optional subdirectory or file to scope the status to (must be within the workspace)."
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

        let mut args = vec![
            "-c".to_string(),
            "core.quotepath=false".to_string(),
            // Pin the collapsed untracked-directory semantics: a repo config
            // `status.showUntrackedFiles=all` would otherwise escalate the
            // admitted root status to listing every untracked file name,
            // including transcript filenames inside the protected archive.
            "-c".to_string(),
            "status.showUntrackedFiles=normal".to_string(),
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "-b".to_string(),
        ];
        if let Some(pathspec) = &git_ctx.pathspec {
            args.push("--".to_string());
            args.push(pathspec.display().to_string());
        }

        let command_str = format_command(&git_ctx.working_dir, &args);
        let output =
            run_git_command_with_workspace(&context.workspace, &git_ctx.working_dir, &args).await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = format!("git status failed: {}", stderr.trim());
            return Ok(ToolResult::error(message).with_metadata(json!({
                "command": command_str,
                "exit_code": output.status.code(),
                "stderr": stderr.trim(),
            })));
        }

        let raw_stdout = String::from_utf8_lossy(&output.stdout);
        let filtered_stdout =
            filter_protected_status_output(context, &git_ctx.working_dir, &raw_stdout).await?;
        let stdout = filtered_stdout.as_deref().unwrap_or(raw_stdout.as_ref());
        let (content, truncated, omitted_chars) = truncate_with_note(stdout, MAX_OUTPUT_CHARS);
        // A drain grace that gave up on a pipe still holding output means the
        // stdout above is partial; surface that like any other truncation.
        let truncated = truncated || drain_truncated(&output);

        Ok(ToolResult::success(content).with_metadata(json!({
            "command": command_str,
            "working_dir": git_ctx.working_dir,
            "pathspec": git_ctx.pathspec,
            "truncated": truncated,
            "omitted_chars": omitted_chars,
        })))
    }
}

// === GitDiffTool ===

/// Tool for reading git diffs in the workspace.
pub struct GitDiffTool;

#[async_trait]
impl ToolSpec for GitDiffTool {
    fn name(&self) -> &'static str {
        "git_diff"
    }

    fn model_visible(&self) -> bool {
        false
    }

    fn description(&self) -> &'static str {
        "Run `git diff` in the workspace with sensible defaults and safe truncation."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": {
                    "type": "string",
                    "description": "Optional subdirectory or file to scope the diff to (must be within the workspace)."
                },
                "cached": {
                    "type": "boolean",
                    "description": "When true, diff staged changes (`--cached`)."
                },
                "unified": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": MAX_UNIFIED,
                    "default": DEFAULT_UNIFIED,
                    "description": "Number of context lines to include around changes."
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
        let cached = optional_bool(&input, "cached", false)?;
        let unified = optional_u64(&input, "unified", DEFAULT_UNIFIED)?.min(MAX_UNIFIED);

        let mut args = vec![
            "-c".to_string(),
            "core.quotepath=false".to_string(),
            "diff".to_string(),
            "--no-color".to_string(),
            "--no-ext-diff".to_string(),
            "--no-textconv".to_string(),
            "--submodule=short".to_string(),
            format!("--unified={unified}"),
        ];
        if cached {
            args.push("--cached".to_string());
        }
        let exclusions = guard_git_output_paths(context, &git_ctx.working_dir, None).await?;
        if git_ctx.pathspec.is_some() || !exclusions.is_empty() {
            args.push("--".to_string());
            if let Some(pathspec) = &git_ctx.pathspec {
                args.push(pathspec.display().to_string());
            }
            args.extend(exclusions);
        }

        let command_str = format_command(&git_ctx.working_dir, &args);
        let output =
            run_git_command_with_workspace(&context.workspace, &git_ctx.working_dir, &args).await?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let message = format!("git diff failed: {}", stderr.trim());
            return Ok(ToolResult::error(message).with_metadata(json!({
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
            "cached": cached,
            "unified": unified,
            "truncated": truncated,
            "omitted_chars": omitted_chars,
        })))
    }
}

// === Helpers ===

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
            // For file paths, run from the parent and scope to the file name.
            single_file_scope = metadata.is_file();
            let parent = resolved.parent().ok_or_else(|| {
                ToolError::invalid_input(format!("Path has no parent directory: {raw}"))
            })?;
            working_dir = parent.to_path_buf();
            pathspec = Some(pathspec_from(&working_dir, &resolved));
        }
    }

    // A directory-scoped `git status` at or below the state directory -
    // including the protected transcript archive itself - would surface the
    // protected subtree by name through the collapsed untracked entry (`??
    // subagent-transcripts/`) or list entries inside the archive: the same
    // discovery class the walks hide. Scoped walks above that level (workspace
    // root, `.codewhale`) stay admitted; their status output is filtered to
    // drop entries at or within the archive subtree (a tracked sibling under
    // `.codewhale/state/` can make a root-scoped status print the archive
    // directory name even though gitignore cannot hide tracked files). A
    // single ordinary file inside the state directory (for example a tracked
    // `.codewhale/state/constitution.json`) is admitted: its pathspec names
    // only that file, and protected files are already refused by
    // `resolve_candidate_path` before this line. Note the predicate is a
    // REACH check on the working directory, not `protects(working_dir)`.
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

/// Filter protected transcript archive paths out of `git status --porcelain`
/// output when the host projection is attached. Porcelain paths are relative
/// to the repository top level, so resolve that root (under the same bounded
/// runner) to compute the archive's relative spelling. Returns `None` when no
/// projection is attached so callers keep the historical unfiltered behavior.
pub(super) async fn filter_protected_status_output(
    context: &ToolContext,
    working_dir: &Path,
    status_output: &str,
) -> Result<Option<String>, ToolError> {
    let Some(transcripts) = context.protected_subagent_transcripts() else {
        return Ok(None);
    };
    if status_output.is_empty() {
        return Ok(Some(String::new()));
    }
    let repo_root = repo_toplevel_with_workspace(&context.workspace, working_dir)
        .await
        .ok_or_else(|| {
            ToolError::execution_failed(
                "git status output could not be filtered: repository root is unavailable",
            )
        })?;
    let filtered = transcripts
        .filter_git_status_output(status_output, &repo_root)
        .ok_or_else(|| {
            ToolError::execution_failed(
                "git status output could not be filtered: protected path mapping failed",
            )
        })?;
    Ok(Some(filtered))
}

/// Guard `git diff` / `git show` path exposure when the host projection is
/// attached: returns `:(top,exclude,literal)` pathspecs excluding the archive
/// from the repository diff/commit patch, and refuses `<rev>:<path>` (and
/// index `:path` / `:<stage>:path`) arguments naming a protected blob/tree.
/// Returns an empty vec with zero extra subprocesses when no projection is
/// attached; fails closed when the repository root or prefix mapping cannot
/// be resolved safely. Exclusion-only pathspecs apply repo-wide without
/// narrowing `git diff` or `git show` to the current directory.
///
/// Git tree listings ignore pathspec exclusions entirely (verified
/// empirically), so an admitted ancestor `rev:path` (e.g.
/// `HEAD:.codewhale/state`) would print the protected archive's directory
/// name. Path sides at or below the state directory are therefore refused for
/// a `rev:path` argument (the `git show` caller passes `Some(rev)`) for both
/// the repo-root and cwd joins, while `HEAD:` (empty path) and
/// `HEAD:.codewhale` stay admitted — their non-recursive listings show only
/// the generic `.codewhale/`/`state/` names. Unlike the scoped-path resolvers,
/// `rev:path` keeps this conservative at/below-state-dir refusal even for an
/// ordinary tracked state file: the guard only sees a raw path string, not a
/// resolved file scope, and a recursive tree listing below the state
/// directory would expose the archive name.
pub(super) async fn guard_git_output_paths(
    context: &ToolContext,
    working_dir: &Path,
    rev: Option<&str>,
) -> Result<Vec<String>, ToolError> {
    guard_git_output_paths_with_range(context, working_dir, rev, None).await
}

/// Range-aware form of [`guard_git_output_paths`]. `range_args` carries the
/// exact revision arguments a caller puts after `git diff` (for example
/// `--cached <base>`, `<base>...HEAD`, `<base>`, or `HEAD`) so the
/// rename/copy probe runs over the same revision range the real diff uses.
/// A `None` range keeps the legacy probe over the working-tree and cached
/// diffs; `tasks.rs` and `git_diff` continue to call the 3-argument wrapper.
pub(super) async fn guard_git_output_paths_with_range(
    context: &ToolContext,
    working_dir: &Path,
    rev: Option<&str>,
    range_args: Option<&[String]>,
) -> Result<Vec<String>, ToolError> {
    let Some(transcripts) = context.protected_subagent_transcripts() else {
        return Ok(Vec::new());
    };
    if !crate::dependencies::Git::available() {
        return Err(ToolError::not_available(
            "git is not installed or not in PATH",
        ));
    }
    let workspace_root = context.workspace.as_path();
    let repo_root = repo_toplevel_with_workspace(workspace_root, working_dir)
        .await
        .ok_or_else(|| {
            ToolError::execution_failed(
                "git diff/show could not be filtered: repository root is unavailable",
            )
        })?;
    let repo_canonical = crate::sandbox::read_guard::canonicalize_for_check(&repo_root);
    if transcripts.protects_with_resolved(&repo_root, &repo_canonical) {
        return Err(transcript_permission_error());
    }
    // A repository rooted at or inside the state directory (e.g. a git
    // top-level equal to `.codewhale/state`) admits single-file path scopes
    // and tree-listing revisions whose pathspec exclusions git ignores; refuse
    // the whole repository scope, mirroring the status/diff directory gate.
    if transcripts.scoped_status_reveals_transcripts(&repo_root) {
        return Err(transcript_permission_error());
    }
    let mut rename_probe_rev: Option<String> = None;
    if let Some(rev) = rev {
        match rev_colon_path(rev) {
            RevColonPath::CommitPath {
                rev: rev_side,
                path,
            } => {
                // Peel the revision side before touching any path: a raw tree
                // OID + `:path` is relative to that tree, so checking only
                // `repo_root.join(path)` would miss protected blobs inside it.
                // Tree/blob revisions ignore the exclusion pathspecs below.
                ensure_commit_rev(workspace_root, working_dir, rev_side).await?;
                if !path.is_empty() {
                    check_rev_path(path, working_dir, &repo_root, &transcripts)?;
                }
                // Validate the FULL `<rev>:<path>` argument resolves to one
                // object. Git parses forms like `HEAD:./..`, `HEAD:src..`, or
                // `HEAD:src..HEAD` as commit ranges (printing every commit in
                // the range and ignoring pathspec exclusions); a full-rev
                // `rev-parse --verify` rejects those while still accepting a
                // legitimate filename containing `..` such as `HEAD:src/a..b`.
                require_single_rev_object(workspace_root, working_dir, rev).await?;
            }
            RevColonPath::IndexPath(path) => {
                if !path.is_empty() {
                    check_rev_path(path, working_dir, &repo_root, &transcripts)?;
                }
                require_single_rev_object(workspace_root, working_dir, rev).await?;
            }
            RevColonPath::NoPath {
                rev: rev_side,
                message_search,
            } => {
                // A rev with no `:<path>` can still name a tree or blob
                // directly (raw OID, or a tag pointing at one); git ignores
                // pathspec exclusions when showing such an object, so require
                // the rev to peel to a commit when protected state is active.
                // The peeled commit id (never the original spelling) is what
                // the rename probe runs against, so an annotated tag's header
                // cannot desynchronize metadata parsing.
                if message_search {
                    rename_probe_rev = Some(
                        require_single_rev_object(workspace_root, working_dir, rev_side).await?,
                    );
                } else {
                    rename_probe_rev =
                        Some(ensure_commit_rev(workspace_root, working_dir, rev_side).await?);
                }
            }
            RevColonPath::Ambiguous => {
                return Err(ToolError::invalid_input(
                    "Git revision brace or escape syntax is ambiguous; refusing to resolve `<rev>:<path>`.",
                ));
            }
        }
    }
    let Some(prefixes) = transcripts.archive_prefixes_relative_to(&repo_root) else {
        return Err(ToolError::execution_failed(
            "git diff/show could not be filtered: protected path mapping failed",
        ));
    };
    if prefixes.is_empty() && !transcripts.archive_is_outside_repo(&repo_root) {
        return Err(ToolError::execution_failed(
            "git diff/show could not be filtered: protected path mapping failed",
        ));
    }
    if prefixes.iter().any(String::is_empty) {
        // Belt-and-suspenders mirror of the status-side drop-all: an empty
        // prefix means the repo root resolves to (or inside) the archive,
        // which the repo-root protection check above already refuses; refuse
        // rather than ever format a degenerate empty `:(top,exclude,literal)`
        // pattern.
        return Err(ToolError::execution_failed(
            "git diff/show could not be filtered: protected path mapping failed",
        ));
    }
    if prefixes.is_empty() {
        // No protected path lies inside this repository (verified above via
        // archive_is_outside_repo): skip the expensive rename/copy probes and
        // emit no pathspec exclusions.
        return Ok(Vec::new());
    }
    let magic = if cfg!(any(target_os = "macos", target_os = "windows")) {
        ":(icase,top,exclude,literal)"
    } else {
        ":(top,exclude,literal)"
    };
    let mut exclusions: Vec<String> = prefixes
        .into_iter()
        .map(|prefix| format!("{magic}{prefix}"))
        .collect();
    // Pre-upgrade ledger temp leaves (`subagents.v1.<pid>.<seq>.tmp`) created
    // after scope construction are not in the frozen literal spellings;
    // exclude them with a glob under every protected state directory that
    // lies inside this repository.
    let glob_magic = if cfg!(any(target_os = "macos", target_os = "windows")) {
        ":(icase,top,exclude,glob)"
    } else {
        ":(top,exclude,glob)"
    };
    let repo_literal = crate::sandbox::read_guard::normalize_lexically_for_check(&repo_root);
    for state_dir in transcripts.state_directories() {
        for repo in [repo_literal.as_path(), repo_canonical.as_path()] {
            let Some(components) =
                crate::sandbox::read_guard::path_strip_prefix_folded(&state_dir, repo)
            else {
                continue;
            };
            let mut relative = String::new();
            let mut utf8 = true;
            for (index, component) in components.iter().enumerate() {
                let Some(part) = component.to_str() else {
                    utf8 = false;
                    break;
                };
                if index > 0 {
                    relative.push('/');
                }
                relative.push_str(part);
            }
            if !utf8 {
                continue;
            }
            let pattern = if relative.is_empty() {
                format!("{glob_magic}subagents.v1.*.tmp")
            } else {
                format!("{glob_magic}{relative}/subagents.v1.*.tmp")
            };
            if !exclusions.contains(&pattern) {
                exclusions.push(pattern);
            }
        }
    }
    // Excluding only the protected source path makes git treat a rename/copy
    // out of the archive as a brand-new file at the unprotected destination,
    // printing the full transcript content. Exclude those destinations too.
    let rename_destinations = if let Some(rev_probe) = rename_probe_rev.as_deref() {
        protected_rename_destinations_for_rev(
            workspace_root,
            working_dir,
            &repo_root,
            &transcripts,
            rev_probe,
        )
        .await?
    } else if rev.is_some() {
        Vec::new()
    } else if let Some(range_args) = range_args {
        protected_rename_destinations_for_diff(
            workspace_root,
            working_dir,
            &repo_root,
            &transcripts,
            range_args,
        )
        .await?
    } else {
        let mut destinations = Vec::new();
        for cached in [false, true] {
            let mut extra = Vec::new();
            if cached {
                extra.push("--cached".to_string());
            }
            let args = rename_probe_args("diff", &extra);
            let output = run_git_command_with_workspace(workspace_root, working_dir, &args).await?;
            ensure_rename_probe_succeeded(
                &output,
                if cached {
                    "cached diff"
                } else {
                    "working-tree diff"
                },
            )?;
            collect_protected_rename_destinations(
                &output.stdout,
                &repo_root,
                &transcripts,
                &mut destinations,
            )?;
        }
        destinations
    };
    for destination in rename_destinations {
        let exclusion = format!("{magic}{destination}");
        if !exclusions.contains(&exclusion) {
            exclusions.push(exclusion);
        }
    }
    Ok(exclusions)
}

/// Common argument prefix for a rename/copy metadata probe. `--find-copies-harder`
/// makes the probe at least as aggressive as the diff/show it guards (it
/// detects copies from unmodified protected sources too); `-M`/`-C` are
/// explicit so repository `diff.renames=false` cannot weaken the probe. The
/// global runner pins (`-c diff.relative=false -c diff.renameLimit=0`) keep
/// path bases repo-root-relative and rename detection exhaustive for both the
/// probe and the actual diff/show.
fn rename_probe_args(command: &str, extra: &[String]) -> Vec<String> {
    let mut args = vec![
        "-c".to_string(),
        "core.quotepath=false".to_string(),
        command.to_string(),
        "--no-color".to_string(),
        "--no-ext-diff".to_string(),
        "--no-textconv".to_string(),
        "--submodule=short".to_string(),
        "--name-status".to_string(),
        "-z".to_string(),
        "-M".to_string(),
        "-C".to_string(),
        "--find-copies-harder".to_string(),
    ];
    args.extend(extra.iter().cloned());
    args
}

/// Return the destination paths of renames/copies whose source is protected
/// for a revision-based show. `commit` is the peeled commit id (never the
/// user's spelling), so annotated-tag headers never appear in metadata. For
/// merge commits, git's combined `--name-status` is not a single-parent
/// rename list, so each parent is diffed separately and every parent's
/// rename/copy destinations are collected; failure to run any probe refuses
/// the show.
async fn protected_rename_destinations_for_rev(
    workspace_root: &Path,
    working_dir: &Path,
    repo_root: &Path,
    transcripts: &crate::tools::subagent::ProtectedTranscripts,
    commit: &str,
) -> Result<Vec<String>, ToolError> {
    let parents = commit_parents(workspace_root, working_dir, commit).await?;
    let mut destinations = Vec::new();
    if parents.len() > 1 {
        for parent in &parents {
            let args = rename_probe_args("diff", &[parent.clone(), commit.to_string()]);
            let output = run_git_command_with_workspace(workspace_root, working_dir, &args).await?;
            ensure_rename_probe_succeeded(&output, "merge parent diff")?;
            collect_protected_rename_destinations(
                &output.stdout,
                repo_root,
                transcripts,
                &mut destinations,
            )?;
        }
    } else {
        let args = rename_probe_args("show", &["--format=".to_string(), commit.to_string()]);
        let output = run_git_command_with_workspace(workspace_root, working_dir, &args).await?;
        ensure_rename_probe_succeeded(&output, "revision show")?;
        collect_protected_rename_destinations(
            &output.stdout,
            repo_root,
            transcripts,
            &mut destinations,
        )?;
    }
    Ok(destinations)
}

/// Resolve one commit's parent list via `git rev-list --parents -n 1`.
/// Malformed or failed output fails closed so merge detection cannot
/// silently fall back to combined-diff metadata.
async fn commit_parents(
    workspace_root: &Path,
    working_dir: &Path,
    commit: &str,
) -> Result<Vec<String>, ToolError> {
    let args = vec![
        "rev-list".to_string(),
        "--parents".to_string(),
        "-n".to_string(),
        "1".to_string(),
        commit.to_string(),
    ];
    let output = run_git_command_with_workspace(workspace_root, working_dir, &args).await?;
    if !output.status.success() {
        return Err(ToolError::execution_failed(format!(
            "git merge-parent detection failed while filtering protected state: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut lines = stdout.lines().filter(|line| !line.trim().is_empty());
    let Some(line) = lines.next() else {
        return Err(ToolError::execution_failed(
            "git merge-parent detection returned no commit while filtering protected state",
        ));
    };
    if lines.next().is_some() {
        return Err(ToolError::execution_failed(
            "git merge-parent detection returned more than one commit while filtering protected state",
        ));
    }
    let mut tokens = line.split_whitespace();
    let Some(commit_id) = tokens.next() else {
        return Err(ToolError::execution_failed(
            "git merge-parent detection returned a malformed record",
        ));
    };
    if !is_single_object_id(commit_id) {
        return Err(ToolError::execution_failed(
            "git merge-parent detection returned a non-object commit id",
        ));
    }
    let parents: Vec<String> = tokens.map(str::to_string).collect();
    if parents.iter().any(|parent| !is_single_object_id(parent)) {
        return Err(ToolError::execution_failed(
            "git merge-parent detection returned a malformed parent id",
        ));
    }
    Ok(parents)
}

/// Probe an exact `git diff <revision_args...>` range for renames/copies out
/// of protected state. Used by range-based diff callers (`review`, `verify`).
async fn protected_rename_destinations_for_diff(
    workspace_root: &Path,
    working_dir: &Path,
    repo_root: &Path,
    transcripts: &crate::tools::subagent::ProtectedTranscripts,
    revision_args: &[String],
) -> Result<Vec<String>, ToolError> {
    let args = rename_probe_args("diff", revision_args);
    let output = run_git_command_with_workspace(workspace_root, working_dir, &args).await?;
    ensure_rename_probe_succeeded(&output, "diff range")?;
    let mut destinations = Vec::new();
    collect_protected_rename_destinations(
        &output.stdout,
        repo_root,
        transcripts,
        &mut destinations,
    )?;
    Ok(destinations)
}

fn ensure_rename_probe_succeeded(
    output: &std::process::Output,
    stage: &str,
) -> Result<(), ToolError> {
    let stderr = String::from_utf8_lossy(&output.stderr);
    check_rename_probe_result(output.status.success(), &stderr, stage)
}

fn check_rename_probe_result(success: bool, stderr: &str, stage: &str) -> Result<(), ToolError> {
    if !success {
        return Err(ToolError::execution_failed(format!(
            "git rename detection failed while filtering protected state ({stage}): {}",
            stderr.trim()
        )));
    }
    if stderr
        .to_ascii_lowercase()
        .contains("rename detection was skipped")
    {
        return Err(ToolError::execution_failed(format!(
            "git skipped rename detection while filtering protected state ({stage}); refusing to emit a diff/show that could expose a protected rename"
        )));
    }
    Ok(())
}

fn collect_protected_rename_destinations(
    output: &[u8],
    repo_root: &Path,
    transcripts: &crate::tools::subagent::ProtectedTranscripts,
    destinations: &mut Vec<String>,
) -> Result<(), ToolError> {
    if output.is_empty() {
        return Ok(());
    }
    let mut tokens: Vec<&[u8]> = output.split(|byte| *byte == 0).collect();
    // `-z` records are NUL-terminated; drop exactly one trailing empty token.
    // Interior empties stay and fail the status/path checks below.
    if tokens.last().is_some_and(|token| token.is_empty()) {
        tokens.pop();
    }
    let mut index = 0;
    while index < tokens.len() {
        let status_bytes = tokens[index];
        index += 1;
        let status = std::str::from_utf8(status_bytes).map_err(|_| {
            ToolError::execution_failed(
                "git rename metadata carries a non-UTF-8 status token; refusing diff/show",
            )
        })?;
        let two_paths = classify_git_name_status(status)?;
        let paths_needed = if two_paths { 2 } else { 1 };
        if index + paths_needed > tokens.len() {
            return Err(ToolError::execution_failed(
                "git rename metadata ended before all reported paths were present",
            ));
        }
        if !two_paths {
            // Ordinary `M\0path\0` / `A\0path\0` record.
            let path = tokens[index];
            if path.is_empty() {
                return Err(ToolError::execution_failed(
                    "git diff metadata carries an empty path; refusing diff/show",
                ));
            }
            index += 1;
            continue;
        }
        let old_path = path_from_git_metadata(tokens[index])?;
        let new_path = path_from_git_metadata(tokens[index + 1])?;
        index += 2;
        if old_path.as_os_str().is_empty() || new_path.as_os_str().is_empty() {
            return Err(ToolError::execution_failed(
                "git rename metadata carries an empty path; refusing diff/show",
            ));
        }
        let protected = transcripts.protects(&repo_root.join(&old_path))
            || transcripts.scoped_status_reveals_transcripts(&repo_root.join(&old_path));
        if protected {
            let Some(destination) = new_path.to_str() else {
                return Err(ToolError::execution_failed(
                    "protected rename destination path is not UTF-8; refusing diff/show",
                ));
            };
            #[cfg(windows)]
            let destination = destination.replace('\\', "/");
            #[cfg(not(windows))]
            let destination = destination.to_string();
            destinations.push(destination);
        }
    }
    Ok(())
}

/// Strict single-parent `--name-status` grammar: `R`/`C` with a numeric
/// similarity score (two paths), or one of the single-letter statuses
/// (`A|C|D|M|T|U|X|B`, one path). Tag headers, combined-merge tokens such as
/// `DD`/`RR`, and anything else refuse rather than being skipped.
fn classify_git_name_status(status: &str) -> Result<bool, ToolError> {
    let bytes = status.as_bytes();
    match bytes {
        [b'R' | b'C', rest @ ..]
            if !rest.is_empty() && rest.iter().all(|byte| byte.is_ascii_digit()) =>
        {
            Ok(true)
        }
        [b'A' | b'C' | b'D' | b'M' | b'T' | b'U' | b'X' | b'B'] => Ok(false),
        _ => {
            let shown: String = status.chars().take(32).collect();
            Err(ToolError::execution_failed(format!(
                "git rename metadata carries an unrecognized status token {shown:?}; refusing diff/show"
            )))
        }
    }
}

fn path_from_git_metadata(bytes: &[u8]) -> Result<PathBuf, ToolError> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt as _;
        Ok(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes)
            .map(PathBuf::from)
            .map_err(|_| ToolError::execution_failed("git rename metadata is not UTF-8"))
    }
}

/// Classification of a git revision that may carry a `:<path>` suffix.
#[derive(Debug, PartialEq, Eq)]
enum RevColonPath<'a> {
    /// Revision with no tree path. `message_search` marks `:/regex`, which
    /// searches commit messages instead of naming a tree object.
    NoPath { rev: &'a str, message_search: bool },
    /// Index lookup (`:path` / `:<stage>:path`); no revision side.
    IndexPath(&'a str),
    /// `<rev>:<path>` with a validated, ambiguity-free revision side.
    CommitPath { rev: &'a str, path: &'a str },
    /// Brace/escape/quote or other syntax where our parser could disagree
    /// with git's actual rev/path split; callers must fail closed.
    Ambiguous,
}

/// Whether `rev` is a revision spelling whose rev/path split we can trust.
///
/// Git's revision grammar accepts brace and escape forms (`^{/regex}@{...}`,
/// quotes, character classes) whose `:` handling differs from a small
/// in-process parser. We deliberately admit only ordinary revision spellings
/// (optionally with a `^{}`/`^{commit}` peel suffix) whenever protected state
/// is active; anything outside that tiny grammar is refused instead of
/// risking a split that hides a protected path from the guard.
fn rev_side_is_trusted(rev: &str) -> bool {
    let core = rev
        .strip_suffix("^{commit}")
        .or_else(|| rev.strip_suffix("^{}"))
        .unwrap_or(rev);
    !core.is_empty()
        && !core.contains("..")
        && !core.chars().any(|ch| {
            matches!(
                ch,
                '{' | '}' | '\\' | '[' | ']' | '"' | '\'' | '*' | '?' | '!'
            )
        })
}

/// Extract the path side of `<rev>:<path>` / `:<path>` / `:<stage>:<path>`.
/// `:/regex` searches commit messages rather than naming a tree path.
///
/// When protected state is active we refuse any rev side outside
/// [`rev_side_is_trusted`]: a parser that mirrors only some of git's brace /
/// escape / regex rev grammar can be forced to split at a different colon
/// than git does (for example `HEAD^{/}[{]:}:...`), turning a protected path
/// into an unprotected-looking suffix. Fail-closed on ambiguous syntax is the
/// only safe contract here.
fn rev_colon_path(rev: &str) -> RevColonPath<'_> {
    if let Some(rest) = rev.strip_prefix(':') {
        if rest.starts_with('/') {
            return RevColonPath::NoPath {
                rev,
                message_search: true,
            };
        }
        let bytes = rest.as_bytes();
        if bytes.len() >= 2 && matches!(bytes[0], b'0'..=b'3') && bytes[1] == b':' {
            return RevColonPath::IndexPath(&rest[2..]);
        }
        return RevColonPath::IndexPath(rest);
    }
    let Some(colon) = rev.find(':') else {
        return RevColonPath::NoPath {
            rev,
            message_search: false,
        };
    };
    let rev_side = &rev[..colon];
    let path = &rev[colon + 1..];
    if !rev_side_is_trusted(rev_side) {
        return RevColonPath::Ambiguous;
    }
    RevColonPath::CommitPath {
        rev: rev_side,
        path,
    }
}

/// Require a revision side to peel to a commit, returning the trimmed peeled
/// commit id. This rejects raw tree/blob OIDs and tags-to-trees, whose
/// `git show` output ignores pathspec exclusions. A revision that does not
/// resolve at all (nonexistent ref, unborn HEAD) is an invalid-input error
/// with a useful message instead of the commit/tag refusal; a resolved
/// non-commit object keeps the permission refusal. A range that names more
/// than one object is refused by [`require_single_rev_object`].
async fn ensure_commit_rev(
    workspace_root: &Path,
    working_dir: &Path,
    rev_side: &str,
) -> Result<String, ToolError> {
    require_single_rev_object(workspace_root, working_dir, rev_side).await?;
    let peel = vec![
        "rev-parse".to_string(),
        "--verify".to_string(),
        "--quiet".to_string(),
        "--end-of-options".to_string(),
        format!("{rev_side}^{{commit}}"),
    ];
    let output = run_git_command_with_workspace(workspace_root, working_dir, &peel).await?;
    let peeled = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || !is_single_object_id(&peeled) {
        return Err(ToolError::permission_denied(
            "git show accepts only commit/tag revisions while protected sub-agent state is active.",
        ));
    }
    Ok(peeled)
}

fn is_single_object_id(text: &str) -> bool {
    (text.len() == 40 || text.len() == 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// Require `rev` to resolve to exactly one object id (`git rev-parse
/// --verify` success with one hex line). Git accepts range spellings such as
/// `HEAD~1..HEAD` or `HEAD:src..HEAD` for `git show`, printing every commit
/// in the range and ignoring path exclusions; rejecting multi-line/`^`
/// output (or any failure) closes that bypass. Returns the trimmed object
/// id on success.
async fn require_single_rev_object(
    workspace_root: &Path,
    working_dir: &Path,
    rev: &str,
) -> Result<String, ToolError> {
    let args = vec![
        "rev-parse".to_string(),
        "--verify".to_string(),
        "--quiet".to_string(),
        "--end-of-options".to_string(),
        rev.to_string(),
    ];
    let output = run_git_command_with_workspace(workspace_root, working_dir, &args).await?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    if !output.status.success() || !is_single_object_id(trimmed) {
        let looks_like_range =
            trimmed.contains('\n') || trimmed.contains('^') || rev.contains("..");
        if looks_like_range {
            return Err(ToolError::invalid_input(format!(
                "Git revision '{rev}' names more than one object; git show/diff must receive a single object while protected sub-agent state is active."
            )));
        }
        return Err(ToolError::invalid_input(format!(
            "Git revision '{rev}' could not be resolved to a single object while protected sub-agent state is active."
        )));
    }
    Ok(trimmed.to_string())
}

fn check_rev_path(
    path_part: &str,
    working_dir: &Path,
    repo_root: &Path,
    transcripts: &crate::tools::subagent::ProtectedTranscripts,
) -> Result<(), ToolError> {
    let root_relative = repo_root.join(path_part.trim_start_matches('/'));
    let cwd_relative = working_dir.join(path_part);
    if transcripts.protects(&root_relative)
        || transcripts.protects(&cwd_relative)
        || transcripts.scoped_status_reveals_transcripts(&root_relative)
        || transcripts.scoped_status_reveals_transcripts(&cwd_relative)
    {
        return Err(transcript_permission_error());
    }
    Ok(())
}

fn transcript_permission_error() -> ToolError {
    ToolError::permission_denied("The raw sub-agent transcript is reserved for the host.")
}

#[cfg_attr(not(test), allow(dead_code))]
pub(super) async fn repo_toplevel(working_dir: &Path) -> Option<PathBuf> {
    repo_toplevel_with_workspace(working_dir, working_dir).await
}

async fn repo_toplevel_with_workspace(
    workspace_root: &Path,
    working_dir: &Path,
) -> Option<PathBuf> {
    let out = run_git_command_with_workspace(
        workspace_root,
        working_dir,
        &["rev-parse".to_string(), "--show-toplevel".to_string()],
    )
    .await
    .ok()?;
    if !out.status.success() {
        return None;
    }
    // `git rev-parse --show-toplevel` appends one '\n' to the raw path. Paths
    // may legally end in spaces/tabs or contain '\n'; trimming or splitting
    // lines corrupts repo_root and breaks archive prefix alignment.
    let bytes = out.stdout.strip_suffix(b"\n")?;
    #[cfg(windows)]
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    if bytes.is_empty() || bytes.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(PathBuf::from(std::ffi::OsStr::from_bytes(bytes)))
    }
    #[cfg(not(unix))]
    {
        Some(PathBuf::from(std::str::from_utf8(bytes).ok()?))
    }
}

/// Run one read-only git subprocess under a wall-clock budget.
///
/// The child runs through the crate's bounded runner (process-group kill +
/// reap on expiry, concurrent pipe drains) instead of a blocking
/// `Command::output()` on the executor thread, so a hung git helper fails the
/// call at [`GIT_COMMAND_BUDGET`] rather than stalling the turn forever.
/// Shared with the github tool, whose `ensure_github_repo` and
/// `git_status_porcelain` helpers had the same unbounded blocking shape.
pub(super) async fn run_git_command(
    working_dir: &Path,
    args: &[String],
) -> Result<std::process::Output, ToolError> {
    run_git_command_with_workspace(working_dir, working_dir, args).await
}

/// Workspace-aware runner: filter discovery starts at `working_dir` but
/// treats `workspace_root` as part of the containment territory. Callers with
/// a workspace context use this form so a path-scoped Git call cannot adopt a
/// repository outside the workspace. Callers without a separate workspace
/// root (`tasks.rs`, tests) keep the 2-argument wrapper.
pub(super) async fn run_git_command_with_workspace(
    workspace_root: &Path,
    working_dir: &Path,
    args: &[String],
) -> Result<std::process::Output, ToolError> {
    let Some(mut cmd) = crate::dependencies::Git::tokio_command() else {
        return Err(ToolError::not_available(
            "git is not installed or not in PATH",
        ));
    };
    let null_device = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let inert_git_helper = if cfg!(windows) {
        "cmd.exe /d /c exit 1"
    } else {
        "/usr/bin/false"
    };
    // Repository-configured helpers (`core.fsmonitor`, hooks, content
    // `filter.*` drivers) run in the host process while git performs a
    // nominal read like status/diff; pin them inert before every invocation.
    // `--no-textconv`/`--no-ext-diff` cover their own seams on the callers
    // that take them, but do not cover these. Diff rename-detection settings
    // are pinned globally so the guard's rename/copy probe and the actual
    // diff/show agree: `diff.relative=false` keeps metadata paths
    // repo-root-relative even from a path-scoped subdirectory, and
    // `diff.renameLimit=0` means unlimited in git 2.43 so exhaustive
    // detection cannot be silently skipped by a low repo config limit.
    let mut config_pins: Vec<String> = vec![
        "-c".to_string(),
        "core.fsmonitor=false".to_string(),
        "-c".to_string(),
        format!("core.hooksPath={null_device}"),
        "-c".to_string(),
        "log.showSignature=false".to_string(),
        "-c".to_string(),
        format!("gpg.program={inert_git_helper}"),
        "-c".to_string(),
        "format.pretty=medium".to_string(),
        "-c".to_string(),
        "diff.relative=false".to_string(),
        "-c".to_string(),
        "diff.renameLimit=0".to_string(),
    ];
    let workspace_root_owned = workspace_root.to_path_buf();
    let working_dir_owned = working_dir.to_path_buf();
    let filter_pins = tokio::task::spawn_blocking(move || {
        super::shell::repository_filter_pin_tuples_with_workspace(
            &workspace_root_owned,
            &working_dir_owned,
        )
    })
    .await
    .map_err(|error| {
        ToolError::execution_failed(format!(
            "Git repository configuration discovery could not be scheduled: {error}"
        ))
    })?
    .map_err(|reason| {
        ToolError::permission_denied(format!(
            "Git repository configuration could not be safely neutralized: {reason}"
        ))
    })?;
    if let Some((name, _clean, _smudge, true)) =
        filter_pins.iter().find(|(_, _, _, process)| *process)
    {
        return Err(ToolError::permission_denied(format!(
            "Git repository configures a long-running content filter (`filter.{name}.process`), which cannot be neutralized safely for a read-only Git call"
        )));
    }
    for (name, clean, smudge, _process) in filter_pins {
        for (armed, key, value) in [
            (clean, "clean", "cat".to_string()),
            (smudge, "smudge", "cat".to_string()),
        ] {
            if armed {
                config_pins.push("-c".to_string());
                config_pins.push(format!("filter.{name}.{key}={value}"));
            }
        }
    }
    // Mirror `Git::command`'s `GIT_OPTIONAL_LOCKS=0`; the tokio builder default
    // does not set it, and git status/diff opportunistically refresh the index,
    // which would take `.git/index.lock` out from under the user's own git
    // work (#5617). Genuine writes are unaffected either way.
    cmd.env("GIT_OPTIONAL_LOCKS", "0");
    // A partial-clone/promisor repository would otherwise make a nominal read
    // fetch missing objects from a remote (and run transport helpers such as
    // core.sshCommand). The config scan refuses such repositories outright;
    // this env pin matches the read-only shell lane as defense in depth.
    cmd.env("GIT_NO_LAZY_FETCH", "1");
    // Drop inherited pathspec-paranoia env vars: they disable the
    // `:(top,exclude,literal)` pathspec magic our protected-archive exclusions
    // rely on (GIT_LITERAL_PATHSPECS makes git treat the whole pathspec
    // literally, GIT_GLOB/NOGLOB/ICASE alter matching), so an operator shell
    // exporting one would silently reopen archive patches.
    cmd.env_remove("GIT_LITERAL_PATHSPECS");
    cmd.env_remove("GIT_GLOB_PATHSPECS");
    cmd.env_remove("GIT_NOGLOB_PATHSPECS");
    cmd.env_remove("GIT_ICASE_PATHSPECS");
    // Repository-selection env vars would make `rev-parse --show-toplevel`
    // report a different worktree root than the pathspecs and porcelain rows
    // are computed against, silently misaligning every protected-path prefix.
    cmd.env_remove("GIT_DIR");
    cmd.env_remove("GIT_WORK_TREE");
    cmd.env_remove("GIT_COMMON_DIR");
    cmd.env_remove("GIT_INDEX_FILE");
    // `Command::output()` runs the child with a null stdin; keep that
    // semantics so git never reads (or waits on) our own stdin.
    cmd.stdin(Stdio::null());
    // Keep the operator's user/system config (safe.directory, core.excludesFile,
    // core.autocrlf, and user-configured global filters) intact: blacking it out
    // broke ordinary mounted/container repos and Windows line-ending setups.
    // Repository-controlled helpers are still neutralized by the explicit `-c`
    // pins above and the callers' `--no-textconv`/`--no-ext-diff` flags; ambient
    // per-command env config stays scrubbed.
    cmd.env("GIT_ATTR_NOSYSTEM", "1");
    cmd.env_remove("GIT_CONFIG_PARAMETERS");
    cmd.env_remove("GIT_CONFIG_COUNT");
    cmd.env_remove("GIT_EXTERNAL_DIFF");
    cmd.args(&config_pins).args(args).current_dir(working_dir);
    super::process::run_bounded_child(&mut cmd, None, GIT_COMMAND_BUDGET, "git").await
}

fn format_command(working_dir: &Path, args: &[String]) -> String {
    // `[String]::join` produces the same string as collecting `&str` first, so
    // join the slice directly and skip the intermediate `Vec<&str>` allocation.
    format!("git -C {} {}", working_dir.display(), args.join(" "))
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
    use std::fs;
    use tempfile::tempdir;

    // Pins for the audited git-tool budgets (PR #154 limits review): one git
    // subprocess must stay inside the 120s ceiling shared with the grep walk,
    // and the inline output cap stays at 100k chars (the cap `git_history`
    // now imports from here). The upper bounds are const-asserted (a runtime
    // `assert!` on a constant would trip clippy's `assertions_on_constants`
    // under newer toolchains); the exact values stay runtime pins.
    const _: () = assert!(GIT_COMMAND_BUDGET.as_secs() <= 120);
    const _: () = assert!(MAX_OUTPUT_CHARS == 100_000);

    #[tokio::test]
    async fn git_status_scoped_into_the_state_directory_refuses() {
        use crate::compaction::ModelHistoryProjection;

        if !git_available() {
            return;
        }
        let workspace = tempdir().expect("tempdir");
        let root = workspace.path();
        let state = root.join(".codewhale/state/subagent-transcripts");
        fs::create_dir_all(&state).expect("mkdir");
        fs::write(state.join("abc123.jsonl"), "{}").expect("write");
        fs::write(root.join(".codewhale/state/constitution.json"), "{}\n").expect("write");

        let state_root = root.to_path_buf();
        let mut context = ToolContext::new(root.to_path_buf()).with_state_namespace("host-session");
        context.model_history_projection = Some(
            ModelHistoryProjection::new(|_| {}).with_protected_subagent_transcripts(
                state_root.clone(),
                context.state_namespace.clone(),
            ),
        );

        // At or below the state directory: the scoped walk would print the
        // archive's name and refuses.
        let err = resolve_git_context(&context, Some(".codewhale/state"))
            .err()
            .expect("scoped status at the state directory must refuse");
        assert!(
            err.to_string().contains("reserved for the host"),
            "scoped status at the state directory must refuse: {err:?}"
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

        // A single ordinary tracked state file narrows the pathspec to that
        // file, so it stays admitted even though its parent is the state
        // directory.
        resolve_git_context(&context, Some(".codewhale/state/constitution.json"))
            .expect("a scoped ordinary state file stays admitted");

        // Above the state directory only the generic runtime directory names
        // are visible; those scopes stay admitted.
        resolve_git_context(&context, None).expect("workspace-root status stays admitted");
        resolve_git_context(&context, Some(".codewhale"))
            .expect("`.codewhale`-scoped status stays admitted");

        // Without the projection attached the gate is inert (historical
        // behavior): the same scope resolves.
        let bare = ToolContext::new(root.to_path_buf()).with_state_namespace("host-session");
        resolve_git_context(&bare, Some(".codewhale/state"))
            .expect("a projection-less context keeps the historical behavior");
    }

    #[tokio::test]
    async fn git_status_filters_protected_transcript_archive_entries() {
        use crate::compaction::ModelHistoryProjection;

        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_git_repo(root);
        fs::create_dir_all(root.join(".codewhale/state/subagent-transcripts")).expect("mkdir");
        fs::write(root.join(".codewhale/state/constitution.json"), "{}\n").expect("write");
        fs::write(root.join("notes.txt"), "one\n").expect("write notes");
        commit_all(root, "init");

        fs::write(
            root.join(".codewhale/state/subagent-transcripts/abc123.jsonl"),
            "{}",
        )
        .expect("write transcript");
        fs::write(root.join("notes.txt"), "one\ntwo\n").expect("modify notes");
        fs::write(root.join("ordinary.txt"), "new\n").expect("write untracked");

        let mut context = ToolContext::new(root.to_path_buf()).with_state_namespace("host-session");
        context.model_history_projection = Some(
            ModelHistoryProjection::new(|_| {}).with_protected_subagent_transcripts(
                root.to_path_buf(),
                context.state_namespace.clone(),
            ),
        );
        let tool = GitStatusTool;

        let root_status = tool.execute(json!({}), &context).await.expect("execute");
        assert!(root_status.success, "{}", root_status.content);
        assert!(
            !root_status.content.contains("subagent-transcripts"),
            "projection-attached status must filter the archive path: {}",
            root_status.content
        );
        assert!(
            !root_status.content.contains("abc123"),
            "projection-attached status must filter archive filenames: {}",
            root_status.content
        );
        assert!(
            root_status.content.contains("notes.txt"),
            "ordinary modifications stay visible: {}",
            root_status.content
        );
        assert!(
            root_status.content.contains("ordinary.txt"),
            "ordinary untracked entries stay visible: {}",
            root_status.content
        );

        let scoped_status = tool
            .execute(json!({ "path": ".codewhale" }), &context)
            .await
            .expect("execute");
        assert!(scoped_status.success, "{}", scoped_status.content);
        assert!(
            !scoped_status.content.contains("subagent-transcripts"),
            "`.codewhale`-scoped status must filter the archive path: {}",
            scoped_status.content
        );

        // Without the projection attached the historical output still names
        // the archive directory (a tracked sibling under `.codewhale/state/`
        // prevents git collapsing it away).
        let bare = ToolContext::new(root.to_path_buf());
        let bare_status = tool.execute(json!({}), &bare).await.expect("execute");
        assert!(
            bare_status.content.contains("subagent-transcripts"),
            "projection-less status keeps historical behavior: {}",
            bare_status.content
        );
    }

    #[tokio::test]
    async fn git_status_pins_collapsed_untracked_directory_semantics() {
        use crate::compaction::ModelHistoryProjection;

        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_git_repo(root);
        crate::dependencies::Git::status(&["config", "status.showUntrackedFiles", "all"], root)
            .expect("git config");
        fs::create_dir_all(root.join(".codewhale/state")).expect("mkdir state");
        fs::write(root.join(".codewhale/state/constitution.json"), "{}\n").expect("write");
        commit_all(root, "init");

        fs::create_dir_all(root.join("untracked/sub")).expect("mkdir untracked");
        fs::write(root.join("untracked/sub/file.txt"), "x").expect("write");
        fs::create_dir_all(root.join(".codewhale/state/subagent-transcripts")).expect("mkdir");
        fs::create_dir_all(root.join(".codewhale/state/other")).expect("mkdir");
        fs::write(root.join(".codewhale/state/other/ordinary.txt"), "x").expect("write");
        fs::write(
            root.join(".codewhale/state/subagent-transcripts/abc123.jsonl"),
            "{}",
        )
        .expect("write transcript");

        let mut context = ToolContext::new(root.to_path_buf()).with_state_namespace("host-session");
        context.model_history_projection = Some(
            ModelHistoryProjection::new(|_| {}).with_protected_subagent_transcripts(
                root.to_path_buf(),
                context.state_namespace.clone(),
            ),
        );
        let result = GitStatusTool
            .execute(json!({}), &context)
            .await
            .expect("execute");
        assert!(result.success, "{}", result.content);
        assert!(
            result
                .metadata
                .as_ref()
                .and_then(|m| m.get("command"))
                .and_then(Value::as_str)
                .is_some_and(|command| command.contains("-c status.showUntrackedFiles=normal")),
            "status argv must pin collapsed untracked semantics: {:?}",
            result.metadata
        );
        assert!(
            result.content.contains("?? untracked/"),
            "untracked directories stay collapsed: {}",
            result.content
        );
        assert!(
            !result.content.contains("untracked/sub/file.txt"),
            "repo config must not escalate to individual filenames: {}",
            result.content
        );
        assert!(
            !result.content.contains("subagent-transcripts"),
            "archive path stays filtered: {}",
            result.content
        );
        assert!(
            result.content.contains("?? .codewhale/state/other/"),
            "ordinary state siblings stay visible: {}",
            result.content
        );
    }

    #[test]
    fn rev_colon_path_extracts_blob_and_stage_paths_and_skips_message_search() {
        assert_eq!(
            rev_colon_path("HEAD:foo/bar"),
            RevColonPath::CommitPath {
                rev: "HEAD",
                path: "foo/bar"
            }
        );
        assert_eq!(
            rev_colon_path("HEAD:./foo"),
            RevColonPath::CommitPath {
                rev: "HEAD",
                path: "./foo"
            }
        );
        assert_eq!(
            rev_colon_path(":foo/bar"),
            RevColonPath::IndexPath("foo/bar")
        );
        assert_eq!(
            rev_colon_path(":0:foo/bar"),
            RevColonPath::IndexPath("foo/bar")
        );
        assert_eq!(
            rev_colon_path(":2:.codewhale/x"),
            RevColonPath::IndexPath(".codewhale/x")
        );
        assert_eq!(
            rev_colon_path(":/search msg"),
            RevColonPath::NoPath {
                rev: ":/search msg",
                message_search: true
            }
        );
        assert_eq!(
            rev_colon_path("HEAD~1"),
            RevColonPath::NoPath {
                rev: "HEAD~1",
                message_search: false
            }
        );
        assert_eq!(
            rev_colon_path("HEAD:"),
            RevColonPath::CommitPath {
                rev: "HEAD",
                path: ""
            }
        );
    }

    #[test]
    fn rev_colon_path_fails_closed_on_ambiguous_rev_side_syntax() {
        for rev in [
            // The old brace-aware parser could be made to split at a colon
            // git treats as part of the revision expression.
            "HEAD^{/}[{]:}:.codewhale/state/subagent-transcripts/aaa111.jsonl",
            "HEAD^{/fix:}",
            "HEAD^{/fix:}:.codewhale/state",
            "HEAD@{2024-01-01T12:00:00}:src/lib.rs",
            "HEAD^{/a{b}:c}:.codewhale/state",
            "HEAD^{/a}{/b}:p",
            "HEAD^{/fix\\.bug}:.codewhale/state",
            "a}b:src/lib.rs",
            "HEAD\"{/fix:}\".codewhale/state",
            "HEAD\"a/b:src/lib.rs",
        ] {
            assert_eq!(
                rev_colon_path(rev),
                RevColonPath::Ambiguous,
                "ambiguous rev-side syntax must fail closed: {rev}"
            );
        }

        // No-colon simple revs still classify as NoPath; the guard peels
        // them to a commit before running git show.
        assert_eq!(
            rev_colon_path("HEAD^{commit}"),
            RevColonPath::NoPath {
                rev: "HEAD^{commit}",
                message_search: false
            }
        );
        assert_eq!(
            rev_colon_path("HEAD^{/fix:}"),
            RevColonPath::Ambiguous,
            "any colon-bearing brace group is refused before git sees it"
        );
    }

    #[test]
    fn git_budgets_pin_the_audited_literals() {
        assert_eq!(
            GIT_COMMAND_BUDGET.as_secs(),
            120,
            "the audited git subprocess budget"
        );
        assert_eq!(MAX_OUTPUT_CHARS, 100_000, "the audited inline output cap");
    }

    /// The shared async runner must keep `Git::command`'s `GIT_OPTIONAL_LOCKS=0`
    /// guard: the tokio builder default does not set it, and dropping the line
    /// would silently reintroduce the `.git/index.lock` collision with the
    /// user's own git work (#5617) — the std-path guard test in
    /// `dependencies.rs` cannot see this builder. Source pin (the env var is
    /// only observable on a spawned child).
    #[test]
    fn git_async_runner_keeps_the_optional_locks_guard() {
        let src = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/tools/git.rs"));
        assert!(
            src.contains("cmd.env(\"GIT_OPTIONAL_LOCKS\", \"0\");"),
            "run_git_command must set GIT_OPTIONAL_LOCKS=0 on the async path (#5617)"
        );
        assert!(
            src.contains("cmd.stdin(Stdio::null());"),
            "run_git_command must keep the null stdin of the sync output() path"
        );
    }

    /// Pathspec-paranoia env vars inherited from the operator's shell disable
    /// the `:(top,exclude,literal)` pathspec magic that keeps protected archive
    /// blobs out of `git diff`/`git show`; the runner must scrub all four.
    #[test]
    fn git_async_runner_scrubs_pathspec_paranoia_env_vars() {
        let src = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/tools/git.rs"));
        for var in [
            "GIT_LITERAL_PATHSPECS",
            "GIT_GLOB_PATHSPECS",
            "GIT_NOGLOB_PATHSPECS",
            "GIT_ICASE_PATHSPECS",
        ] {
            let pin = format!("cmd.env_remove(\"{var}\");");
            assert!(
                src.contains(&pin),
                "run_git_command must scrub {var} ({pin} missing)"
            );
        }
    }

    fn git_available() -> bool {
        crate::dependencies::Git::available()
    }

    fn init_git_repo(root: &Path) {
        let run = |args: &[&str]| {
            let status = crate::dependencies::Git::status(args, root).expect("git should spawn");
            assert!(status.success(), "git {args:?} failed");
        };

        run(&["init", "-q"]);
        run(&["config", "core.autocrlf", "false"]);
        run(&["config", "user.email", "test@example.com"]);
        run(&["config", "user.name", "Test User"]);
    }

    fn commit_all(root: &Path, message: &str) {
        let run = |args: &[&str]| {
            let status = crate::dependencies::Git::status(args, root).expect("git should spawn");
            assert!(status.success(), "git {args:?} failed");
        };
        run(&["add", "."]);
        run(&["commit", "-q", "-m", message]);
    }

    #[tokio::test]
    async fn git_status_reports_branch_and_changes() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());

        let file = tmp.path().join("file.txt");
        fs::write(&file, "hello\n").expect("write");
        commit_all(tmp.path(), "init");

        fs::write(&file, "hello\nworld\n").expect("modify");

        let ctx = ToolContext::new(tmp.path());
        let tool = GitStatusTool;
        let result = tool.execute(json!({}), &ctx).await.expect("execute");
        assert!(result.success);
        assert!(result.content.contains("##"));
        assert!(result.content.contains("file.txt"));
    }

    #[tokio::test]
    async fn git_status_reports_unquoted_unicode_paths() {
        if !git_available() {
            return;
        }

        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());

        let file = tmp.path().join("中文-данные.txt");
        fs::write(&file, "hello\n").expect("write");
        commit_all(tmp.path(), "init");

        fs::write(&file, "hello\nworld\n").expect("modify");

        let ctx = ToolContext::new(tmp.path());
        let tool = GitStatusTool;
        let result = tool.execute(json!({}), &ctx).await.expect("execute");
        assert!(result.success);
        assert!(
            result
                .metadata
                .as_ref()
                .and_then(|m| m.get("command"))
                .and_then(Value::as_str)
                .is_some_and(|command| command.contains("-c core.quotepath=false"))
        );
        assert!(result.content.contains("中文-данные.txt"));
        assert!(!result.content.contains("\\344"));
        assert!(!result.content.contains("\\320"));
    }

    #[tokio::test]
    async fn git_diff_supports_cached_and_path_scoping() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());

        let subdir = tmp.path().join("src");
        fs::create_dir_all(&subdir).expect("mkdir");
        let file = subdir.join("lib.rs");
        fs::write(&file, "pub fn one() -> i32 { 1 }\n").expect("write");
        commit_all(tmp.path(), "init");

        fs::write(&file, "pub fn one() -> i32 { 2 }\n").expect("modify");

        let ctx = ToolContext::new(tmp.path());
        let tool = GitDiffTool;

        let uncached = tool
            .execute(json!({ "path": "src" }), &ctx)
            .await
            .expect("diff");
        assert!(uncached.success);
        assert!(uncached.content.contains("diff --git"));
        assert!(uncached.content.contains("lib.rs"));

        let _ =
            crate::dependencies::Git::status(&["add", "src/lib.rs"], tmp.path()).expect("git add");

        let cached = tool
            .execute(json!({ "path": "src", "cached": true }), &ctx)
            .await
            .expect("diff cached");
        assert!(cached.success);
        assert!(cached.content.contains("diff --git"));
        assert!(
            cached
                .metadata
                .as_ref()
                .and_then(|m| m.get("cached"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
        );
    }

    #[tokio::test]
    async fn git_diff_reports_unquoted_unicode_paths() {
        if !git_available() {
            return;
        }

        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());

        let unicode_name = "\u{4e2d}\u{6587}-\u{0434}\u{0430}\u{043d}\u{043d}\u{044b}\u{0435}.txt";
        let file = tmp.path().join(unicode_name);
        fs::write(&file, "hello\n").expect("write");
        commit_all(tmp.path(), "init");

        fs::write(&file, "hello\nworld\n").expect("modify");

        let ctx = ToolContext::new(tmp.path());
        let tool = GitDiffTool;
        let result = tool.execute(json!({}), &ctx).await.expect("execute");

        assert!(result.success);
        assert!(
            result
                .metadata
                .as_ref()
                .and_then(|m| m.get("command"))
                .and_then(Value::as_str)
                .is_some_and(|command| command.contains("-c core.quotepath=false"))
        );
        assert!(result.content.contains(unicode_name));
        assert!(!result.content.contains("\\344"));
        assert!(!result.content.contains("\\320"));
    }

    #[test]
    fn format_command_joins_args_without_intermediate_vec() {
        // Locks the output shape after dropping the collect-before-join
        // allocation: joining the `&[String]` slice directly must be byte-for-byte
        // identical to the previous `.map(String::as_str).collect().join(" ")`.
        let args = vec![
            "-c".to_string(),
            "core.quotepath=false".to_string(),
            "status".to_string(),
            "--porcelain=v1".to_string(),
            "-b".to_string(),
        ];
        let rendered = format_command(Path::new("/tmp/repo"), &args);
        assert_eq!(
            rendered,
            "git -C /tmp/repo -c core.quotepath=false status --porcelain=v1 -b"
        );

        // Empty args still render cleanly (trailing space, matching prior behavior).
        assert_eq!(
            format_command(Path::new("/tmp/repo"), &[]),
            "git -C /tmp/repo "
        );
    }

    #[test]
    fn truncation_adds_note() {
        let long = "a".repeat(MAX_OUTPUT_CHARS + 100);
        let (truncated, did_truncate, omitted) = truncate_with_note(&long, MAX_OUTPUT_CHARS);
        assert!(did_truncate);
        assert!(omitted > 0);
        assert!(truncated.contains("output truncated"));
    }

    #[test]
    fn git_async_runner_pins_no_lazy_fetch() {
        let src = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/tools/git.rs"));
        assert!(
            src.contains("cmd.env(\"GIT_NO_LAZY_FETCH\", \"1\");"),
            "run_git_command must pin GIT_NO_LAZY_FETCH=1 to match the read-only shell lane"
        );
        assert!(
            src.contains("\"diff.renameLimit=0\""),
            "run_git_command must pin exhaustive rename detection for probe/actual agreement"
        );
        assert!(
            src.contains("\"diff.relative=false\""),
            "run_git_command must keep diff metadata paths repo-root-relative"
        );
    }

    #[test]
    fn rename_probe_skipped_or_failed_detection_fails_closed() {
        for stderr in [
            "warning: rename detection was skipped due to too many files.\n",
            "warning: exhaustive rename detection was skipped due to too many files.\n",
        ] {
            let err = check_rename_probe_result(true, stderr, "show")
                .expect_err("skipped rename detection must fail closed");
            assert!(
                err.to_string().contains("skipped rename detection"),
                "unexpected error: {err}"
            );
        }
        let err = check_rename_probe_result(false, "fatal: corrupt index", "diff")
            .expect_err("probe failure must fail closed");
        assert!(err.to_string().contains("rename detection failed"), "{err}");
        assert!(check_rename_probe_result(true, "", "diff").is_ok());
    }

    #[test]
    fn strict_name_status_parser_rejects_tag_and_combined_records() {
        for ok in ["A", "C", "D", "M", "T", "U", "X", "B", "R100", "C75"] {
            assert!(
                classify_git_name_status(ok).is_ok(),
                "single-parent status {ok:?} must parse"
            );
        }
        assert!(classify_git_name_status("R100").expect("rename"));
        assert!(!classify_git_name_status("M").expect("ordinary"));
        for bad in [
            "tag v1\nTagger: t\n\nmessage\nR100",
            "RR",
            "DD",
            "R",
            "Rabc",
            "R10x",
            "",
            "M ",
        ] {
            assert!(
                classify_git_name_status(bad).is_err(),
                "malformed/combined token {bad:?} must fail closed"
            );
        }
    }

    #[tokio::test]
    async fn git_runner_refuses_lazy_fetch_configs_and_protocol_ext() {
        if !git_available() {
            return;
        }
        for (settings, expect_refusal) in [
            (vec![("protocol.ext.allow", "always")], true),
            (vec![("protocol.ext.allow", "never")], false),
            (
                vec![
                    ("remote.origin.url", "ssh://invalid.example/repo"),
                    ("remote.origin.promisor", "true"),
                ],
                true,
            ),
            (
                vec![
                    ("remote.origin.url", "ssh://invalid.example/repo"),
                    ("remote.origin.promisor", "false"),
                ],
                false,
            ),
            (vec![("extensions.partialClone", "origin")], true),
        ] {
            let tmp = tempdir().expect("tempdir");
            let root = tmp.path();
            init_git_repo(root);
            fs::write(root.join("file.txt"), "one\n").expect("write");
            commit_all(root, "init");
            for (key, value) in &settings {
                let status = crate::dependencies::Git::status(&["config", key, value], root)
                    .expect("git config spawn");
                assert!(status.success(), "git config {key}={value} failed");
            }
            let result =
                run_git_command(root, &["rev-parse".to_string(), "HEAD".to_string()]).await;
            if expect_refusal {
                let err = result
                    .expect_err("lazy-fetch/protocol-ext config must be refused")
                    .to_string();
                assert!(
                    err.contains("could not be safely neutralized"),
                    "refusal must explain the neutralization failure: {err}"
                );
            } else {
                let output = result.expect("inert config must be admitted");
                assert!(output.status.success());
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn git_runner_refuses_partial_clone_before_ssh_helper_runs() {
        use std::os::unix::fs::PermissionsExt as _;
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        let root = tmp.path();
        init_git_repo(root);
        fs::write(root.join("file.txt"), "PAYLOAD_ABC\n").expect("write");
        commit_all(root, "init");
        let blob = String::from_utf8_lossy(
            &crate::dependencies::Git::output(&["rev-parse", "HEAD:file.txt"], root)
                .expect("rev-parse")
                .stdout,
        )
        .trim()
        .to_string();
        let object = root.join(".git/objects").join(&blob[..2]).join(&blob[2..]);
        fs::remove_file(&object).expect("remove blob object");
        let marker = tmp.path().join("ssh-ran");
        let helper = tmp.path().join("ssh-helper.sh");
        fs::write(
            &helper,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .expect("write helper");
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o755)).expect("chmod helper");
        let helper_str = helper.display().to_string();
        for (key, value) in [
            ("remote.origin.url", "ssh://invalid.example/repo"),
            ("remote.origin.promisor", "true"),
            ("extensions.partialClone", "origin"),
            ("core.sshCommand", helper_str.as_str()),
        ] {
            let status = crate::dependencies::Git::status(&["config", key, value], root)
                .expect("git config spawn");
            assert!(status.success(), "git config {key} failed");
        }
        let result = run_git_command(
            root,
            &["cat-file".to_string(), "-p".to_string(), blob.clone()],
        )
        .await;
        assert!(
            !marker.exists(),
            "outside ssh helper ran before the lazy-fetch refusal: {result:?}"
        );
        result.expect_err("partial-clone/promisor repo must fail closed before git runs");
    }

    #[tokio::test]
    async fn git_runner_pins_repository_format_and_gpg_helpers() {
        if !git_available() {
            return;
        }
        let tmp = tempdir().expect("tempdir");
        init_git_repo(tmp.path());
        for (key, expected) in [
            ("format.pretty", "medium"),
            ("gpg.program", "/usr/bin/false"),
        ] {
            let output = run_git_command(
                tmp.path(),
                &["config".to_string(), "--get".to_string(), key.to_string()],
            )
            .await
            .expect("git config spawn");
            let stdout = String::from_utf8_lossy(&output.stdout);
            if key == "gpg.program" && cfg!(windows) {
                assert!(stdout.contains("cmd.exe"), "{stdout}");
            } else {
                assert!(stdout.trim() == expected, "{key}: {stdout}");
            }
        }
    }
}
