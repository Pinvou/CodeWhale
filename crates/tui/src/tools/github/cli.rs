//! Command construction: every `gh` and `git` process this tool runs.
//!
//! Nothing above this file assembles an argv or resolves a binary path, so
//! "what did the tool actually shell out to" has exactly one answer.

use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;

use crate::tools::spec::{ToolContext, ToolError};

const DEFAULT_GH: &str = "/opt/homebrew/bin/gh";
const FALLBACK_GH_PATHS: &[&str] = &[
    "/usr/bin/gh",                       // Linux system package manager
    "/usr/local/bin/gh",                 // macOS Intel Homebrew / manual install
    "/home/linuxbrew/.linuxbrew/bin/gh", // Linux Homebrew (official prefix)
    "/opt/homebrew/bin/gh",              // macOS Apple Silicon Homebrew
];

/// Total wall-clock budget for one `gh` invocation. `gh` is network-bound
/// (api.github.com) and can block on credential prompts; previously a hung
/// `gh` ran on the executor thread with no timeout and stalled the turn
/// indefinitely.
const GH_COMMAND_BUDGET: Duration = Duration::from_secs(60);
// Audited pin (PR #154 limits review): one `gh` call stays inside the 60s
// ceiling so a hung, network-bound invocation can never out-wait the turn.
// Const-asserted (Duration's `PartialOrd` is not const, so compare `as_secs`)
// because this module has no runtime test surface.
const _: () = assert!(GH_COMMAND_BUDGET.as_secs() <= 60);

fn gh_bin() -> String {
    if let Ok(bin) = std::env::var("CODEWHALE_GH_BIN").or_else(|_| std::env::var("DEEPSEEK_GH_BIN"))
    {
        return bin;
    }
    for path in FALLBACK_GH_PATHS {
        if std::path::Path::new(path).is_file() {
            return path.to_string();
        }
    }
    DEFAULT_GH.to_string()
}

/// Whether a `CODEWHALE_GH_BIN` override names a filesystem path rather than
/// a bare command name resolved via PATH. Windows-style backslash separators
/// count as path-shaped only on Windows, so Unix semantics are untouched
/// (a backslash is a legal, if unusual, filename character there).
#[must_use]
fn gh_override_looks_like_path(bin: &str) -> bool {
    bin.contains('/') || (cfg!(windows) && bin.contains('\\'))
}

/// The directory a relative `CODEWHALE_GH_BIN` override probes against —
/// whichever base the launch's own executable resolver uses. The platforms
/// disagree: on Unix the child is exec'd AFTER `current_dir` has chdir'd
/// into the workspace, so a relative name resolves against the workspace;
/// on Windows `CreateProcess` resolves the application name against the
/// CALLING process's current directory before the child's working
/// directory exists at all (review 6256761679 — a Tokio `1.54.1` fixture
/// launched a launcher-relative override the workspace-based preflight
/// rejected, and failed to start a workspace-only binary the preflight
/// passed).
#[must_use]
fn gh_launch_base(workspace: &std::path::Path) -> std::path::PathBuf {
    #[cfg(windows)]
    {
        let _ = workspace;
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    }
    #[cfg(not(windows))]
    {
        workspace.to_path_buf()
    }
}

/// Whether the launch below can resolve `bin`, mirroring the child launch's
/// executable resolution: relative overrides probe against
/// [`gh_launch_base`] (platform-split — workspace on Unix, process cwd on
/// Windows), and on Windows the resolver appends `.exe` to path-shaped
/// names that do not already end in it — including a versioned stem like
/// `gh-2.74.2`, whose `.2` is not the extension the append keys on
/// (review 6256761679; the no-extension case is review 6254573167). A
/// path that resolves as configured needs no fallback; anything
/// unresolvable keeps the install hint.
#[must_use]
fn gh_override_resolves(bin: &str, base: &std::path::Path) -> bool {
    let configured = std::path::Path::new(bin);
    let path = if configured.is_absolute() {
        configured.to_path_buf()
    } else {
        base.join(configured)
    };
    #[cfg(windows)]
    {
        if path.exists() {
            return true;
        }
        if !bin.to_ascii_lowercase().ends_with(".exe") {
            let mut with_exe = path.into_os_string();
            with_exe.push(".exe");
            return std::path::Path::new(&with_exe).exists();
        }
        return false;
    }
    #[cfg(not(windows))]
    path.exists()
}

