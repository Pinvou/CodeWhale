//! `/remote-env` opens the hosted Work launcher without taking source custody.

use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use crate::commands::traits::{CommandInfo, RegisterCommand};
use crate::dependencies::{ExternalTool, Git};
use crate::localization::{Locale, MessageId, tr};
use crate::tui::app::{App, AppAction};

use super::CommandResult;

const HOSTED_WORK_URL: &str = "https://app.codewhale.net/work";
const MAX_GIT_VALUE_BYTES: usize = 4 * 1024;
/// Budget for the local git reads (`config`, `symbolic-ref`,
/// `check-ref-format`). These complete in milliseconds; the deadline exists
/// so a wedged git (hung config include, PATH shim) reports the command as
/// unavailable instead of freezing it. The budget covers both the exit wait
/// and the stdout drain: a grandchild that inherited the pipe write end can
/// outlive the reaped child, so neither phase may read without a deadline.
const GIT_READ_TIMEOUT: Duration = Duration::from_secs(5);

pub(in crate::commands) const COMMAND_INFO: CommandInfo = CommandInfo {
    name: "remote-env",
    aliases: &[],
    usage: "/remote-env [open]",
    description_id: MessageId::CmdRemoteEnvDescription,
};

pub(in crate::commands) struct RemoteEnvCmd;

impl RegisterCommand for RemoteEnvCmd {
    fn info() -> &'static CommandInfo {
        &COMMAND_INFO
    }

    fn execute(app: &mut App, arg: Option<&str>) -> CommandResult {
        match arg.map(str::trim).filter(|value| !value.is_empty()) {
            None => CommandResult::message(remote_env_copy(
                app.ui_locale,
                MessageId::CmdRemoteEnvOverview,
            )),
            Some("open") => open_hosted_work(app),
            Some(_) => CommandResult::error(remote_env_copy(
                app.ui_locale,
                MessageId::CmdRemoteEnvSourceCustodyPolicy,
            )),
        }
    }
}

fn open_hosted_work(app: &App) -> CommandResult {
    let Some(target) = resolve_target(&app.workspace) else {
        return CommandResult::error(remote_env_copy(
            app.ui_locale,
            MessageId::CmdRemoteEnvUnavailable,
        ));
    };
    let url = hosted_work_url(&target.repo, &target.branch);
    let message = remote_env_copy(app.ui_locale, MessageId::CmdRemoteEnvOpening)
        .replace("{url}", &url)
        .replace("{repo}", &target.repo)
        .replace("{branch}", &target.branch);
    let label = tr(app.ui_locale, MessageId::CmdRemoteEnvBrowserLabel).into_owned();

    CommandResult::with_message_and_action(message, AppAction::OpenExternalUrl { url, label })
}

