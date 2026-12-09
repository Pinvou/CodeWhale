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

/// Whether the launch below can resolve `bin`, mirroring the child launch's
/// executable resolution: relative overrides resolve against `base` (the
/// workspace, the same directory the launch's `current_dir` hands the child
/// — review 6254983126 pinned the process-cwd mismatch that rejected a
/// workspace-relative override that would have launched), and on Windows a
/// configured name with no extension launches the sibling `.exe`
/// (`C:\Program Files\GitHub CLI\gh` runs an installed `gh.exe`), so a
/// literal-existence pre-check would reject exactly those working overrides
/// (review 6254573167). A trailing-dot name suppresses the OS's `.exe`
/// append, so it passes through to surface the real spawn failure; a name
/// with any other extension resolves as configured, and an unresolvable
/// path keeps the install hint.
#[must_use]
fn gh_override_resolves(bin: &str, base: &std::path::Path) -> bool {
    let configured = std::path::Path::new(bin);
    let path = if configured.is_absolute() {
        configured.to_path_buf()
    } else {
        base.join(configured)
    };
    #[cfg(windows)]
    match path.extension() {
        Some(ext) if ext.is_empty() => return true,
        None => {
            let mut with_exe = path.clone();
            with_exe.set_extension("exe");
            return with_exe.exists();
        }
        Some(_) => {}
    }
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
    // Relative overrides probe against the workspace — the same base the
    // launch below hands the child.
    if gh_override_looks_like_path(&bin) && !gh_override_resolves(&bin, &context.workspace) {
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
    let out = super::super::git::run_git_command(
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
    let out = super::super::git::run_git_command(
        &context.workspace,
        &["status".to_string(), "--porcelain".to_string()],
    )
    .await?;
    Ok(String::from_utf8_lossy(&out.stdout).to_string())
}

#[cfg(test)]
mod tests {
    use super::{gh_override_looks_like_path, gh_override_resolves};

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

    // A relative override probes against the workspace — the directory the
    // launch's `current_dir` hands the child — not the process cwd, which is
    // unrelated to the tool call (review 6254983126). The fixture follows the
    // launch convention per platform (review 6255942630): on Windows an
    // extension-less configured name launches its `.exe` sibling, so only the
    // sibling is written; Unix also gets the bare file. The executable
    // exists only under `workspace`; probing there resolves it, and the same
    // relative spelling against an unrelated base stays unresolved.
    #[test]
    fn relative_override_resolves_against_the_workspace_not_the_process_cwd() {
        let workspace = std::env::temp_dir().join("codewhale-gh-preflight-ws");
        std::fs::create_dir_all(workspace.join("tools")).expect("create workspace tools");
        let bare = workspace.join("tools").join("codewhale-ws-gh");
        let sibling = workspace.join("tools").join("codewhale-ws-gh.exe");
        let _ = std::fs::remove_file(&bare);
        let _ = std::fs::remove_file(&sibling);
        std::fs::write(&sibling, b"").expect("write .exe sibling");
        if !cfg!(windows) {
            std::fs::write(&bare, b"").expect("write bare tool");
        }
        assert!(
            gh_override_resolves("tools/codewhale-ws-gh", &workspace),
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
        let _ = std::fs::remove_file(&bare);
        let _ = std::fs::remove_file(&sibling);
        let _ = std::fs::remove_dir_all(&unrelated);
    }
}