pub(super) async fn run_gh_text(context: &ToolContext, args: &[&str]) -> Result<String, ToolError> {
    let bin = gh_bin();
    // `run_bounded_child` reports spawn failures generically; resolve the
    // install hint up front for the common "gh is not installed" case (the
    // fallback paths are absolute). A bare-name env override resolves via
    // PATH at spawn and keeps the generic error. The pre-check fires only
    // for paths the launch cannot resolve (a missing file included, where
    // the spawn itself would fail with ENOENT anyway); a path that resolves
    // but cannot be spawned (a directory, a non-executable file) surfaces
    // the real spawn error instead of install advice that would not fix it.
    // Relative overrides probe against the launch's own resolver base —
    // the workspace on Unix, the process cwd on Windows.
    if gh_override_looks_like_path(&bin)
        && !gh_override_resolves(&bin, &gh_launch_base(&context.workspace))
    {
        return Err(ToolError::not_available(
            "gh CLI not found; install it or set CODEWHALE_GH_BIN (legacy: DEEPSEEK_GH_BIN)",
        ));
    }
    let mut cmd = tokio::process::Command::new(&bin);
    // `Command::output()` ran the child with a null stdin; keep that
    // semantics so gh never reads (or waits on) our own stdin.
    cmd.stdin(Stdio::null());
    cmd.args(args).current_dir(&context.workspace);
    let out =
        crate::tools::process::run_bounded_child(&mut cmd, None, GH_COMMAND_BUDGET, "gh").await?;
    if !out.status.success() {
        return Err(ToolError::execution_failed(format!(
            "gh {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

pub(super) async fn run_gh_json(context: &ToolContext, args: &[&str]) -> Result<Value, ToolError> {
    let text = run_gh_text(context, args).await?;
    serde_json::from_str(&text).map_err(|e| ToolError::execution_failed(e.to_string()))
}

pub(super) async fn ensure_github_repo(context: &ToolContext) -> Result<(), ToolError> {
    // Bounded like every other git spawn (the git tool's runner: 120 s
    // budget, `GIT_OPTIONAL_LOCKS=0`, null stdin). A hung `git rev-parse` on
    // a huge or NFS-backed worktree previously ran on the executor thread
    // with no timeout — the same hazard this tool's `gh` calls already had.
    let out = super::super::git::run_git_command_with_workspace(
        &context.workspace,
        &context.workspace,
        &["rev-parse".to_string(), "--is-inside-work-tree".to_string()],
    )
    .await?;
    if out.status.success() {
        Ok(())
    } else {
        Err(ToolError::not_available(
            "current workspace is not a git repository",
        ))
    }
}

pub(super) async fn git_status_porcelain(context: &ToolContext) -> Result<String, ToolError> {
    let out = super::super::git::run_git_command_with_workspace(
        &context.workspace,
        &context.workspace,
        &[
            // Pin collapsed untracked-directory semantics and unquoted
            // paths so a repo config cannot escalate or obfuscate the
            // dirty-status string.
            "-c".to_string(),
            "core.quotepath=false".to_string(),
            "-c".to_string(),
            "status.showUntrackedFiles=normal".to_string(),
            "status".to_string(),
            "--porcelain".to_string(),
        ],
    )
    .await?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(ToolError::execution_failed(format!(
            "git status failed: {}",
            stderr.trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    if let Some(filtered) =
        super::super::git::filter_protected_status_output(context, &context.workspace, &stdout)
            .await?
    {
        Ok(filtered)
    } else {
        Ok(stdout)
    }
}

#[cfg(test)]
mod tests {
    use super::{gh_launch_base, gh_override_looks_like_path, gh_override_resolves};

    #[test]
    fn slash_paths_classify_as_paths() {
        assert!(gh_override_looks_like_path("/usr/bin/missing-gh"));
        assert!(gh_override_looks_like_path("relative/dir/gh"));
        assert!(!gh_override_looks_like_path("gh"));
    }

    #[cfg(windows)]
    #[test]
    fn backslash_paths_classify_as_paths_on_windows() {
        assert!(gh_override_looks_like_path(
            "C:\\Program Files\\GitHub CLI\\gh.exe"
        ));
        assert!(gh_override_looks_like_path("relative\\dir\\gh.exe"));
    }

    #[test]
    fn unresolvable_overrides_stay_unresolved() {
        let cwd = std::env::current_dir().expect("cwd");
        assert!(!gh_override_resolves("/nonexistent-codewhale/gh", &cwd));
        assert!(!gh_override_resolves("/nonexistent-codewhale/gh.exe", &cwd));
    }

    // The mirror of the launch resolution: an extension-less configured name
    // resolves when its `.exe` sibling exists (Windows appends `.exe` at
    // spawn; on Unix the bare file existing is itself what resolves).
    #[test]
    fn extension_less_override_resolves_through_its_exe_sibling() {
        let dir = std::env::temp_dir().join("codewhale-gh-preflight-resolution");
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let bare = dir.join("codewhale-preflight-gh");
        let sibling = dir.join("codewhale-preflight-gh.exe");
        let _ = std::fs::remove_file(&bare);
        let _ = std::fs::remove_file(&sibling);
        std::fs::write(&sibling, b"").expect("write .exe sibling");
        if !cfg!(windows) {
            std::fs::write(&bare, b"").expect("write bare file");
        }
        assert!(
            gh_override_resolves(bare.to_string_lossy().as_ref(), &dir),
            "the launch resolves the .exe sibling; the preflight must too"
        );
        let _ = std::fs::remove_file(&bare);
        let _ = std::fs::remove_file(&sibling);
    }

    // On Unix the child is exec'd after `current_dir` chdir'd into the
    // workspace, so a relative override resolves against the workspace —
    // not the process cwd, which is unrelated to the tool call (review
    // 6254983126). The fixture follows the launch convention (review
    // 6255942630): the bare file is what Unix launches. The test composes
    // the probe exactly as the production caller does — through
    // `gh_launch_base` (review 6256890976). The executable exists only
    // under `workspace`; probing there resolves it, and the same relative
    // spelling against an unrelated base stays unresolved.
    #[cfg(unix)]
    #[test]
    fn relative_override_resolves_against_the_workspace_not_the_process_cwd() {
        let workspace = std::env::temp_dir().join("codewhale-gh-preflight-ws");
        std::fs::create_dir_all(workspace.join("tools")).expect("create workspace tools");
        let tool = workspace.join("tools").join("codewhale-ws-gh");
        let _ = std::fs::remove_file(&tool);
        std::fs::write(&tool, b"").expect("write workspace tool");
        let base = gh_launch_base(&workspace);
        assert_eq!(base, workspace, "on Unix the launch base IS the workspace");
        assert!(
            gh_override_resolves("tools/codewhale-ws-gh", &base),
            "the launch runs with current_dir(workspace); the preflight must \
             resolve the relative override there"
        );
        let unrelated = std::env::temp_dir().join("codewhale-gh-preflight-elsewhere");
        let _ = std::fs::remove_dir_all(&unrelated);
        std::fs::create_dir_all(&unrelated).expect("create unrelated base");
        assert!(
            !gh_override_resolves("tools/codewhale-ws-gh", &unrelated),
            "an unrelated base must stay unresolved"
        );
        let _ = std::fs::remove_file(&tool);
        let _ = std::fs::remove_dir_all(&unrelated);
    }

    // The launch base on Windows is the calling process's current
    // directory, not the child's: CreateProcess resolves the application
    // name before the child's working directory exists (review
    // 6256761679). Both legs compose the probe exactly as the production
    // caller does — through `gh_launch_base` (review 6256890976) — so the
    // pins exercise the base selection, not just the join: a
    // launcher-relative spelling resolves through the process cwd, and a
    // binary that exists only under the workspace stays unresolved
    // because the launch never consults it.
    #[cfg(windows)]
    #[test]
    fn the_windows_launch_base_is_the_process_cwd() {
        let workspace = std::env::temp_dir().join("codewhale-gh-not-launch-base");
        std::fs::create_dir_all(&workspace).expect("create workspace");
        let base = gh_launch_base(&workspace);
        assert_ne!(
            base, workspace,
            "on Windows the launch base must NOT be the workspace"
        );
        let probe = base.join("codewhale-gh-cwd-probe").join("gh.exe");
        std::fs::create_dir_all(probe.parent().expect("parent")).expect("create probe dir");
        std::fs::write(&probe, b"").expect("write probe binary");
        assert!(
            gh_override_resolves("codewhale-gh-cwd-probe/gh.exe", &base),
            "a launcher-relative override resolves against the process cwd, \
             which is where the launch resolves it"
        );
        let _ = std::fs::remove_file(&probe);

        // The twin: a binary that exists only under the workspace stays
        // unresolved — the launch resolves relative names against the
        // process cwd, so a workspace-only binary cannot start and the
        // preflight must agree.
        let only_there = workspace.join("gh.exe");
        std::fs::write(&only_there, b"").expect("write workspace binary");
        assert!(
            !gh_override_resolves("gh.exe", &base),
            "the launch resolves relative names against the process cwd, so \
             a workspace-only binary cannot start: the preflight must agree"
        );
        let _ = std::fs::remove_file(&only_there);
        let _ = std::fs::remove_dir_all(&workspace);
    }

    // The Windows resolver appends `.exe` to path-shaped names that do not
    // already end in it — including a versioned stem whose `.2` is not the
    // extension the append keys on (review 6256761679: `gh-2.74.2` launches
    // `gh-2.74.2.exe`). The relative name is spelled against the launch
    // base exactly once — the earlier draft passed a base that was already
    // embedded in the name and doubled the directory (review 6256890976).
    #[cfg(windows)]
    #[test]
    fn a_versioned_stem_resolves_through_its_exe_spelling() {
        let base = gh_launch_base(&std::env::temp_dir().join("codewhale-gh-not-launch-base"));
        let staged = base
            .join("codewhale-gh-versioned-stem")
            .join("gh-2.74.2.exe");
        std::fs::create_dir_all(staged.parent().expect("parent")).expect("create staged dir");
        let _ = std::fs::remove_file(&staged);
        std::fs::write(&staged, b"").expect("write staged binary");
        assert!(
            gh_override_resolves("codewhale-gh-versioned-stem/gh-2.74.2", &base),
            "the launch appends .exe to the versioned stem; the preflight \
             must too"
        );
        let _ = std::fs::remove_file(&staged);
    }
}