fn remote_env_copy(locale: Locale, id: MessageId) -> String {
    tr(locale, id)
        .replace("{command}", "/remote-env open")
        .replace("{origin}", "origin")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteEnvTarget {
    repo: String,
    branch: String,
}

fn resolve_target(workspace: &Path) -> Option<RemoteEnvTarget> {
    let origin = read_git_value(
        workspace,
        &["config", "--local", "--get", "remote.origin.url"],
    )?;
    let repo = normalize_repo_slug(&origin)?;
    let branch = read_git_value(workspace, &["symbolic-ref", "--quiet", "--short", "HEAD"])?;
    if !valid_branch_name(&branch) {
        return None;
    }
    Some(RemoteEnvTarget { repo, branch })
}

fn read_git_value(workspace: &Path, args: &[&str]) -> Option<String> {
    let (status, stdout) = run_git_bounded(Some(workspace), args)?;
    if !status.success() || stdout.is_empty() || stdout.len() > MAX_GIT_VALUE_BYTES {
        return None;
    }
    let value = String::from_utf8(stdout).ok()?;
    let value = value.trim_end_matches(&['\r', '\n'][..]);
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

fn valid_branch_name(branch: &str) -> bool {
    if branch.is_empty() || branch.len() > MAX_GIT_VALUE_BYTES {
        return false;
    }
    run_git_bounded(None, &["check-ref-format", "--branch", branch])
        .is_some_and(|(status, _)| status.success())
}

/// Run one local git query with a bounded wait and a bounded drain, killing
/// a wedged child. stderr goes to the null device (no caller reads it), so
/// only stdout is drained — on a helper thread under the remaining budget,
/// because a shim's grandchild can hold the pipe write end open past the
/// reaped child's exit, and an unbounded read there would hang the command
/// thread. A budget hit (or a reader failure) reports the command as
/// unavailable — fail closed, the same outcome as any spawn/wait failure.
fn run_git_bounded(cwd: Option<&Path>, args: &[&str]) -> Option<(ExitStatus, Vec<u8>)> {
    use std::time::Instant;

    let mut command = Git::command()?;
    if let Some(dir) = cwd {
        command.arg("-C").arg(dir);
    }
    command.args(args);

    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + GIT_READ_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    };

    let stdout = drain_stdout_bounded(child.stdout.take()?, deadline)?;
    Some((status?, stdout))
}

/// Read a child's stdout to the end within `deadline`, capped at
/// `MAX_GIT_VALUE_BYTES + 1` bytes (callers reject values at or past the
/// cap). On a deadline expiry the helper thread is abandoned, not joined:
/// it ends when the pipe finally closes, which a held-open grandchild
/// controls, so one thread and one pipe fd linger per hung call for the
/// grandchild's lifetime (bounded by fd exhaustion, ~80 fully wedged calls
/// on macOS defaults). This is a conscious divergence from the shared tool
/// runner (`tools/process.rs`), whose grace expiry aborts its async drain
/// tasks — dropping the read ends, handing the grandchild EPIPE, and
/// leaking nothing — because these drains are OS threads, which cannot be
/// aborted; restructuring onto the tokio runner is the follow-up if the
/// leak ever matters in practice. Reader I/O errors still return whatever
/// accumulated rather than `None` (downstream gates catch the bad value).
fn drain_stdout_bounded(
    pipe: std::process::ChildStdout,
    deadline: std::time::Instant,
) -> Option<Vec<u8>> {
    use std::io::Read;

    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = Vec::new();
        let _ = pipe
            .take((MAX_GIT_VALUE_BYTES + 1) as u64)
            .read_to_end(&mut buffer);
        let _ = sender.send(buffer);
    });
    receiver
        .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
        .ok()
}

fn hosted_work_url(repo: &str, branch: &str) -> String {
    format!(
        "{HOSTED_WORK_URL}?repo={}&branch={}",
        urlencoding::encode(repo),
        urlencoding::encode(branch),
    )
}

fn normalize_repo_slug(origin: &str) -> Option<String> {
    let origin = origin.trim();
    if origin.is_empty()
        || origin.len() > MAX_GIT_VALUE_BYTES
        || origin.chars().any(char::is_control)
    {
        return None;
    }

    let (host, path) = if starts_with_ascii_case(origin, "https://") {
        split_url_origin(&origin["https://".len()..], UrlScheme::Https)?
    } else if starts_with_ascii_case(origin, "ssh://") {
        split_url_origin(&origin["ssh://".len()..], UrlScheme::Ssh)?
    } else {
        split_scp_origin(origin)?
    };
    if !matches!(
        host.to_ascii_lowercase().as_str(),
        "github.com" | "cnb.cool"
    ) {
        return None;
    }
    normalize_repo_path(path)
}

#[derive(Debug, Clone, Copy)]
enum UrlScheme {
    Https,
    Ssh,
}

fn starts_with_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
}

fn split_url_origin(origin: &str, scheme: UrlScheme) -> Option<(&str, &str)> {
    let (authority, path) = origin.split_once('/')?;
    if authority.is_empty() || path.is_empty() {
        return None;
    }
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host);
    let host = match host_port.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty()
                && !port.is_empty()
                && port.bytes().all(|byte| byte.is_ascii_digit())
                && (matches!(scheme, UrlScheme::Ssh) || port == "443") =>
        {
            host
        }
        Some(_) => return None,
        None => host_port,
    };
    (!host.is_empty()).then_some((host, path))
}

fn split_scp_origin(origin: &str) -> Option<(&str, &str)> {
    let (authority, path) = origin.split_once(':')?;
    let (_, host) = authority.rsplit_once('@')?;
    if host.is_empty() || path.is_empty() {
        return None;
    }
    Some((host, path))
}

fn normalize_repo_path(path: &str) -> Option<String> {
    if path.chars().any(|ch| matches!(ch, '?' | '#' | '\\')) {
        return None;
    }
    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let namespace = parts.next()?;
    let repository = parts.next()?;
    if parts.next().is_some()
        || !valid_repo_component(namespace)
        || !valid_repo_component(repository)
    {
        return None;
    }
    Some(format!("{namespace}/{repository}"))
}

fn valid_repo_component(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 255
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::localization::{Locale, MessageId, tr};
    use crate::tui::app::TuiOptions;
    use std::process::Command;
    use tempfile::TempDir;

    fn init_repo(origin: &str, branch: &str) -> TempDir {
        let temp = TempDir::new().expect("temp repository");
        let init = Command::new("git")
            .args(["init", "--quiet"])
            .arg(temp.path())
            .status()
            .expect("run git init");
        assert!(init.success());
        let set_origin = Command::new("git")
            .arg("-C")
            .arg(temp.path())
            .args(["config", "--local", "remote.origin.url", origin])
            .status()
            .expect("set origin");
        assert!(set_origin.success());
        let set_branch = Command::new("git")
            .arg("-C")
            .arg(temp.path())
            .args(["symbolic-ref", "HEAD"])
            .arg(format!("refs/heads/{branch}"))
            .status()
            .expect("set branch");
        assert!(set_branch.success());
        temp
    }

    fn app_for(workspace: &Path) -> App {
        let options = TuiOptions {
            ..crate::test_support::test_tui_options(workspace)
        };
        let mut app = crate::test_support::test_app_with_options(options);
        app.ui_locale = Locale::En;
        app
    }

    fn external_url(result: &CommandResult) -> &str {
        match result.action.as_ref() {
            Some(AppAction::OpenExternalUrl { url, .. }) => url,
            other => panic!("expected external URL action, got {other:?}"),
        }
    }

    /// Source pin: the bounded spawn must keep stdin null. The base sync
    /// path (`Command::output()`) defaulted stdin to null; the explicit
    /// builder would otherwise inherit the TUI's stdin, so a PATH shim
    /// (the threat this budget's doc names) could consume raw terminal
    /// input during the `config`/`symbolic-ref` reads.
    #[test]
    fn bounded_git_read_keeps_null_stdin() {
        let src = include_str!("remote_env.rs");
        assert!(
            src.contains(".stdin(Stdio::null())"),
            "run_git_bounded must keep the null stdin of the sync output() path"
        );
    }

    #[test]
    fn bare_command_only_explains_the_source_boundary() {
        let temp = TempDir::new().expect("workspace");
        let mut app = app_for(temp.path());
        let result = RemoteEnvCmd::execute(&mut app, None);
        let message = result.message.expect("overview");
        assert!(!result.is_error);
        assert!(result.action.is_none());
        for boundary in ["unpushed", "dirty", "ignored", "secrets", "session state"] {
            assert!(message.contains(boundary), "missing boundary: {boundary}");
        }
    }

    #[test]
    fn open_builds_encoded_launcher_url_without_embedded_credentials() {
        let secret = "top-secret-token";
        let temp = init_repo(
            &format!("https://hunter:{secret}@github.com/Hmbown/CodeWhale.git"),
            "feature/mobile&cloud-{url}",
        );
        let mut app = app_for(temp.path());
        let result = RemoteEnvCmd::execute(&mut app, Some("open"));
        assert!(!result.is_error);
        let url = external_url(&result);
        assert_eq!(
            url,
            "https://app.codewhale.net/work?repo=Hmbown%2FCodeWhale&branch=feature%2Fmobile%26cloud-%7Burl%7D"
        );
        assert!(
            result
                .message
                .as_deref()
                .unwrap_or_default()
                .contains("feature/mobile&cloud-{url}")
        );
        assert!(!url.contains(secret));
        assert!(
            !result
                .message
                .as_deref()
                .unwrap_or_default()
                .contains(secret)
        );
    }

    #[test]
    fn supported_https_and_ssh_origins_normalize_to_namespace_and_repo() {
        for (origin, expected) in [
            (
                "https://github.com/Hmbown/CodeWhale.git",
                "Hmbown/CodeWhale",
            ),
            (
                "https://user:token@github.com/Hmbown/CodeWhale",
                "Hmbown/CodeWhale",
            ),
            (
                "ssh://git@github.com/Hmbown/CodeWhale.git",
                "Hmbown/CodeWhale",
            ),
            ("git@github.com:Hmbown/CodeWhale.git", "Hmbown/CodeWhale"),
            ("https://cnb.cool/whale/codewhale.git", "whale/codewhale"),
            (
                "ssh://git@cnb.cool:2222/whale/codewhale.git",
                "whale/codewhale",
            ),
            ("git@cnb.cool:whale/codewhale.git", "whale/codewhale"),
        ] {
            assert_eq!(
                normalize_repo_slug(origin).as_deref(),
                Some(expected),
                "{origin}"
            );
        }
    }

    #[test]
    fn unsupported_or_ambiguous_origins_are_rejected_without_echoing_them() {
        let secret = "do-not-echo-this-token";
        let temp = init_repo(
            &format!("https://user:{secret}@gitlab.com/acme/widgets.git"),
            "main",
        );
        let mut app = app_for(temp.path());
        let result = RemoteEnvCmd::execute(&mut app, Some("open"));
        assert!(result.is_error);
        assert!(result.action.is_none());
        assert!(
            !result
                .message
                .as_deref()
                .unwrap_or_default()
                .contains(secret)
        );

        for origin in [
            "http://github.com/acme/widgets.git",
            "git://github.com/acme/widgets.git",
            "https://github.com/acme/widgets/extra.git",
            "https://github.com/acme/widgets.git?token=secret",
            "file:///tmp/widgets.git",
            "/tmp/widgets.git",
        ] {
            assert_eq!(normalize_repo_slug(origin), None, "{origin}");
        }
    }

    #[test]
    fn upload_migrate_sync_and_unknown_operations_are_read_only_rejections() {
        let temp = TempDir::new().expect("workspace");
        let mut app = app_for(temp.path());
        for operation in ["upload", "migrate", "sync", "surprise"] {
            let result = RemoteEnvCmd::execute(&mut app, Some(operation));
            assert!(result.is_error, "{operation}");
            assert!(result.action.is_none(), "{operation}");
            let message = result.message.expect("policy message");
            assert!(message.contains("does not upload, migrate, or sync"));
            assert!(message.contains("/remote-env open"));
        }
    }

    #[test]
    fn opening_requires_a_symbolic_branch() {
        let temp = init_repo("git@github.com:acme/widgets.git", "main");
        let identity = Command::new("git")
            .arg("-C")
            .arg(temp.path())
            .args(["config", "user.name", "Codewhale Test"])
            .status()
            .expect("set test name");
        assert!(identity.success());
        let identity = Command::new("git")
            .arg("-C")
            .arg(temp.path())
            .args(["config", "user.email", "test@codewhale.invalid"])
            .status()
            .expect("set test email");
        assert!(identity.success());
        let commit = Command::new("git")
            .arg("-C")
            .arg(temp.path())
            .args(["commit", "--allow-empty", "--quiet", "-m", "fixture"])
            .status()
            .expect("create fixture commit");
        assert!(commit.success());
        let detach = Command::new("git")
            .arg("-C")
            .arg(temp.path())
            .args(["checkout", "--detach", "--quiet", "HEAD"])
            .status()
            .expect("detach HEAD");
        assert!(detach.success());

        let mut app = app_for(temp.path());
        let result = RemoteEnvCmd::execute(&mut app, Some("open"));
        assert!(result.is_error);
        assert!(result.action.is_none());
    }

    #[test]
    fn localized_copy_preserves_composed_placeholders() {
        let cases: &[(MessageId, &[&str])] = &[
            (MessageId::CmdRemoteEnvOverview, &["{command}"]),
            (
                MessageId::CmdRemoteEnvOpening,
                &["{repo}", "{branch}", "{origin}", "{url}"],
            ),
            (
                MessageId::CmdRemoteEnvUnavailable,
                &["{origin}", "{command}"],
            ),
            (MessageId::CmdRemoteEnvSourceCustodyPolicy, &["{command}"]),
        ];
        for locale in Locale::shipped_complete() {
            for (id, placeholders) in cases {
                let message = tr(*locale, *id);
                for placeholder in *placeholders {
                    assert!(
                        message.contains(placeholder),
                        "{} {id:?} lost {placeholder}",
                        locale.tag()
                    );
                }
            }
        }
    }

    #[test]
    #[cfg(unix)]
    fn drain_returns_captured_output_when_the_pipe_closes_in_time() {
        use std::process::Stdio;
        use std::time::Instant;

        let mut child = Command::new("/bin/sh")
            .args(["-c", "printf abcdef"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        let out = drain_stdout_bounded(
            child.stdout.take().unwrap(),
            Instant::now() + GIT_READ_TIMEOUT,
        );
        assert_eq!(out.as_deref(), Some(&b"abcdef"[..]));
        let _ = child.wait();
    }

    #[test]
    #[cfg(unix)]
    fn drain_gives_up_instead_of_hanging_when_a_grandchild_holds_the_pipe() {
        use std::process::Stdio;
        use std::time::{Duration, Instant};

        // The PATH-shim threat, reproduced: `/bin/sh -c 'sleep 2 & exit 0'`
        // makes the direct child exit immediately while the orphaned
        // `sleep` — the shim's grandchild, re-parented to init — inherits the
        // stdout write end and keeps the pipe open past the drain budget
        // (it exits on its own shortly after, so no cleanup is needed). The
        // drain must give up on its own deadline instead of waiting for an
        // EOF that only the grandchild can deliver.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 2 & exit 0"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn sh");
        let started = Instant::now();
        let out = drain_stdout_bounded(
            child.stdout.take().unwrap(),
            started + Duration::from_millis(500),
        );
        assert!(out.is_none(), "a pipe held open must not hang the drain");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "drain must respect its deadline"
        );
        // The direct child exits on its own; reap it so it never lingers.
        let _ = child.wait();
    }

    #[test]
    #[cfg(unix)]
    fn drain_is_capped_at_the_value_limit() {
        use std::process::Stdio;
        use std::time::Instant;

        let mut child = Command::new("/bin/sh")
            .args(["-c", "yes a | head -c 200000"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sh");
        let out = drain_stdout_bounded(
            child.stdout.take().unwrap(),
            Instant::now() + GIT_READ_TIMEOUT,
        );
        assert_eq!(
            out.as_deref().map(<[u8]>::len),
            Some(MAX_GIT_VALUE_BYTES + 1),
            "drain must stop at the cap, not swallow unbounded output"
        );
        let _ = child.wait();
    }
}
