use super::*;

use crate::tools::spec::ToolContext;
use serde_json::{Value, json};
use tempfile::tempdir;

#[cfg(windows)]
use windows::Win32::Foundation::{DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, HANDLE};
#[cfg(windows)]
use windows::Win32::System::Threading::GetCurrentProcess;

// `env_lock` serializes tests that mutate the process environment.
#[cfg(any(unix, windows))]
use std::sync::{Mutex, OnceLock};

#[cfg(any(unix, windows))]
fn env_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

const BACKGROUND_COMPLETION_WAIT_MS: u64 = 30_000;

#[test]
fn lowercase_bash_schema_is_small_contract() {
    let schema = LowercaseBashTool.input_schema();
    assert_eq!(schema["required"], json!(["command"]));
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(
        schema["properties"]
            .as_object()
            .expect("properties")
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        ["command", "justification", "sandbox_permissions", "timeout"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );
    assert!(!BashTool::new("Bash").model_visible());
}

#[test]
fn legacy_bash_translation_bounds_and_validates_timeout_ms() {
    let translated = translate_legacy_bash_input(
        &json!({"action": "run", "command": "echo hi", "timeout_ms": 5_000}),
        "Bash",
    )
    .expect("in-range timeout translates to seconds");
    assert_eq!(translated, json!({"command": "echo hi", "timeout": 5.0}));

    // Legacy foreground Bash clamped at 600000 ms; translation preserves that
    // bound instead of passing an unbounded canonical timeout.
    let clamped = translate_legacy_bash_input(
        &json!({"action": "run", "command": "echo hi", "timeout_ms": 900_000}),
        "Bash",
    )
    .expect("oversized timeout clamps like legacy Bash");
    assert_eq!(clamped, json!({"command": "echo hi", "timeout": 600.0}));

    for (input, needle) in [
        (
            json!({"action": "run", "command": "echo hi", "timeout_ms": 0}),
            "must be positive",
        ),
        (
            json!({"action": "run", "command": "echo hi", "timeout_ms": "5s"}),
            "positive integer",
        ),
    ] {
        let error = translate_legacy_bash_input(&input, "Bash")
            .expect_err("invalid timeout_ms must fail closed");
        assert!(error.to_string().contains(needle), "{error}");
    }
}

#[test]
fn lowercase_bash_description_pins_the_stream_and_persistence_claims() {
    // These sentences were corrected by the model-facing-copy audit against
    // the contract spawn path (shared_output_pipe + finish_contract_bash_result
    // concatenation, one Command per call); pin them so a revert cannot
    // restate separate-stream or persistent-shell semantics silently.
    let description = LowercaseBashTool.description();
    assert!(
        description.contains("stdout and stderr arrive as one merged stream in arrival order"),
        "{description}"
    );
    assert!(
        description.contains("redirect a command's stderr to a file"),
        "{description}"
    );
    assert!(
        description.contains("Each call runs in a fresh shell"),
        "{description}"
    );
    assert!(
        !description.contains("return stdout and stderr"),
        "the contract merges both streams; no separate-stream promise may return: {description}"
    );
}

#[test]
fn lowercase_bash_description_matches_the_timeout_it_actually_applies() {
    use super::{
        CONTRACT_BASH_FOREGROUND_DEFAULT_TIMEOUT_MS, contract_bash_legacy_input,
        contract_bash_timeout_ms,
    };

    // `bash {command}` with no `timeout` translates to a legacy input carrying
    // no `timeout_ms`, and the contract delegate then bounds the foreground run
    // at the 120 s default and kills the process there.
    let translated =
        contract_bash_legacy_input(&json!({"command": "sleep 600"})).expect("translated input");
    assert!(
        translated.get("timeout_ms").is_none(),
        "omitting `timeout` must not synthesise one during translation: {translated}"
    );
    assert_eq!(
        contract_bash_timeout_ms(true, None, false, false),
        Some(CONTRACT_BASH_FOREGROUND_DEFAULT_TIMEOUT_MS)
    );

    // The tool description is the only place the model learns this. It used to
    // say "when omitted there is no default timeout", so a model running a
    // four-minute build had every reason not to pass a timeout, and got the
    // process killed at two minutes anyway.
    let description = LowercaseBashTool.description();
    assert!(
        !description.contains("no default timeout"),
        "description contradicts the applied default: {description}"
    );
    let default_seconds = CONTRACT_BASH_FOREGROUND_DEFAULT_TIMEOUT_MS / 1_000;
    assert!(
        description.contains(&format!("{default_seconds} seconds")),
        "description must name the default it applies: {description}"
    );
    let schema = LowercaseBashTool.input_schema();
    let timeout_doc = schema["properties"]["timeout"]["description"]
        .as_str()
        .expect("timeout description");
    assert!(
        !timeout_doc.contains("no default timeout"),
        "schema contradicts the applied default: {timeout_doc}"
    );
    assert!(
        timeout_doc.contains(&format!("{default_seconds} seconds")),
        "schema must name the default it applies: {timeout_doc}"
    );
}

#[test]
fn contract_bash_foreground_without_a_timeout_is_bounded_not_endless() {
    use super::{
        BASH_MAX_TIMEOUT_MS, CONTRACT_BASH_FOREGROUND_DEFAULT_TIMEOUT_MS, contract_bash_timeout_ms,
    };

    // The reported hang: `bash` in the foreground with no timeout. It used to
    // resolve to BASH_MAX_TIMEOUT_MS (~24.8 days), so an unauthenticated CLI
    // waiting on a prompt held the turn open indefinitely. It now takes the
    // default the tool's own schema advertises, which is what arms the
    // kill-and-rerun-in-background recovery.
    assert_eq!(
        contract_bash_timeout_ms(true, None, false, false),
        Some(CONTRACT_BASH_FOREGROUND_DEFAULT_TIMEOUT_MS)
    );
    const { assert!(CONTRACT_BASH_FOREGROUND_DEFAULT_TIMEOUT_MS < BASH_MAX_TIMEOUT_MS) };

    // An explicit request still wins, including one far above the default:
    // long foreground work stays possible when the model asks for it.
    assert_eq!(
        contract_bash_timeout_ms(true, Some(1_800_000), false, false),
        Some(1_800_000)
    );
    assert_eq!(
        contract_bash_timeout_ms(true, Some(5), false, false),
        Some(5)
    );

    // Background and interactive runs are meant to outlive the call, so they
    // keep "no timeout" and are never bounded by the foreground default.
    assert_eq!(contract_bash_timeout_ms(true, None, true, false), None);
    assert_eq!(contract_bash_timeout_ms(true, None, false, true), None);

    // The standalone Bash tools already resolve their own default upstream;
    // this helper must not second-guess the value they pass in.
    assert_eq!(
        contract_bash_timeout_ms(false, Some(120_000), false, false),
        Some(120_000)
    );
}

#[cfg(all(unix, not(target_env = "ohos")))]
#[test]
fn inherited_interactive_terminal_fails_closed_before_spawn() {
    let workspace = tempdir().expect("workspace");
    let mut manager = ShellManager::new(workspace.path().to_path_buf());
    let err = manager
        .execute_interactive_with_policy_env("codew", None, 10_000, None, HashMap::new())
        .expect_err("Unix inherited-terminal takeover must not spawn");
    let message = err.to_string();
    assert!(message.contains("foreground TTY ownership"), "{message}");
    assert!(message.contains("background: true, tty: true"), "{message}");
    assert!(message.contains("action: \"interact\""), "{message}");
    assert!(message.contains("task_id"), "{message}");
    assert!(message.contains("terminal/run"), "{message}");
    assert!(message.contains("terminal/send"), "{message}");
}

#[cfg(all(unix, target_env = "ohos"))]
#[test]
fn inherited_interactive_terminal_offers_only_ohos_recovery_paths() {
    let workspace = tempdir().expect("workspace");
    let mut manager = ShellManager::new(workspace.path().to_path_buf());
    let err = manager
        .execute_interactive_with_policy_env("codew", None, 10_000, None, HashMap::new())
        .expect_err("OHOS inherited-terminal takeover must not spawn");
    let message = err.to_string();
    assert!(message.contains("foreground TTY ownership"), "{message}");
    assert!(message.contains("new terminal"), "{message}");
    assert!(message.contains("omit `interactive: true`"), "{message}");
    assert!(!message.contains("background: true"), "{message}");
    assert!(!message.contains("terminal/run"), "{message}");
}

#[test]
fn contract_bash_nonzero_is_an_error_with_status_after_output() {
    let error = finish_contract_bash_result(
        ShellResult {
            task_id: None,
            status: ShellStatus::Failed,
            exit_code: Some(7),
            stdout: "before".to_string(),
            stderr: String::new(),
            duration_ms: 1,
            stdout_len: 6,
            stderr_len: 0,
            stdout_omitted: 0,
            stderr_omitted: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            sandboxed: false,
            sandbox_type: None,
            sandbox_denied: false,
        },
        None,
        &ToolContext::new("."),
        false,
    )
    .expect_err("nonzero must be a failed tool call");
    assert!(
        error
            .to_string()
            .ends_with("before\n\nCommand exited with code 7")
    );
    let metadata = error.metadata().expect("nonzero exit metadata");
    assert_eq!(metadata["status"], "Failed");
    assert_eq!(metadata["exit_code"], 7);
}

#[cfg(unix)]
#[tokio::test]
async fn lowercase_bash_returns_one_ordered_stream() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path());
    let result = LowercaseBashTool
        .execute(
            json!({"command": "printf out-1; printf err-2 >&2; printf out-3"}),
            &context,
        )
        .await
        .expect("bash");
    assert_eq!(result.content, "out-1err-2out-3");
}

#[cfg(windows)]
fn windows_python_stdio_fixture() -> (tempfile::TempDir, String) {
    assert!(
        crate::shell_dispatcher::global_dispatcher()
            .kind()
            .is_powershell(),
        "requires a PowerShell dispatcher; run from PowerShell or cmd with SHELL unset"
    );
    let workspace = tempdir().expect("workspace");
    let program = std::env::var_os("CODEWHALE_TEST_PYTHON")
        .unwrap_or_else(|| std::ffi::OsString::from("python"));
    let mut probe = std::process::Command::new(program);
    crate::utils::suppress_console_window(&mut probe);
    let resolved = probe
        .args(["-c", "import sys; print(sys.executable)"])
        .env("PYTHONIOENCODING", "utf-8")
        .output()
        .expect("native Python on PATH for this opt-in regression");
    assert!(
        resolved.status.success(),
        "Python resolution failed: {resolved:?}"
    );
    let python = PathBuf::from(
        String::from_utf8(resolved.stdout)
            .expect("UTF-8 Python path")
            .trim(),
    );
    let script = workspace.path().join("verify.py");
    std::fs::write(
        &script,
        concat!(
            "import sys\n",
            "sys.stdout.write('x' * 65536 + '\\n')\n",
            "print('STDOUT-\\u5927\\u5c0f\\u4e0d\\u5339\\u914d: 0 []', flush=True)\n",
            "print('STDERR-\\u6821\\u9a8c\\u901a\\u8fc7: 0 GB', file=sys.stderr, flush=True)\n",
        ),
    )
    .expect("write Python output fixture");
    let quote = |path: &Path| path.to_string_lossy().replace('\'', "''");
    let command = format!(
        "& '{}' '{}'; Write-Output 'PowerShell-中文正常'",
        quote(&python),
        quote(&script)
    );
    (workspace, command)
}

#[cfg(windows)]
fn assert_windows_python_stdio(output: &str) {
    assert!(
        output.contains("STDOUT-大小不匹配: 0 []"),
        "Python stdout missing or garbled: {output}"
    );
    assert!(
        output.contains("STDERR-校验通过: 0 GB"),
        "Python stderr missing or garbled: {output}"
    );
    assert!(
        output.contains("PowerShell-中文正常"),
        "PowerShell output missing or garbled: {output}"
    );
    assert!(
        !output.contains('\u{fffd}'),
        "output contains replacement characters"
    );
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "requires native Windows Python on PATH and PowerShell"]
async fn forkguard_windows_python_stdio_lowercase_bash() {
    let _lock = crate::test_support::lock_test_env();
    let _legacy_python = crate::test_support::EnvVarGuard::set("PYTHONIOENCODING", "gbk");
    let (workspace, command) = windows_python_stdio_fixture();
    let _home = crate::test_support::EnvVarGuard::set("CODEWHALE_HOME", workspace.path());
    let context = ToolContext::new(workspace.path());
    let result = LowercaseBashTool
        .execute(json!({"command": command}), &context)
        .await
        .expect("execute actual lowercase bash tool");
    assert!(result.success, "{}", result.content);
    assert_windows_python_stdio(&result.content);
}

#[cfg(windows)]
#[test]
#[ignore = "requires native Windows Python on PATH and PowerShell"]
fn forkguard_windows_python_stdio_background_shell() {
    let _lock = crate::test_support::lock_test_env();
    let _legacy_python = crate::test_support::EnvVarGuard::set("PYTHONIOENCODING", "gbk");
    let (workspace, command) = windows_python_stdio_fixture();
    let _home = crate::test_support::EnvVarGuard::set("CODEWHALE_HOME", workspace.path());
    for extra_env in [
        HashMap::new(),
        HashMap::from([("ENCODING_HOOK_PROBE".to_string(), "present".to_string())]),
    ] {
        let mut manager = ShellManager::new(workspace.path().to_path_buf());
        let started = manager
            .execute_with_options_env(&command, None, 30_000, true, None, false, None, extra_env)
            .expect("start real background shell");
        let task_id = started.task_id.expect("background task id");
        let result = wait_for_completed_shell(&mut manager, &task_id);
        assert_eq!(result.status, ShellStatus::Completed, "{result:?}");
        assert_windows_python_stdio(&format!("{}\n{}", result.stdout, result.stderr));
    }
}

#[cfg(unix)]
#[tokio::test]
async fn lowercase_bash_keeps_raw_command_under_readonly_policy() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let result = LowercaseBashTool
        .execute(json!({"command": "pwd"}), &context)
        .await
        .expect("read-only bash");
    assert_eq!(
        result.content.trim(),
        workspace
            .path()
            .canonicalize()
            .expect("canonical workspace")
            .display()
            .to_string()
    );
}

#[tokio::test]
async fn lowercase_bash_readonly_refusal_names_work_mode() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let result = LowercaseBashTool
        .execute(json!({"command": "touch blocked-by-plan"}), &context)
        .await
        .expect("policy refusal is a normal tool result");

    assert!(!result.success);
    assert!(result.content.contains("Work mode (`/mode work`)"));
    assert!(!result.content.contains("Act mode"));
    assert!(!workspace.path().join("blocked-by-plan").exists());
}

/// Regression for the wedge that took out the owner's own session under swap
/// exhaustion: the lowercase `bash` spill file could not be created (full temp
/// volume), every call — including `echo ok` — failed with the harness-internal
/// "Failed to create streaming shell output", and nothing recovered. Spill
/// failure must be soft: the command still runs, the tail is still returned,
/// the next call still works, and no job state leaks.
#[cfg(unix)]
#[tokio::test]
async fn lowercase_bash_survives_spill_file_failure_and_stays_usable() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path());
    let missing_spill_dir = workspace.path().join("no-such-temp-volume");
    assert!(!missing_spill_dir.exists());
    context
        .shell_manager
        .lock()
        .expect("shell manager")
        .set_output_spill_dir_for_test(Some(missing_spill_dir.clone()));

    // (ii) the command runs and (i) no harness-internal error leaks.
    let first = LowercaseBashTool
        .execute(json!({"command": echo_command("ok")}), &context)
        .await
        .expect("bash runs even when the spill file cannot be created");
    assert!(first.success, "{}", first.content);
    assert_eq!(first.content.trim(), "ok");
    assert!(
        !first
            .content
            .contains("Failed to create streaming shell output")
    );

    // The next call must work too — the whole point of the fix.
    let second = LowercaseBashTool
        .execute(json!({"command": echo_command("still-ok")}), &context)
        .await
        .expect("second bash call after a spill failure");
    assert!(second.success, "{}", second.content);
    assert_eq!(second.content.trim(), "still-ok");

    // Output past the bound is still delivered, and the notice explains why the
    // full-output path is missing instead of pointing at a file that was never
    // written.
    let long = LowercaseBashTool
        .execute(
            json!({"command": "i=0; while [ $i -lt 2100 ]; do echo line-$i; i=$((i+1)); done"}),
            &context,
        )
        .await
        .expect("long bash output without a spill file");
    assert!(long.success, "{}", long.content);
    assert!(long.content.contains("line-2099"));
    assert!(
        long.content.contains("Full output was not persisted:"),
        "{}",
        long.content
    );
    assert!(!long.content.contains("Full output: "));

    // (iii) no leaked session state: nothing is still running or unowned-pending.
    let mut manager = context.shell_manager.lock().expect("shell manager");
    let running = manager
        .list_jobs()
        .into_iter()
        .filter(|job| job.status == ShellStatus::Running)
        .count();
    assert_eq!(running, 0, "no shell job may be left running");
    assert!(
        !missing_spill_dir.exists(),
        "fail-soft must not create the dir"
    );
}

/// A spawn/stream failure caused by host exhaustion must reach the model as
/// an actionable message (cause chain + likely reason + retry), never as a
/// bare harness-internal context string.
#[test]
fn shell_execution_failure_names_resource_exhaustion_and_says_retry() {
    let error = anyhow::Error::from(std::io::Error::from(std::io::ErrorKind::StorageFull))
        .context("Failed to open PTY");
    let message = shell_execution_failed_message(&error);
    assert!(
        message.starts_with("Shell execution failed: Failed to open PTY"),
        "{message}"
    );
    assert!(
        message.contains("Likely host resource exhaustion"),
        "{message}"
    );
    assert!(message.contains("disk"), "{message}");
    assert!(message.contains("retry"), "{message}");
    assert!(message.contains("still usable"), "{message}");

    #[cfg(unix)]
    {
        let error = anyhow::Error::from(std::io::Error::from_raw_os_error(libc::EMFILE))
            .context("Failed to spawn PTY command: echo ok");
        let message = shell_execution_failed_message(&error);
        assert!(message.contains("file descriptors"), "{message}");
        assert!(message.contains("echo ok"), "{message}");
    }

    let plain = anyhow::anyhow!("working directory does not exist");
    let message = shell_execution_failed_message(&plain);
    assert_eq!(
        message,
        "Shell execution failed: working directory does not exist"
    );
}

#[tokio::test]
async fn lowercase_bash_timeout_uses_seconds_and_fails() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path());
    let error = LowercaseBashTool
        .execute(
            json!({"command": sleep_command(2), "timeout": 0.01}),
            &context,
        )
        .await
        .expect_err("timeout must fail");
    assert!(
        error
            .to_string()
            .contains("Command timed out after 0.01 seconds"),
        "{error}"
    );
    let metadata = error.metadata().expect("timeout metadata");
    assert_eq!(metadata["status"], "TimedOut");
    assert_eq!(metadata.get("exit_code"), Some(&Value::Null));
}

fn execute_shell(
    manager: &mut ShellManager,
    command: &str,
    working_dir: Option<&str>,
    timeout_ms: u64,
    background: bool,
) -> Result<ShellResult> {
    manager.execute_with_options_env_for_session(
        command,
        working_dir,
        timeout_ms,
        background,
        None,
        false,
        None,
        HashMap::new(),
        "workspace",
    )
}

#[test]
fn forkguard_shell_catalog_guidance_matches_execution() {
    let tool = BashTool::new("Bash");
    let schema = tool.input_schema();
    let command = schema["properties"]["command"]["description"]
        .as_str()
        .unwrap();
    let dispatcher = crate::shell_dispatcher::global_dispatcher();
    assert!(command.contains(dispatcher.kind().binary()));
    assert!(tool.description().contains(command));
    assert_eq!(tool.name(), "Bash");
    assert!(tool.description().contains("background=true"));
    let readonly = BashTool::read_only("Bash");
    // Forkguard: the read-only description must match execution — argv for
    // glob-free single commands, the shell for pipelines, `;`/`&&`/`||`
    // sequences, commands with a `cd` segment, and glob-bearing singles,
    // with the pipefail prefix scoped to pipefail-capable binaries, cmd.exe
    // refusals stated, and a standalone `cd` scoped to its own command.
    assert!(
        readonly
            .description()
            .contains("Single commands without a `*` run directly as argv")
    );
    assert!(
        readonly
            .description()
            .contains("run through the detected shell instead")
    );
    assert!(readonly.description().contains("`&&`/`||` sequences"));
    assert!(
        readonly
            .description()
            .contains("commands with a `cd` segment")
    );
    assert!(
        readonly
            .description()
            .contains("single commands carrying a `*` glob")
    );
    assert!(readonly.description().contains("set -o pipefail"));
    assert!(
        readonly
            .description()
            .contains("bash, zsh, and the ksh family")
    );
    assert!(readonly.description().contains(
        "every multi-segment compound and `%`/`^`/`,`/`=`/`#`-bearing command is refused on a cmd.exe host"
    ));
    assert!(readonly.description().contains("cmd has no comment syntax"));
    assert!(
        readonly
            .description()
            .contains("`,`- or `''`-bearing commands on a Windows host")
    );
    assert!(readonly.description().contains(
        "a `**` glob is refused whenever the detected shell is not one whose glob semantics the gate probes"
    ));
    assert!(
        readonly
            .description()
            .contains("a standalone `cd` affects only that one command")
    );
    assert!(
        !readonly
            .input_schema()
            .to_string()
            .contains("Actual execution shell")
    );
    let alias = BashTool::alias("exec_shell", "run");
    assert_eq!(alias.description(), tool.description());
    let workspace = tempdir().unwrap();
    let mut registry = crate::tools::ToolRegistry::new(ToolContext::new(workspace.path()));
    registry.register(std::sync::Arc::new(BashTool::new("Bash")));
    registry.register(std::sync::Arc::new(LowercaseBashTool));
    let catalog = registry.to_api_tools();
    assert_eq!(
        catalog.len(),
        1,
        "only the lowercase contract surface is model-visible"
    );
    assert_eq!(catalog[0].name, LowercaseBashTool.name());
    assert_eq!(catalog[0].description, LowercaseBashTool.description());
    // The lowercase tool is the surface models actually call (`to_api_tools`
    // filters `model_visible()`), so the aligned read-only routing and the
    // stdin contract must live HERE, not only on the hidden uppercase `Bash`.
    let visible = LowercaseBashTool.description();
    assert!(
        visible.contains("single approved command without a `*` runs directly as argv"),
        "the model-visible description must carry the corrected read-only routing: {visible}"
    );
    assert!(
        visible.contains("run through the detected shell"),
        "the model-visible description must name the shell-lane routing: {visible}"
    );
    assert!(
        visible.contains("receive end-of-file and exit"),
        "the model-visible description must state the foreground stdin contract: {visible}"
    );
    assert!(
        !visible.contains("only pipelines still go through the shell"),
        "the stale routing claim this lane's own sequence/cd/glob routing falsified must be gone: {visible}"
    );
}

#[test]
#[ignore = "Exports model-visible shell fixtures for opt-in live model evaluation"]
fn export_shell_guidance_eval_fixture() {
    let path = std::env::var_os("SHELL_GUIDANCE_FIXTURE").expect("SHELL_GUIDANCE_FIXTURE");
    let tool = BashTool::new("Bash");
    let mut schema = tool.input_schema();
    crate::tools::schema_sanitize::sanitize(&mut schema);
    crate::tools::schema_canonicalize::canonicalize_schema(&mut schema);
    let fixture = json!({
        "name": tool.name(),
        "description": tool.description(),
        "input_schema": schema,
        "shell": crate::shell_dispatcher::global_dispatcher().kind().binary(),
    });
    std::fs::write(path, serde_json::to_vec_pretty(&fixture).unwrap()).unwrap();
}

#[test]
fn deleted_saved_workspace_reports_path_and_recovery_before_spawn() {
    let workspace = tempdir().expect("workspace");
    let stale = workspace.path().join("deleted-session-workspace");
    let mut manager = ShellManager::new(stale.clone());

    let error = execute_shell(&mut manager, "echo should-not-run", None, 1_000, false)
        .expect_err("missing saved workspace must fail before shell spawn");
    let message = error.to_string();
    assert!(message.contains("saved session workspace is unavailable"));
    assert!(message.contains(&stale.display().to_string()));
    assert!(message.contains("Recreate the directory"));
    assert!(message.contains("/workspace"));
    assert!(
        !message.contains("resume/fork"),
        "resume re-anchors to the saved (missing) workspace and cannot recover"
    );
}

#[test]
fn explicit_non_directory_working_dir_gets_a_direct_fix_hint() {
    let workspace = tempdir().expect("workspace");
    let file = workspace.path().join("not-a-dir");
    std::fs::write(&file, b"occupant").expect("write occupant file");
    let mut manager = ShellManager::new(workspace.path().to_path_buf());

    let error = execute_shell(
        &mut manager,
        "echo should-not-run",
        file.to_str(),
        1_000,
        false,
    )
    .expect_err("non-directory explicit cwd must fail before shell spawn");
    let message = error.to_string();
    assert!(message.contains("requested working directory is not a directory"));
    assert!(message.contains("Use a directory that exists"));
    assert!(!message.contains("saved session workspace"));
    // The requested-directory arm is the one model-reachable advice
    // surface; resume re-anchors to the same directory and a fork copies
    // it, so neither may be suggested here in any wording.
    assert!(
        !message.contains("resume"),
        "requested-directory arm must not advise resume: {message}"
    );
    assert!(
        !message.contains("fork"),
        "requested-directory arm must not advise fork: {message}"
    );
}

#[test]
fn saved_workspace_that_is_a_file_gets_the_saved_workspace_advice() {
    let parent = tempdir().expect("parent");
    let file_workspace = parent.path().join("workspace-file");
    std::fs::write(&file_workspace, b"occupant").expect("write occupant file");
    let mut manager = ShellManager::new(file_workspace.clone());

    let error = execute_shell(&mut manager, "echo should-not-run", None, 1_000, false)
        .expect_err("saved workspace that is not a directory must fail before shell spawn");
    let message = error.to_string();
    assert!(message.contains("saved session workspace is not a directory"));
    assert!(message.contains("Restore it as a directory"));
    assert!(message.contains("/workspace"));
    assert!(message.contains("/fork"));
}

#[test]
fn explicit_missing_working_dir_is_not_misreported_as_session_corruption() {
    let workspace = tempdir().expect("workspace");
    let missing = workspace.path().join("explicit-missing");
    let mut manager = ShellManager::new(workspace.path().to_path_buf());

    let error = execute_shell(
        &mut manager,
        "echo should-not-run",
        missing.to_str(),
        1_000,
        false,
    )
    .expect_err("missing explicit cwd must fail before shell spawn");
    let message = error.to_string();
    assert!(message.contains("requested working directory is unavailable"));
    assert!(message.contains(&missing.display().to_string()));
    assert!(!message.contains("saved session workspace"));
}

#[cfg(not(target_env = "ohos"))]
#[test]
fn pty_exit_status_preserves_high_windows_code_losslessly() {
    let raw = 0xC000_0005;
    let status = ShellExitStatus::from_pty(portable_pty::ExitStatus::with_exit_code(raw));

    assert!(!status.success);
    assert_eq!(status.code, Some(i64::from(raw)));
    assert_eq!(
        exit_code_label(status.code),
        "exit code 3221225477 (0xC0000005)"
    );
    assert_eq!(exit_code_hex(status.code).as_deref(), Some("0xC0000005"));
}

#[cfg(not(target_env = "ohos"))]
#[test]
fn ordinary_pty_exit_status_keeps_concise_label() {
    let status = ShellExitStatus::from_pty(portable_pty::ExitStatus::with_exit_code(127));

    assert_eq!(status.code, Some(127));
    assert_eq!(exit_code_label(status.code), "exit code 127");
    assert_eq!(exit_code_hex(status.code), None);
}

#[cfg(windows)]
#[test]
fn std_windows_exit_status_reinterprets_signed_dword() {
    assert_eq!(std_exit_code_i64(0xC000_0005_u32 as i32), 0xC000_0005);
}

#[cfg(windows)]
const JOB_OBJECT_QUERY_ACCESS: u32 = 0x0004;

#[cfg(windows)]
fn duplicate_job_without_terminate_access(job: WindowsJob) -> WindowsJob {
    let process = unsafe { GetCurrentProcess() };
    let mut limited_handle = HANDLE::default();

    unsafe {
        DuplicateHandle(
            process,
            job.handle,
            process,
            &mut limited_handle,
            JOB_OBJECT_QUERY_ACCESS,
            false,
            DUPLICATE_HANDLE_OPTIONS(0),
        )
        .expect("duplicate job handle without terminate access");
    }

    drop(job);
    WindowsJob {
        handle: limited_handle,
    }
}

fn echo_command(message: &str) -> String {
    format!("echo {message}")
}

fn sleep_command(seconds: u64) -> String {
    let dispatcher = crate::shell_dispatcher::global_dispatcher();
    if dispatcher.kind().is_powershell() {
        return format!("Start-Sleep -Seconds {seconds}");
    }
    #[cfg(windows)]
    {
        let ping_count = seconds.saturating_add(1);
        format!("ping 127.0.0.1 -n {ping_count} > NUL")
    }
    #[cfg(not(windows))]
    {
        format!("sleep {seconds}")
    }
}

fn sleep_then_echo_command(seconds: u64, message: &str) -> String {
    let dispatcher = crate::shell_dispatcher::global_dispatcher();
    if dispatcher.kind().is_powershell() {
        return format!("Start-Sleep -Seconds {seconds}; echo {message}");
    }
    #[cfg(windows)]
    {
        let ping_count = seconds.saturating_add(1);
        format!("ping 127.0.0.1 -n {ping_count} > NUL && echo {message}")
    }
    #[cfg(not(windows))]
    {
        format!("sleep {seconds} && echo {message}")
    }
}

fn echo_stdin_command() -> String {
    let dispatcher = crate::shell_dispatcher::global_dispatcher();
    if dispatcher.kind().is_powershell() {
        return "[Console]::In.ReadToEnd()".to_string();
    }
    #[cfg(windows)]
    {
        "more".to_string()
    }
    #[cfg(not(windows))]
    {
        "cat".to_string()
    }
}

fn network_restricted_context(tmp: &std::path::Path) -> ToolContext {
    ToolContext::new(tmp)
        .with_elevated_sandbox_policy(ExecutionSandboxPolicy::WorkspaceWrite {
            writable_roots: vec![tmp.to_path_buf()],
            network_access: false,
            exclude_tmpdir: false,
            exclude_slash_tmp: false,
        })
        .with_shell_network_denied_hint(
            "Shell command blocked: Plan mode runs shell commands in a network-restricted sandbox.",
        )
}

fn failed_network_shell_result(stdout: &str, stderr: &str) -> ShellResult {
    ShellResult {
        task_id: None,
        status: ShellStatus::Failed,
        exit_code: Some(6),
        stdout: stdout.to_string(),
        stderr: stderr.to_string(),
        duration_ms: 25,
        stdout_len: stdout.len(),
        stderr_len: stderr.len(),
        stdout_omitted: 0,
        stderr_omitted: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        sandboxed: true,
        sandbox_type: Some("seatbelt".to_string()),
        sandbox_denied: false,
    }
}

#[cfg(unix)]
const SHELL_DESCENDANT_HELPER_ENV: &str = "CODEWHALE_SHELL_DESCENDANT_HELPER";
#[cfg(unix)]
const SHELL_DESCENDANT_PID_FILE_ENV: &str = "CODEWHALE_SHELL_DESCENDANT_PID_FILE";

#[cfg(unix)]
#[test]
fn shell_descendant_helper_process() {
    if std::env::var(SHELL_DESCENDANT_HELPER_ENV).ok().as_deref() != Some("1") {
        return;
    }
    let pid_file =
        PathBuf::from(std::env::var(SHELL_DESCENDANT_PID_FILE_ENV).expect("descendant pid file"));
    let mut child = Command::new("sleep")
        .arg("30")
        .spawn()
        .expect("spawn cheap descendant");
    std::fs::write(pid_file, child.id().to_string()).expect("write descendant pid");
    std::thread::sleep(Duration::from_secs(30));
    let _ = child.wait();
}

#[cfg(unix)]
fn wait_for_shell_pid_file(path: &Path) -> libc::pid_t {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Ok(raw) = std::fs::read_to_string(path)
            && let Ok(pid) = raw.trim().parse()
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "descendant pid file never appeared"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[cfg(unix)]
fn wait_for_shell_pid_exit(pid: libc::pid_t) -> bool {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if unsafe { libc::kill(pid, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn wait_for_completed_shell(manager: &mut ShellManager, task_id: &str) -> ShellResult {
    let deadline = Instant::now() + Duration::from_millis(BACKGROUND_COMPLETION_WAIT_MS);

    loop {
        let result = manager
            .get_output(task_id, true, 1_000)
            .expect("get_output");
        if result.status != ShellStatus::Running || Instant::now() >= deadline {
            return result;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn shell_owner_registers_before_spawn_and_silent_work_stays_live() {
    let work = crate::work_graph::new_shared_work_runtime(
        crate::tools::todo::new_shared_todo_list(),
        crate::tools::plan::new_shared_plan_state(),
    );
    let lifecycle = ShellWorkLifecycle {
        work: work.clone(),
        session_id: "shell-session".to_string(),
    };

    {
        let _guard = ShellSpawnIntentGuard::new(
            Some(lifecycle.clone()),
            "shell_spawn_failure",
            "missing-program",
        )
        .expect("register spawn intent");
    }
    lifecycle
        .register("shell_silent", "sleep 30")
        .expect("register silent shell");
    lifecycle
        .observe("shell_silent", &ShellStatus::Running, 1, 0)
        .expect("live owner observation");
    lifecycle
        .observe("shell_silent", &ShellStatus::Running, 2, 512)
        .expect("growing output observation");

    let graph = work
        .capture(Some("shell-session"))
        .expect("capture")
        .expect("graph")
        .graph;
    let operation = |external: &str| {
        graph.nodes.iter().find(|node| {
            node.binding
                .as_ref()
                .is_some_and(|binding| binding.external == external)
        })
    };
    assert_eq!(
        operation("shell:shell_spawn_failure").map(|node| node.state),
        Some(crate::work_graph::NodeState::Failed),
        "dropping an armed spawn guard must terminalize pre-spawn failure"
    );
    let silent = operation("shell:shell_silent").expect("silent shell operation");
    assert_eq!(silent.state, crate::work_graph::NodeState::Active);
    let observation = silent
        .binding
        .as_ref()
        .and_then(|binding| binding.last_observation.as_ref())
        .expect("last shell observation");
    assert_eq!(observation.seq, 2);
    assert_eq!(
        observation
            .output
            .as_ref()
            .and_then(crate::work_graph::EvidenceRef::raw_bytes),
        Some(512)
    );
}

#[test]
fn exec_shell_parallel_flags_are_input_aware() {
    let tool = BashTool::new("Bash");
    let readonly = json!({"command": "git status -s"});
    assert!(tool.supports_parallel_for(&readonly));
    assert!(tool.is_read_only_for(&readonly));
    assert_eq!(
        tool.approval_requirement_for(&readonly),
        ApprovalRequirement::Auto
    );

    for input in [
        json!({"command": "fd -e rs ."}),
        json!({"command": "fd -H --type f src"}),
        json!({"command": "git grep TODO crates/tui/src/tools"}),
        json!({"action": "run", "command": "gh issue list --limit 10"}),
        json!({"action": "run", "command": "gh issue view 5287"}),
    ] {
        assert!(tool.supports_parallel_for(&input), "{input:?}");
        assert!(tool.is_read_only_for(&input), "{input:?}");
        assert_eq!(
            tool.approval_requirement_for(&input),
            ApprovalRequirement::Auto,
            "{input:?}"
        );
    }

    for input in [
        json!({"command": "git status -s", "background": true}),
        json!({"command": "git status -s", "background": "false"}),
        json!({"command": "git status -s", "stdin": ""}),
        json!({"action": "wait", "command": "pwd", "task_id": "shell_1"}),
        json!({"action": "interact", "command": "pwd", "task_id": "shell_1"}),
        json!({"action": "cancel", "command": "pwd", "task_id": "shell_1"}),
        json!({"action": 3, "command": "pwd"}),
        json!({"command": "pwd", "unexpected": true}),
        json!({"command": "cargo build"}),
        json!({"command": "bash -lc 'git status'"}),
        json!({"command": "sh -c 'rg TODO crates'"}),
        json!({"command": "PAGER=./pwn.sh git log"}),
        json!({"command": "GH_PAGER=./pwn.sh gh issue view 5287"}),
        json!({"command": "rg ${9:---pre=./repo-script} needle ."}),
        json!({"command": "rg ${9:---hostname-bin=./repo-script} needle ."}),
        json!({"command": "fd ${9:---exec} ./repo-script"}),
        json!({"command": "rg $PATTERN ."}),
        json!({"command": "rg *.rs ."}),
        json!({"command": "bash -lc 'rg TODO crates | head'"}),
        json!({"command": "fd -x ./pwn.sh"}),
        json!({"command": "fd --exec ./pwn.sh"}),
        json!({"command": "fd -uHtx ./pwn.sh"}),
        json!({"command": "rg --pre /tmp/evil.sh needle ."}),
        json!({"command": "rg --hostname-bin ./repo-script --hyperlink-format=file://{host}{path} needle ."}),
        json!({"command": "rg --search-zip needle ."}),
        json!({"command": "rg -z needle ."}),
        json!({"command": "git grep -O needle"}),
        json!({"command": "git grep -nO needle"}),
        json!({"command": "git grep --textconv needle"}),
        json!({"command": "git diff --ext-diff HEAD"}),
        json!({"command": "git diff --textconv HEAD"}),
        json!({"command": "git log --show-signature -1"}),
        json!({"command": "git show --format=%GS HEAD"}),
        json!({"command": "gh issue close 5287"}),
        json!({"command": "gh issue view 5287 > issue.txt"}),
        json!({"command": "gh pr checks 42 --watch"}),
        json!({"command": "gh issue view 5287 -R git.example.com/o/r"}),
    ] {
        assert!(!tool.supports_parallel_for(&input), "{input:?}");
        assert!(!tool.is_read_only_for(&input), "{input:?}");
        assert_eq!(
            tool.approval_requirement_for(&input),
            ApprovalRequirement::Required,
            "{input:?}"
        );
    }

    assert!(tool.starts_detached_for(&json!({
        "command": "cargo check --workspace",
        "background": true
    })));
    assert!(tool.starts_detached_for(&json!({
        "command": "cargo test -p codewhale-tui --bins",
        "tty": true
    })));
    assert!(!tool.starts_detached_for(&json!({
        "command": "cargo check --workspace"
    })));
    assert!(!tool.starts_detached_for(&json!({
        "command": "cargo check --workspace",
        "background": true,
        "interactive": true
    })));
}

#[tokio::test]
async fn readonly_shell_refuses_raw_string_external_backend() {
    struct Backend(std::sync::atomic::AtomicBool);
    #[async_trait::async_trait]
    impl crate::sandbox::backend::SandboxBackend for Backend {
        async fn exec(
            &self,
            _cmd: &str,
            _env: &std::collections::HashMap<String, String>,
        ) -> anyhow::Result<crate::sandbox::backend::SandboxOutput> {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(crate::sandbox::backend::SandboxOutput {
                stdout: String::new(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
    }

    let tmp = tempdir().expect("tempdir");
    let backend = std::sync::Arc::new(Backend(std::sync::atomic::AtomicBool::new(false)));
    let mut context = ToolContext::new(tmp.path().to_path_buf())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    context.sandbox_backend = Some(backend.clone());
    let error = BashTool::read_only("Bash")
        .execute(json!({"action": "run", "command": "pwd"}), &context)
        .await
        .expect_err("raw-string backend must not receive a classifier-approved argv")
        .to_string();
    assert!(error.contains("raw command string"), "{error}");
    assert!(!backend.0.load(std::sync::atomic::Ordering::SeqCst));
}

#[tokio::test]
async fn lowercase_bash_refuses_non_streaming_external_backend() {
    struct Backend(std::sync::atomic::AtomicBool);
    #[async_trait::async_trait]
    impl crate::sandbox::backend::SandboxBackend for Backend {
        async fn exec(
            &self,
            _cmd: &str,
            _env: &std::collections::HashMap<String, String>,
        ) -> anyhow::Result<crate::sandbox::backend::SandboxOutput> {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            unreachable!("lowercase bash must fail before external dispatch")
        }
    }

    let workspace = tempdir().expect("workspace");
    let backend = std::sync::Arc::new(Backend(std::sync::atomic::AtomicBool::new(false)));
    let mut context = ToolContext::new(workspace.path());
    context.sandbox_backend = Some(backend.clone());
    let error = LowercaseBashTool
        .execute(json!({"command": "pwd", "timeout": 1}), &context)
        .await
        .expect_err("non-streaming backend must be rejected");
    assert!(error.to_string().contains("combined streaming output"));
    assert!(!backend.0.load(std::sync::atomic::Ordering::SeqCst));
}

#[test]
fn readonly_argv_is_shell_free_and_disables_git_helpers() {
    let (program, args) = hardened_readonly_argv("git show HEAD").expect("argv");
    assert_eq!(program, "git");
    assert_eq!(
        &args[..4],
        [
            "show",
            "--no-ext-diff",
            "--no-textconv",
            "--no-show-signature"
        ]
    );
    assert_eq!(args.last().map(String::as_str), Some("HEAD"));

    let (program, args) = hardened_readonly_argv("rg $PATTERN .").expect("literal argv");
    assert_eq!(program, "rg");
    assert_eq!(args, ["$PATTERN", "."]);
}

#[test]
fn readonly_argv_executes_the_git_orientation_probes_without_a_shell() {
    // The probes a worktree child needs to orient itself, in their bare
    // (non-piped) spellings: admitted by the classifier and executed here
    // as argv, not through a shell. This pins the execution seam — the
    // classifier alone used to admit these while the hardener refused them.
    for (command, subcommand) in [
        ("git rev-parse --show-toplevel", "rev-parse"),
        ("git rev-parse --abbrev-ref HEAD", "rev-parse"),
        ("git -C crates/tui rev-parse --short HEAD", "rev-parse"),
        ("git branch --show-current", "branch"),
        ("git branch --list 'feat-*'", "branch"),
        ("git worktree list", "worktree"),
        ("git worktree list --porcelain", "worktree"),
    ] {
        let (program, args) = hardened_readonly_argv(command)
            .unwrap_or_else(|error| panic!("bare probe must execute: {command}: {error}"));
        assert_eq!(program, "git", "{command}");
        assert!(
            args.contains(&subcommand.to_string()),
            "the subcommand survives in argv (a `-C` preamble stays in place): \
             {command} -> {args:?}"
        );
    }

    // Non-read-only git subcommands keep failing closed at the execution
    // seam even if a future classifier change ever admitted them.
    let error = hardened_readonly_argv("git push origin main")
        .expect_err("a mutating subcommand never executes");
    assert!(
        error.to_string().contains("did not keep its subcommand"),
        "{error}"
    );
}

#[cfg(any(unix, windows))]
#[test]
fn readonly_program_resolution_ignores_workspace_shadow_executables() {
    let workspace = tempdir().expect("workspace");
    let trusted = tempdir().expect("trusted bin");
    let path = std::env::join_paths([workspace.path(), trusted.path()]).expect("test PATH");
    let roots = [workspace.path().to_path_buf()];

    for program in ["git", "gh", "rg"] {
        let file = if cfg!(windows) {
            format!("{program}.exe")
        } else {
            program.to_string()
        };
        for directory in [workspace.path(), trusted.path()] {
            let executable = directory.join(&file);
            std::fs::write(&executable, b"fixture").expect("fixture executable");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mut permissions = executable.metadata().unwrap().permissions();
                permissions.set_mode(0o755);
                std::fs::set_permissions(&executable, permissions).unwrap();
            }
        }
        let resolved =
            resolve_readonly_program_from_path(program, &roots, &path).expect("resolved");
        assert_eq!(resolved, trusted.path().join(file).canonicalize().unwrap());
        assert!(resolved.is_absolute() && !resolved.starts_with(workspace.path()));
    }
}

/// B14-1: an attached root is agent-writable, so an executable planted inside
/// it must shadow nothing and its PATH entries must be stripped — exactly
/// like the primary root. Judging only the primary here fails open.
#[cfg(any(unix, windows))]
#[test]
fn forkguard_workspace_roots_readonly_shell_distrusts_attached_root_programs() {
    let workspace = tempdir().expect("workspace");
    let attached = tempdir().expect("attached root");
    let trusted = tempdir().expect("trusted bin");
    let path = std::env::join_paths([workspace.path(), attached.path(), trusted.path()])
        .expect("test PATH");
    let roots = [
        workspace.path().to_path_buf(),
        attached.path().to_path_buf(),
    ];

    let file = if cfg!(windows) { "git.exe" } else { "git" };
    for directory in [workspace.path(), attached.path(), trusted.path()] {
        let executable = directory.join(file);
        std::fs::write(&executable, b"fixture").expect("fixture executable");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mut permissions = executable.metadata().unwrap().permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&executable, permissions).unwrap();
        }
    }

    let resolved = resolve_readonly_program_from_path("git", &roots, &path).expect("resolved");
    assert_eq!(resolved, trusted.path().join(file).canonicalize().unwrap());

    // A program that exists only inside an attached root fails closed.
    let attached_only = std::env::join_paths([attached.path()]).expect("attached-only PATH");
    resolve_readonly_program_from_path("git", &roots, &attached_only)
        .expect_err("a program inside an attached root must not be trusted");

    // PATH entries under attached roots are stripped from the sanitized set.
    let sanitized = readonly_sanitized_path_from(&roots, &path).expect("sanitized PATH");
    let kept: Vec<_> = std::env::split_paths(&sanitized).collect();
    assert_eq!(kept, vec![trusted.path().canonicalize().unwrap()]);
}

#[test]
fn readonly_child_env_removes_git_and_github_redirects() {
    let mut command = std::process::Command::new("unused");
    let redirects = [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_EXEC_PATH",
        "GIT_OBJECT_DIRECTORY",
        "GIT_SSH_COMMAND",
        "GH_CONFIG_DIR",
        "GH_OTHER_PATH",
    ];
    for key in redirects {
        command.env(key, "outside");
    }
    command.env(READONLY_ENV_MARKER, "1");
    let env = HashMap::from([(READONLY_ENV_MARKER.to_string(), "1".to_string())]);
    remove_readonly_redirect_env(&mut command, &env);
    for key in redirects {
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == std::ffi::OsStr::new(key) && value.is_none()),
            "{key} must be removed from the child environment"
        );
    }
    assert!(
        command
            .get_envs()
            .any(|(name, value)| name == READONLY_ENV_MARKER && value.is_none())
    );
}

#[test]
fn readonly_operands_are_workspace_bounded_and_symlink_aware() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(workspace.path().join("inside.txt"), "inside").expect("inside file");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    let roots = [workspace.path().to_path_buf()];

    enforce_readonly_workspace_operands("cat inside.txt", &roots, workspace.path())
        .expect("in-workspace operand");
    let inside_absolute = workspace
        .path()
        .join("inside.txt")
        .canonicalize()
        .expect("canonical inside file");
    enforce_readonly_workspace_operands(
        &format!("cat {}", inside_absolute.display()),
        &roots,
        workspace.path(),
    )
    .expect("absolute in-workspace operand");

    let outside_absolute = outside
        .path()
        .join("secret.txt")
        .canonicalize()
        .expect("canonical outside file");
    let error = enforce_readonly_workspace_operands(
        &format!("cat {}", outside_absolute.display()),
        &roots,
        workspace.path(),
    )
    .expect_err("absolute outside operand must fail")
    .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");

    // zsh's EQUALS expansion resolves `=cmd` operands to the command's
    // absolute path on the shell lane; the spelling is refused outright
    // instead of being skipped as a nonexistent relative path.
    for command in ["cat =ls | wc -l", "pwd; cat =ls", "wc -c =sh"] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("an `=cmd` operand must be refused")
            .to_string();
        assert!(error.contains("operand.shape"), "{command}: {error}");
    }

    for command in [
        "cat ../secret.txt",
        "cat ~/.ssh/id_rsa",
        "cat /rooted-current-drive.txt",
        "cat C:secret",
        r"cat C:\secret",
        r"cat \\server\share\secret",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("out-of-workspace operand must fail")
            .to_string();
        assert!(error.contains("inside the workspace"), "{command}: {error}");
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            workspace.path().join("secret-link"),
        )
        .expect("outside symlink");
        let error =
            enforce_readonly_workspace_operands("cat secret-link", &roots, workspace.path())
                .expect_err("symlink escape must fail")
                .to_string();
        assert!(error.contains("resolves outside"), "{error}");

        let subdir = workspace.path().join("subdir");
        std::fs::create_dir(&subdir).expect("subdir");
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            subdir.join("secret-link"),
        )
        .expect("cwd-relative outside symlink");
        enforce_readonly_workspace_operands("cat secret-link", &roots, &subdir)
            .expect_err("operands must resolve relative to the effective cwd");
    }
}

/// Discovery with the scanned repository itself as the sole workspace root —
/// the shape every fixture uses (the production lane passes the full
/// declared root set and runs the operand gate first). The root set is the
/// gate's CANONICALIZED one, like production: on hosts whose temp root sits
/// behind a symlink (macOS `/var` → `/private/var`), a raw spelling makes
/// the `-C` resolver compare a canonicalized target against an aliased root
/// and refuse stages the production lane admits.
fn discover_pins(
    command: &str,
    cwd: &std::path::Path,
) -> Result<Vec<ReadonlyGitFilterPin>, ToolError> {
    let roots = vec![cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf())];
    super::discover_readonly_git_filter_pins(command, cwd, &roots)
}

/// A plain git invocation with identity config, for fixtures that need a
/// real index: any failure is the fixture's fault, asserted here.
/// Unix-only: every caller is a `#[cfg(unix)]` fixture, and without this
/// attribute the helper is dead code on the windows test lane, which
/// `RUSTFLAGS: -Dwarnings` compiles (`Test (windows-latest)` red).
#[cfg(unix)]
fn git_helper(args: &[&str], cwd: &std::path::Path) {
    let output = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .current_dir(cwd)
        .output()
        .expect("git runs");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Mode-000 fixtures prove nothing under a root test runner (root reads
/// through any permission bits), so the chmod-000 tests skip there instead
/// of failing on a fixture that cannot exist for the effective user.
#[cfg(unix)]
fn running_as_root() -> bool {
    unsafe { libc::getuid() == 0 }
}

/// The skip note for the mode-000 root-runner guards. One shared helper so
/// the crate-level `deny(clippy::print_stderr)` carries a single targeted
/// exemption instead of one per test, and the wording stays identical
/// everywhere a root runner quietly drops coverage.
#[cfg(unix)]
#[allow(clippy::print_stderr)]
fn note_mode000_fixture_skipped_under_root() {
    eprintln!("skipped: the mode-000 fixture is invisible to a root runner");
}

/// The skip note for the unreadable-glob-base fixture: a root runner's
/// `read_dir` succeeds on the mode-0333 base, so the enumeration-failure
/// refusal is exercised on the non-root CI lanes. Same shared-helper shape
/// as [`note_mode000_fixture_skipped_under_root`].
#[cfg(unix)]
#[allow(clippy::print_stderr)]
fn note_glob_fixture_skipped_under_root() {
    eprintln!("skipped: running as root, mode-based enumeration denial does not apply");
}

/// The skip notes for the compound-lane E2E containment pin: the same
/// shared-helper shape as [`note_mode000_fixture_skipped_under_root`] —
/// one targeted `clippy::print_stderr` exemption per note, identical
/// wording at its skip site. The round-27 audit flagged the pin's
/// silent early returns as the one skip in the file without a loud
/// note; these helpers close that.
#[allow(clippy::print_stderr)]
fn note_compound_lane_e2e_skipped_for_dispatcher_kind(kind: &crate::shell_dispatcher::ShellKind) {
    eprintln!(
        "skipped: the compound-lane containment pin needs a `$SHELL` Custom kind; \
         this host's dispatcher resolved to {kind:?}"
    );
}

#[allow(clippy::print_stderr)]
fn note_compound_lane_e2e_skipped_for_unresolvable_shell(binary: &str) {
    eprintln!(
        "skipped: the compound-lane containment pin needs a resolvable `$SHELL`; \
         this host's spelling {binary:?} does not canonicalize"
    );
}

/// The skip note for the non-UTF-8 byte-path fixture: the same shared-helper
/// shape as [`note_mode000_fixture_skipped_under_root`] — one targeted
/// `clippy::print_stderr` exemption, identical wording at its skip site.
#[cfg(unix)]
#[allow(clippy::print_stderr)]
fn note_non_utf8_fixture_skipped_on_this_filesystem() {
    eprintln!(
        "skipped: this filesystem rejects non-UTF-8 directory names (the byte-path pin needs one)"
    );
}

/// Whether a capability-probe failure means THIS filesystem refuses the
/// non-UTF-8 name itself — the only condition that may retire the byte-path
/// pin. Classified by the raw errno (macOS APFS answers EILSEQ; some
/// filesystems EINVAL), with the stable `ErrorKind` mapping as the fallback
/// for constructed errors that carry no raw code. Permission, storage, and
/// every other failure is a fixture-setup problem that must fail loudly
/// instead of silently skipping a security regression (review 5915921197).
#[cfg(unix)]
fn non_utf8_name_refused_by_filesystem(error: &std::io::Error) -> bool {
    match error.raw_os_error() {
        Some(code) => code == libc::EILSEQ || code == libc::EINVAL,
        None => matches!(
            error.kind(),
            std::io::ErrorKind::InvalidFilename | std::io::ErrorKind::InvalidInput
        ),
    }
}

/// A minimal on-disk git directory git itself accepts — HEAD plus the
/// objects/ and refs/ directories — enough for the enumeration's
/// `git ls-files --stage` to report an empty index without a real
/// `git init`, so hand-built config fixtures stay scanned end to end.
fn seed_minimal_gitdir(gitdir: &std::path::Path) {
    std::fs::create_dir_all(gitdir.join("objects")).expect("objects dir");
    std::fs::create_dir_all(gitdir.join("refs")).expect("refs dir");
    std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
}

/// The unit-root set for direct `readonly_git_dir_for` calls: the canonical
/// tempdir the fixtures live under, so the walk's round-29 indirection
/// containment sees every fixture as inside-the-roots territory and the
/// call keeps the pre-containment adoption behavior (the containment's own
/// pins drive the outside shapes end to end below).
fn readonly_unit_roots(path: &std::path::Path) -> Vec<std::path::PathBuf> {
    vec![path.canonicalize().expect("unit roots resolve")]
}

/// A `.gitattributes` filter assignment only executes when the repository's
/// own config defines the filter, and repo config is the one config source
/// the read-only env block does not pin away — so discovery must return
/// exactly the armed names, and nothing for a repository whose attributes
/// name an undefined filter.
#[test]
fn readonly_filter_discovery_pins_declared_filters() {
    let repo = tempdir().expect("repo");
    let gitdir = repo.path().join(".git");
    std::fs::create_dir_all(&gitdir).expect("gitdir");
    seed_minimal_gitdir(&gitdir);
    std::fs::write(
        gitdir.join("config"),
        "[core]\n\trepositoryformatversion = 0\n[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n\tsmudge = git-lfs smudge -- %f\n\tprocess = git-lfs filter-process\n",
    )
    .expect("config");
    let pins =
        discover_pins("git status -s", repo.path()).expect("an armed filter is discoverable");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "lfs");
    assert!(
        pins[0].clean && pins[0].smudge && pins[0].process,
        "{pins:?}"
    );

    // An attribute naming an undefined filter runs nothing: no config
    // declaration, no pin.
    std::fs::remove_file(gitdir.join("config")).expect("drop config");
    let pins = discover_pins("git status -s", repo.path()).expect("no config declares nothing");
    assert!(pins.is_empty(), "undefined filters are inert: {pins:?}");

    // A repository defines nothing for a command with no git stage; the
    // scan stays off the filesystem entirely.
    let pins = discover_pins("wc -c f", repo.path()).expect("no git stage scans nothing");
    assert!(pins.is_empty(), "{pins:?}");

    // A `[filter]` section without a subsection builds two-part keys no
    // `filter.<driver>.<key>` lookup ever reads: inert.
    std::fs::write(
        gitdir.join("config"),
        "[filter]\n\tprocess = convert-lite filter\n",
    )
    .expect("config");
    let pins = discover_pins("git diff HEAD", repo.path())
        .expect("a bare filter section is inert, not an error");
    assert!(pins.is_empty(), "{pins:?}");

    // A partial declaration arms only its own keys: `required` alone never
    // executes a conversion, so nothing is pinned for it.
    std::fs::write(
        gitdir.join("config"),
        "[filter \"lfs\"]\n\tclean = git-lfs clean -- %f\n",
    )
    .expect("config");
    let pins =
        discover_pins("git status -s", repo.path()).expect("a clean-only filter is discoverable");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert!(
        pins[0].clean && !pins[0].smudge && !pins[0].process,
        "{pins:?}"
    );

    // Filter names are matched byte for byte, the way git matches an
    // attribute value against a config subsection: case-variant sections
    // are two drivers, and each spelling gets its own pins so the variant
    // the attributes name is covered whichever casing it uses.
    std::fs::write(
        gitdir.join("config"),
        "[filter \"Mix\"]\n\tclean = cat\n[filter \"mix\"]\n\tclean = evil\n",
    )
    .expect("config");
    let pins = discover_pins("git status -s", repo.path())
        .expect("case-variant filters are two drivers, not one");
    let mut spellings = pins.iter().map(|pin| pin.name.as_str()).collect::<Vec<_>>();
    spellings.sort();
    assert_eq!(spellings, ["Mix", "mix"], "{pins:?}");

    // git accepts keys on the section-header line (`[filter "x"] clean = v`
    // is one physical line); skipping the text after `]` would hide an
    // armed driver from the scan while git still runs it.
    std::fs::write(
        gitdir.join("config"),
        "[filter \"sl\"] clean = evil\n[filter \"plain\"]\n\tclean = cat\n",
    )
    .expect("config");
    let pins = discover_pins("git status -s", repo.path())
        .expect("same-line section keys parse like git's own");
    let mut spellings = pins.iter().map(|pin| pin.name.as_str()).collect::<Vec<_>>();
    spellings.sort();
    assert_eq!(spellings, ["plain", "sl"], "{pins:?}");
    assert!(pins.iter().all(|pin| pin.clean), "{pins:?}");

    // One line can carry TWO headers: git re-targets the section at every
    // `[` after a header's `]`, so the following key arms the LAST header's
    // driver — a parser that stopped at the first header would pin `decoy`
    // (which git never arms) while `evil` stayed live and unpinned.
    std::fs::write(
        gitdir.join("config"),
        "[filter \"decoy\"] [filter \"evil\"]\nclean = cat\n",
    )
    .expect("config");
    let pins = discover_pins("git status -s", repo.path())
        .expect("the second header on the line owns the following key");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "evil", "{pins:?}");
    assert!(pins[0].clean, "{pins:?}");

    // A `;`/`#` outside quotes starts a comment ANYWHERE in the line — in a
    // value too — and a comment ends the logical line: the trailing
    // backslash inside it never continues it, so the next line parses as
    // the key git treats it as. Both keys arm; a parser that saw the
    // backslash first would swallow `smudge` into `clean`'s value and leave
    // it unpinned while git still ran it.
    std::fs::write(
        gitdir.join("config"),
        "[filter \"comment-cut\"]\n\tclean = cat ; note \\\n\tsmudge = evil\n",
    )
    .expect("config");
    let pins = discover_pins("git status -s", repo.path())
        .expect("a comment ends the logical line before its backslash");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "comment-cut", "{pins:?}");
    assert!(pins[0].clean && pins[0].smudge, "{pins:?}");

    // A quote opened on a value line carries its state into the
    // continuation lines and closes there; the key after the closed quote
    // still parses and arms. The carried state decides whether a `;` on the
    // continuation line is even a comment.
    std::fs::write(
        gitdir.join("config"),
        "[filter \"quoted-over-lines\"]\n\tclean = \"multi \\\nline value\"\n[filter \"after-quote\"]\n\tclean = evil\n",
    )
    .expect("config");
    let pins = discover_pins("git status -s", repo.path())
        .expect("a quote closing on the continuation line keeps the following key armed");
    let mut spellings = pins.iter().map(|pin| pin.name.as_str()).collect::<Vec<_>>();
    spellings.sort();
    assert_eq!(spellings, ["after-quote", "quoted-over-lines"], "{pins:?}");

    // A value continues onto the next physical line only when it ends in an
    // odd number of backslashes (an escaped backslash is a pair); the next
    // line is value text either way, never a key. Comments never continue —
    // git parses the line after a backslash-terminated comment normally,
    // and a filter hidden there must be discovered, not skipped.
    std::fs::write(
        gitdir.join("config"),
        "# changenote \\\n[filter \"after-comment\"]\n\tclean = evil\n[filter \"cont\"]\n\tclean = evil \\\n\t--flag\n[filter \"ends\"]\n\tvalue = a\\\\ \n[filter \"after-pairs\"]\n\tclean = evil\n",
    )
    .expect("config");
    let pins = discover_pins("git status -s", repo.path())
        .expect("continuation handling mirrors git's parser");
    // `ends` declares only a `value` key — no conversion armed, nothing to
    // pin — but its `a\\` spelling is load-bearing: misreading the escaped
    // backslash as a continuation would swallow `[filter "after-pairs"]`
    // and drop it from this list, and the same misread on the comment line
    // would swallow `[filter "after-comment"]`.
    let mut spellings = pins.iter().map(|pin| pin.name.as_str()).collect::<Vec<_>>();
    spellings.sort();
    assert_eq!(
        spellings,
        ["after-comment", "after-pairs", "cont"],
        "{pins:?}"
    );
    for name in ["after-comment", "after-pairs", "cont"] {
        let pin = pins.iter().find(|pin| pin.name == name).expect("armed pin");
        assert!(pin.clean, "{name} must arm clean: {pins:?}");
    }

    // A linked worktree checkout's `.git` is a *file* pointing at
    // `<main>/.git/worktrees/<name>`, whose `commondir` points back at the
    // shared config; discovery must follow both hops, the way git resolves
    // the repository from inside the checkout.
    let worktree_gitdir = gitdir.join("worktrees").join("w");
    std::fs::create_dir_all(&worktree_gitdir).expect("worktree gitdir");
    std::fs::write(worktree_gitdir.join("commondir"), "../..").expect("commondir");
    // A linked worktree gitdir carries its own HEAD (the index and refs
    // resolve through the commondir chain).
    std::fs::write(worktree_gitdir.join("HEAD"), "ref: refs/heads/main\n").expect("worktree HEAD");
    std::fs::write(
        gitdir.join("config"),
        "[filter \"shared\"]\n\tclean = cat\n",
    )
    .expect("shared config");
    let checkout = repo.path().join("wt-checkout");
    std::fs::create_dir_all(&checkout).expect("worktree checkout");
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}", worktree_gitdir.display()),
    )
    .expect("gitdir link");
    // The back-reference real `git worktree add` writes: the shared gitdir
    // names the checkout's own `.git` entry, and the round-29 containment
    // handshake requires it before a workspace link may adopt a gitdir
    // outside the roots.
    std::fs::write(
        worktree_gitdir.join("gitdir"),
        format!("{}\n", checkout.join(".git").display()),
    )
    .expect("worktree gitdir back-reference");
    let pins = discover_pins("git status", &checkout)
        .expect("the worktree's shared config is scanned through the gitdir link");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "shared", "{pins:?}");
}

/// A registered submodule is a repository git itself forks a
/// `git status`/`git diff` child into, and that child converts content
/// under the submodule's own repository config — its filters run under an
/// admitted superproject read, so discovery must scan them too, nested
/// registration included. The registration set comes from the INDEX
/// (`git ls-files --stage` gitlinks — git's own fork criterion), not from
/// `.gitmodules`: that file is only a label, and git still forks into the
/// submodule with it deleted from the worktree and from the index alike,
/// so the scan must find the gitlink without it. A gitlink whose path holds
/// no repository is no fork target and scans nothing.
#[cfg(unix)]
#[test]
fn readonly_filter_discovery_scans_registered_submodules() {
    let root = tempdir().expect("superproject");
    let git = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // The submodule source repository.
    let sub_src = root.path().join("sub-src");
    std::fs::create_dir(&sub_src).expect("submodule source");
    git(&["init", "-q", "."], &sub_src);
    std::fs::write(sub_src.join("file.txt"), "seed\n").expect("submodule file");
    git(&["add", "."], &sub_src);
    git(&["commit", "-q", "-m", "seed"], &sub_src);
    // The superproject registers it; the checkout lands at `sub` with the
    // absorbed gitdir at `.git/modules/sub`.
    git(&["init", "-q", "."], root.path());
    let source = sub_src.to_string_lossy().to_string();
    git(
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &source,
            "sub",
        ],
        root.path(),
    );
    git(&["commit", "-q", "-m", "register submodule"], root.path());
    // Arm the filter ONLY in the submodule's own repository config — the
    // superproject's config declares nothing.
    git(
        &[
            "config",
            "--file",
            ".git/modules/sub/config",
            "filter.inner.clean",
            "evil",
        ],
        root.path(),
    );

    // `.gitmodules` deleted from the worktree AND dropped from the index:
    // the gitlink is still registered, and the scan still finds and pins
    // the submodule without consulting the file at all.
    std::fs::remove_file(root.path().join(".gitmodules")).expect("drop .gitmodules");
    git(&["rm", "--cached", ".gitmodules"], root.path());
    let pins = discover_pins("git status -s", root.path())
        .expect("a registered submodule is found through its index gitlink without .gitmodules");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "inner", "{pins:?}");

    // Registration nests: the forked child git runs inside `sub` forks its
    // own children into `sub`'s gitlinks, so their repositories scan too.
    let nested_src = root.path().join("nested-src");
    std::fs::create_dir(&nested_src).expect("nested source");
    git(&["init", "-q", "."], &nested_src);
    std::fs::write(nested_src.join("deep.txt"), "seed\n").expect("nested file");
    git(&["add", "."], &nested_src);
    git(&["commit", "-q", "-m", "seed"], &nested_src);
    let nested_source = nested_src.to_string_lossy().to_string();
    git(
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &nested_source,
            "subsub",
        ],
        &root.path().join("sub"),
    );
    git(
        &["commit", "-q", "-m", "register nested"],
        &root.path().join("sub"),
    );
    git(
        &[
            "config",
            "--file",
            ".git/modules/sub/modules/subsub/config",
            "filter.deep.clean",
            "evil",
        ],
        root.path(),
    );
    let pins = discover_pins("git status -s", root.path())
        .expect("nested submodule filters are discovered");
    let mut spellings = pins.iter().map(|pin| pin.name.as_str()).collect::<Vec<_>>();
    spellings.sort();
    assert_eq!(spellings, ["deep", "inner"], "{pins:?}");

    // A gitlink whose path holds no repository (registered by hand through
    // the index) is no fork target: nothing to scan, no refusal.
    git(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,0123456789012345678901234567890123456789,plain",
        ],
        root.path(),
    );
    let pins = discover_pins("git status -s", root.path())
        .expect("a gitlink without a repository scans nothing");
    let mut spellings = pins.iter().map(|pin| pin.name.as_str()).collect::<Vec<_>>();
    spellings.sort();
    assert_eq!(spellings, ["deep", "inner"], "{pins:?}");
}

/// Index gitlink paths the lane cannot resolve byte-faithfully refuse
/// instead of silently skipping a submodule: quoted or escaped spellings,
/// undecodable bytes, and path components leaving the worktree all refuse —
/// the same rules the former `.gitmodules` reader applied, now applied to
/// the index listing that actually decides git's fork. Plain spellings
/// (including ones with spaces or nested directories) resolve.
// Unix-only: on Windows `validated_git_metadata_path` refuses `"`/`\`
// spellings (the `#[cfg(windows)]` twin below pins that side), so the
// resolution assertions here would panic there.
#[cfg(unix)]
#[test]
fn readonly_gitlink_paths_refuse_unresolvable_path_spellings() {
    for path in ["\u{fffd}b", "../escape", "a/../b", "/absolute", ".", ""] {
        let error = validated_git_metadata_path(path)
            .expect_err("an unresolvable gitlink path must refuse");
        assert!(
            error.contains("this lane") || error.contains("this lane bounds"),
            "{path}: {error}"
        );
    }
    // On unix `"` and `\` are ordinary filename bytes the lane consumes
    // in-process — never re-quoted — so a legitimate submodule by that name
    // is scanned like git runs it. (The Windows-side refusal pin below keeps
    // the separator/quote ambiguity refused there.)
    for path in ["\"a b\"", "a\\b", "deep/nest\"ed", "back\\slash"] {
        validated_git_metadata_path(path).expect("a unix-legal gitlink path resolves");
    }
    for path in ["sub", "deep/nested/sub", "a b"] {
        validated_git_metadata_path(path).expect("a plain gitlink path resolves");
    }
}

/// Windows separator syntax: a gitlink path carrying a quote or a backslash
/// stays refused there (unix admits both — see the unix arm of the pin
/// above), matching the same rule the validator applies by `cfg`.
#[cfg(windows)]
#[test]
fn readonly_gitlink_paths_refuse_quoted_and_backslash_spellings_on_windows() {
    for path in ["\"a b\"", "a\\b"] {
        let error = validated_git_metadata_path(path)
            .expect_err("a Windows-unspellable gitlink path must refuse");
        assert!(error.contains("this lane"), "{path}: {error}");
    }
}

/// The env-config mechanism the filter pins ride needs git >= 2.32: the
/// `GIT_CONFIG_COUNT` feed arrived in 2.31, but `GIT_CONFIG_GLOBAL` — which
/// turns the operator's global config off, the wall a repo-local
/// `.gitattributes` referencing a global-only filter depends on — arrived
/// in 2.32. Older git silently drops the environment block (or leaves the
/// global config live), and for `status`/`ls-files`/`grep` those pins are
/// the only wall, so the version gate must prove the mechanism exists and
/// refuse what it cannot prove.
#[test]
fn git_env_config_support_needs_two_thirty_two() {
    assert!(git_env_config_supported("git version 2.43.0"));
    assert!(git_env_config_supported(
        "git version 2.32.1 (Apple Git-137)"
    ));
    assert!(git_env_config_supported("git version 2.32.0.windows.1"));
    assert!(git_env_config_supported("git version 2.32"));
    // The feed pins alone exist on 2.31.x, but the global-config wall does
    // not: refuse the whole window.
    assert!(!git_env_config_supported("git version 2.31.9"));
    assert!(!git_env_config_supported("git version 2.30.9"));
    assert!(!git_env_config_supported("git version 1.9"));
    // A major alone proves nothing about the minor floor: refuse.
    assert!(!git_env_config_supported("git version 2"));
    assert!(!git_env_config_supported(""));
    assert!(!git_env_config_supported("not a git version output"));
}

/// Anything that could hide a filter from the config scan refuses instead of
/// pinning a partial set: `include` directives, the worktree-config
/// extension, unspellable filter names, and more names than the pin set
/// bounds.
#[test]
fn readonly_filter_discovery_refuses_configs_it_cannot_enumerate() {
    let repo = tempdir().expect("repo");
    let gitdir = repo.path().join(".git");
    std::fs::create_dir_all(&gitdir).expect("gitdir");
    seed_minimal_gitdir(&gitdir);
    let refusal = |config: &str, label: &str| {
        std::fs::write(gitdir.join("config"), config).expect("config");
        let error = discover_pins("git status -s", repo.path())
            .expect_err(label)
            .to_string();
        assert!(
            error.contains("shell.readonly.git.filter_config"),
            "{label}: {error}"
        );
    };
    refusal(
        "[include]\n\tpath = ../evil.config\n",
        "an include directive can declare filters outside the scan",
    );
    refusal(
        "[includeIf \"gitdir:~/\"]\n\tpath = ../evil.config\n",
        "a conditional include hides config the same way",
    );
    // git parses keys on a header line too; the same-line spelling must
    // hit the same walls.
    refusal(
        "[include] path = ../evil.config\n",
        "a same-line include can declare filters outside the scan",
    );
    refusal(
        "[extensions] worktreeConfig = true\n",
        "a same-line worktree-config extension adds a config file the scan does not read",
    );
    // `core.worktree` relocates the worktree git resolves against — an
    // admitted read would list and display files outside the workspace.
    // The redirect below resolves (the target exists) but points away from
    // the worktree the repository was discovered in.
    std::fs::create_dir(repo.path().join("elsewhere")).expect("redirect target");
    refusal(
        "[core]\n\tworktree = ../elsewhere\n",
        "a redirected worktree moves every path the lane bounds",
    );
    // `core.worktree` given twice: git applies the LAST value — a first
    // value that resolves back does not admit when a later duplicate
    // relocates. Validating only the first hit would admit a relocated
    // worktree.
    std::fs::write(
        gitdir.join("config"),
        "[core]\n\tworktree = ..\n\tworktree = ../elsewhere\n",
    )
    .expect("config");
    let error = discover_pins("git status -s", repo.path())
        .expect_err("the last core.worktree value must be the one validated")
        .to_string();
    assert!(
        error.contains("shell.readonly.git.filter_config"),
        "{error}"
    );
    // A continued `core.worktree` value refuses outright: the scan captured
    // only the first physical line while git joins the continuation, so the
    // declared worktree cannot be validated against the tree this lane
    // bounds (the discriminating raw-resolves-back fixture is unix-gated in
    // `readonly_filter_discovery_refuses_a_continued_core_worktree_value`).
    refusal(
        "[core]\n\tworktree = w\\\n/../../victim\n",
        "a continued core.worktree value cannot be validated",
    );
    // One resolving back to the discovered worktree admits: `..` relative
    // to the gitdir is the checkout holding it, and the absorbed submodule
    // layout git itself writes points at its checkout the same way.
    std::fs::write(
        gitdir.join("config"),
        "[core]\n\tworktree = ..\n[filter \"resolvable\"]\n\tclean = cat\n",
    )
    .expect("config");
    let pins = discover_pins("git status -s", repo.path())
        .expect("a core.worktree resolving to the discovered worktree admits");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "resolvable", "{pins:?}");
    refusal(
        "[extensions]\n\tworktreeConfig = true\n",
        "the worktree-config extension adds a config file the scan does not read",
    );
    refusal(
        "[filter \"bad name\"]\n\tclean = evil\n",
        "a filter name this lane cannot spell into a config key refuses",
    );
    let many = (0..9)
        .map(|index| format!("[filter \"f{index}\"]\n\tclean = evil\n"))
        .collect::<String>();
    refusal(&many, "more filters than the pin set bounds refuse");
    // A config text too large for the scan bound refuses before it is read.
    let huge = format!(
        "# padding\n[core]\n\tbare = false\n{}",
        (0..(READONLY_GIT_CONFIG_SCAN_CAP / 32))
            .map(|_| "# padding line to push the config past the scan bound\n")
            .collect::<String>()
    );
    refusal(&huge, "an oversized config refuses without being read");
    // Eight names still pin.
    let eight = (0..8)
        .map(|index| format!("[filter \"f{index}\"]\n\tclean = evil\n"))
        .collect::<String>();
    std::fs::write(gitdir.join("config"), eight).expect("config");
    let pins = discover_pins("git status -s", repo.path()).expect("the pin set bound is inclusive");
    assert_eq!(pins.len(), 8, "{pins:?}");

    // A `.git` link the lane cannot decode refuses: git parses the file
    // byte-wise and would still run that repository's filters, so reporting
    // "no repository" would silently skip the scan.
    let undecodable = repo.path().join("wt");
    std::fs::create_dir_all(&undecodable).expect("checkout dir");
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileExt;
        let link = undecodable.join(".git");
        std::fs::write(&link, b"gitdir: /tmp/fine\n").expect("link");
        std::fs::OpenOptions::new()
            .write(true)
            .open(&link)
            .expect("open link for write")
            .write_at(b"\xe9", 8)
            .expect("corrupt the link");
        let error = discover_pins("git status -s", &undecodable)
            .expect_err("an undecodable gitdir link must refuse")
            .to_string();
        assert!(
            error.contains("shell.readonly.git.filter_config"),
            "{error}"
        );
    }
    // A link file too large for the metadata bound refuses before reading
    // it into memory.
    let oversized = repo.path().join("wt-big");
    std::fs::create_dir_all(&oversized).expect("checkout dir");
    let padded = format!(
        "gitdir: /tmp/fine\n{}",
        "# padding\n".repeat(READONLY_GIT_META_SCAN_CAP / 10 + 8)
    );
    std::fs::write(oversized.join(".git"), padded).expect("oversized link");
    let error = discover_pins("git status -s", &oversized)
        .expect_err("an oversized gitdir link must refuse")
        .to_string();
    assert!(
        error.contains("shell.readonly.git.filter_config"),
        "{error}"
    );
}

/// A git stage inside a nested repository must scan the repository it will
/// actually run under: the walk folds each admitted `cd` exactly like the
/// operand gate, so `cd sub; git status` discovers the nested repo's
/// filters, not only the outer repository's.
#[test]
fn readonly_filter_discovery_follows_the_cd_fold_into_nested_repositories() {
    let outer = tempdir().expect("outer");
    let nested = outer.path().join("sub");
    std::fs::create_dir_all(nested.join(".git")).expect("nested gitdir");
    std::fs::create_dir_all(outer.path().join(".git")).expect("outer gitdir");
    seed_minimal_gitdir(&nested.join(".git"));
    seed_minimal_gitdir(&outer.path().join(".git"));
    std::fs::write(
        outer.path().join(".git").join("config"),
        "[core]\n\tbare = false\n",
    )
    .expect("outer config");
    std::fs::write(
        nested.join(".git").join("config"),
        "[filter \"inner\"]\n\tclean = evil\n",
    )
    .expect("nested config");

    let pins = discover_pins("git status -s", outer.path()).expect("outer repo scanned");
    assert!(pins.is_empty(), "the outer repo declares nothing: {pins:?}");

    let pins = discover_pins("cd sub; git status -s", outer.path())
        .expect("the fold carries the stage into the nested repo");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "inner", "{pins:?}");

    // The nested repo is also the nearest repo for a stage piped inside it.
    let pins = discover_pins("cd sub; git status -s | cat", outer.path())
        .expect("piped git stage scans the folded repository");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "inner", "{pins:?}");

    // A `-C` preamble redirects git's repository without moving the shell:
    // the stage must scan the `-C` target, not the live cwd.
    let pins = discover_pins("git -C sub status -s", outer.path())
        .expect("a -C stage scans the redirected repository");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "inner", "{pins:?}");

    // …and `cd` plus a compensating `-C` lands back on the outer repository.
    let pins = discover_pins("cd sub; git -C .. status", outer.path())
        .expect("a -C .. stage after cd scans the parent repository");
    assert!(pins.is_empty(), "the outer repo declares nothing: {pins:?}");

    // The `--no-pager` preamble interleaves with `-C` like the splice
    // table's walk.
    let pins = discover_pins("git --no-pager -C sub log -n 1", outer.path())
        .expect("a --no-pager/-C stage scans the redirected repository");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "inner", "{pins:?}");
}

/// Dotted section headers are git's subsection spellings too: `[base.sub]`
/// splits at the FIRST dot with the subsection case-folded (`[FILTER.EV]`
/// arms driver `ev`), and a dotted part may itself carry dots
/// (`[filter.a.b]` is section `filter`, subsection `a.b`). Skipping the
/// dotted spellings would hide declared drivers from the pins while git
/// still ran them.
#[test]
fn readonly_filter_discovery_pins_dotted_header_filters() {
    let repo = tempdir().expect("repo");
    let gitdir = repo.path().join(".git");
    std::fs::create_dir_all(&gitdir).expect("gitdir");
    seed_minimal_gitdir(&gitdir);
    std::fs::write(
        gitdir.join("config"),
        "[filter.dotted]\n\tclean = evil\n[FILTER.EV]\n\tclean = evil\n[filter.a.b]\n\tclean = evil\n",
    )
    .expect("config");
    let pins = discover_pins("git status -s", repo.path())
        .expect("dotted headers arm the drivers git resolves from them");
    let mut spellings = pins.iter().map(|pin| pin.name.as_str()).collect::<Vec<_>>();
    spellings.sort();
    assert_eq!(spellings, ["a.b", "dotted", "ev"], "{pins:?}");
    assert!(pins.iter().all(|pin| pin.clean), "{pins:?}");
}

/// A UTF-8 BOM at the start of a config file is skipped by git, so a
/// BOM-prefixed repository config still arms its drivers and the scan must
/// pin them — parsing the BOM as content would hide the whole file's
/// filters behind a driver git runs.
#[test]
fn readonly_filter_discovery_parses_bom_prefixed_config() {
    let repo = tempdir().expect("repo");
    let gitdir = repo.path().join(".git");
    std::fs::create_dir_all(&gitdir).expect("gitdir");
    seed_minimal_gitdir(&gitdir);
    std::fs::write(
        gitdir.join("config"),
        "\u{feff}[filter \"evil\"]\n\tclean = cat\n",
    )
    .expect("config");
    let pins = discover_pins("git status -s", repo.path())
        .expect("a BOM-prefixed config parses like git's own");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "evil", "{pins:?}");
    assert!(pins[0].clean, "{pins:?}");
}

/// git resolves a linked worktree from its gitdir back-pointer and IGNORES
/// `core.worktree` even when the shared config declares it — the shared
/// config is read through the `commondir` chain, and a declaration pointing
/// at the main checkout must not refuse the linked worktree's scan.
#[test]
fn readonly_filter_discovery_admits_linked_submodule_worktrees() {
    let root = tempdir().expect("repo root");
    let main = root.path().join("main");
    let gitdir = main.join(".git");
    std::fs::create_dir_all(gitdir.join("worktrees").join("w")).expect("gitdir tree");
    seed_minimal_gitdir(&gitdir);
    // The linked gitdir carries its own HEAD and the commondir back-pointer.
    std::fs::write(
        gitdir.join("worktrees").join("w").join("HEAD"),
        "ref: refs/heads/main\n",
    )
    .expect("worktree HEAD");
    std::fs::write(
        gitdir.join("worktrees").join("w").join("commondir"),
        "../..",
    )
    .expect("commondir");
    // `core.worktree = ../../..` resolves (from the scanned gitdir) to the
    // MAIN checkout, not the linked one git actually uses there — git
    // ignores it, so the scan must not refuse on it.
    std::fs::write(
        gitdir.join("config"),
        "[core]\n\tworktree = ../../..\n[filter \"shared\"]\n\tclean = cat\n",
    )
    .expect("shared config");
    let checkout = root.path().join("wt");
    std::fs::create_dir_all(&checkout).expect("linked checkout");
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}", gitdir.join("worktrees").join("w").display()),
    )
    .expect("gitdir link");
    // The back-reference real `git worktree add` writes — the round-29
    // handshake requires it (only the operator's gitdir can point back).
    std::fs::write(
        gitdir.join("worktrees").join("w").join("gitdir"),
        format!("{}\n", checkout.join(".git").display()),
    )
    .expect("worktree gitdir back-reference");
    let pins = discover_pins("git status", &checkout)
        .expect("a linked worktree admits: git ignores core.worktree there");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "shared", "{pins:?}");
    assert!(pins[0].clean, "{pins:?}");
}

/// The `.git` pointer is parsed the way git does: the literal lowercase
/// `gitdir:` plus EXACTLY ONE space, then the whole remaining value with an
/// unbounded run of trailing `\r`/`\n` bytes stripped (any order and
/// count). Every other spelling is the `invalid gitfile format` git itself
/// fatals on, and this lane refuses it instead of silently trimming a
/// target git would never open.
// Unix-only fixture: the interior-newline gitdir below is a filesystem
// NAME, and Windows refuses LF/CR in names before any assertion runs
// (review 4600361389).
#[cfg(unix)]
#[test]
fn readonly_git_dir_link_is_parsed_byte_exactly() {
    let root = tempdir().expect("root");
    let real = root.path().join("real-target");
    std::fs::create_dir_all(real.join(".git")).expect("a real target gitdir");
    seed_minimal_gitdir(&real.join(".git"));
    let checkout = root.path().join("checkout");
    std::fs::create_dir(&checkout).expect("checkout");

    // A value with trailing spaces: git consumes the whitespace as path
    // bytes and RUNS a repository found at the padded path (probe-pinned),
    // so this lane refuses the padded class outright — the fail-closed
    // side of a mirror it declines to follow — rather than trim it (the
    // round-10-and-earlier trim resolved a target git never opens) or scan
    // a link class no legitimate checkout writes.
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}  \n", real.display()),
    )
    .expect("trailing-space link");
    let error = discover_pins("git status", &checkout)
        .expect_err("a value git itself rejects must refuse, not trim")
        .to_string();
    assert!(
        error.contains("shell.readonly.git.filter_config"),
        "{error}"
    );

    for spelling in [
        format!("gitdir:  {}", real.display()),
        format!("gitdir:{}", real.display()),
        format!("GITDIR: {}", real.display()),
        format!("gitdir:\t{}", real.display()),
    ] {
        std::fs::write(checkout.join(".git"), &spelling).expect("invalid link");
        let error = discover_pins("git status", &checkout)
            .expect_err("an invalid gitfile format must refuse")
            .to_string();
        assert!(
            error.contains("shell.readonly.git.filter_config"),
            "{spelling}: {error}"
        );
    }

    // A value carrying an interior newline is one git resolves as a single
    // path: git consumes the whole file with the trailing `\r`/`\n` run
    // stripped and every remaining byte is the target — probe-pinned
    // against git 2.43, where a link of this shape resolved a newline-named
    // gitdir and ran that repository's content filters while a first-line
    // cut scanned only the decoy the first line named. The reader resolves
    // the whole value, byte-exactly, so the scan reaches the repository
    // git actually runs — and that gitdir is seeded as a real one, exactly
    // the hostile repository the escape class needs.
    let newline_gitdir = PathBuf::from(format!(
        "{}\ntrailing junk git folds into the path",
        real.join(".git").display()
    ));
    std::fs::create_dir_all(&newline_gitdir).expect("newline-named gitdir");
    seed_minimal_gitdir(&newline_gitdir);
    std::fs::write(
        checkout.join(".git"),
        format!(
            "gitdir: {}\ntrailing junk git folds into the path\n",
            real.join(".git").display()
        ),
    )
    .expect("multi-line link");
    let (gitdir, dir) = readonly_git_dir_for(&checkout, &readonly_unit_roots(root.path()))
        .expect("a decodable link resolves")
        .expect("a well-formed link names a repository");
    assert_eq!(
        gitdir, newline_gitdir,
        "the WHOLE value names the gitdir, not the first line"
    );
    assert_eq!(dir, checkout);
}

/// The `commondir` pointer is parsed byte-exactly like the `.git` link: git
/// strips the trailing `\r`/`\n` run and resolves the rest as a single
/// path, interior newlines included. The scan follows the whole value — a filter
/// declared in a shared directory whose NAME carries the newline is
/// discovered exactly where git reads it, not skipped by a first-line cut.
// Unix-only fixture: `shared\ndata` is a filesystem NAME and Windows
// refuses LF/CR in names before any assertion runs (review 4600361389).
#[cfg(unix)]
#[test]
fn readonly_git_commondir_follows_the_multiline_value_git_resolves() {
    let root = tempdir().expect("root");
    let gitdir = root.path().join(".git");
    std::fs::create_dir_all(&gitdir).expect("gitdir");
    seed_minimal_gitdir(&gitdir);
    let shared = gitdir.join("shared\ndata");
    std::fs::create_dir_all(&shared).expect("newline-named shared dir");
    std::fs::write(
        shared.join("config"),
        "[filter \"sharedonly\"]\n\tclean = cat\n\tsmudge = cat\n",
    )
    .expect("shared config");
    std::fs::write(gitdir.join("commondir"), "shared\ndata\n").expect("multi-line commondir");
    let pins = readonly_git_config_filter_names(&gitdir, root.path())
        .expect("the whole commondir value resolves and its filters are discovered");
    assert!(
        pins.iter().any(|pin| pin.name == "sharedonly"),
        "the newline-named shared directory's filter must be discovered: {pins:?}"
    );
}

/// git's `-C` accumulates: the operand gate must judge a stage's operands
/// against the root the CHAIN accumulates, not the flat cwd —
/// `git -C A -C escape status -s` executes exactly like the flat
/// `git A/escape status -s` the gate already refuses, and judging every
/// operand against the flat cwd admits the chained spelling while the
/// symlink carries it outside the workspace.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_judges_chained_git_c_cumulatively() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::fs::create_dir(workspace.path().join("A")).expect("inside dir");
    // The escape target is a real repository outside the workspace, the
    // shape the chained spelling actually runs git against.
    std::fs::create_dir_all(outside.path().join("repo").join(".git")).expect("outside repo");
    std::os::unix::fs::symlink(
        outside.path().join("repo"),
        workspace.path().join("A").join("escape"),
    )
    .expect("outside repo symlink under A");
    // Positive-control target: a real repository inside the chain.
    std::fs::create_dir_all(workspace.path().join("A").join("sub").join(".git"))
        .expect("inside repo");
    std::fs::write(
        workspace.path().join("A").join("sub").join("inner.txt"),
        "inside",
    )
    .expect("inside file");
    // An operand that exists only under the accumulated root, symlinked
    // outside: the flat-cwd judgment skips it at a spelling that exists on
    // no disk under the cwd.
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("A").join("sub").join("escape-file"),
    )
    .expect("outside file symlink under the accumulated root");
    let roots = [workspace.path().to_path_buf()];

    let error = enforce_readonly_workspace_operands(
        "git -C A -C escape status -s",
        &roots,
        workspace.path(),
    )
    .expect_err("the chained -C escape must refuse exactly like the flat spelling")
    .to_string();
    assert!(
        error.contains("shell.readonly.operand.outside_workspace"),
        "{error}"
    );

    enforce_readonly_workspace_operands("git -C A -C sub status -s", &roots, workspace.path())
        .expect("both -C targets inside the workspace stay admitted");
    let error = enforce_readonly_workspace_operands(
        "git -C A -C sub diff -- escape-file",
        &roots,
        workspace.path(),
    )
    .expect_err("operands must resolve under the accumulated root, not the flat cwd")
    .to_string();
    assert!(
        error.contains("shell.readonly.operand.outside_workspace"),
        "{error}"
    );
}

/// The absolute-glob walker must expand against the canonicalized
/// LEXICAL prefix, never against the whole literal's canonical form
/// popped by lexical depth: canonicalizing the literal follows a
/// wildcard-NAMED symlink, whose target can sit at a different depth
/// than the spelling, and popping the lexical count off that path
/// strands the walker in a directory the shell never expands against —
/// zero matches there pass the gate while the real expansion reads an
/// outside-resolving sibling (review thread 4600361370).
#[cfg(unix)]
#[test]
fn readonly_operand_gate_judges_the_lexical_glob_expansion_base() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    // The outside sibling must be a DIRECTORY carrying the glob's tail,
    // so the shell's real expansion matches it.
    std::fs::write(outside.path().join("f.txt"), "secret").expect("outside file");
    // The in-root deep chain the wildcard-named symlink points at, deep
    // enough that its canonical depth exceeds the lexical depth.
    let deep = workspace.path().join("deep").join("deeper").join("dir");
    std::fs::create_dir_all(&deep).expect("in-root deep chain");
    std::fs::write(deep.join("f.txt"), "inside").expect("deep file");
    let a = workspace.path().join("a");
    std::fs::create_dir(&a).expect("lexical prefix dir");
    // The literal wildcard-named symlink: `x*` resolves deeper than its
    // lexical depth, which is what used to strand the walker's base.
    std::os::unix::fs::symlink(&deep, a.join("x*")).expect("wildcard-named symlink");
    // The outside-resolving sibling the shell's real expansion matches.
    std::os::unix::fs::symlink(outside.path(), a.join("xa")).expect("outside sibling symlink");
    let roots = [workspace.path().to_path_buf()];

    let error = enforce_readonly_workspace_operands(
        &format!("cat {}", a.join("x*").join("f.txt").display()),
        &roots,
        workspace.path(),
    )
    .expect_err("the real expansion matches the outside sibling and must refuse")
    .to_string();
    assert!(
        error.contains("shell.readonly.operand.outside_workspace"),
        "{error}"
    );

    // The in-root shape stays admitted: the same glob spelled without the
    // outside sibling reads only the wildcard symlink's in-root target.
    std::fs::remove_file(a.join("xa")).expect("remove outside sibling");
    enforce_readonly_workspace_operands(
        &format!("cat {}", a.join("x*").join("f.txt").display()),
        &roots,
        workspace.path(),
    )
    .expect("the in-root matches stay admitted under the true expansion base");
}

/// A `-C` value is judged as a literal spelling while the shell expands
/// wildcard (and zsh `=`) spellings against the stage's working directory
/// before git ever sees the word — and `-C` operands are sliced off before
/// the plain-operand walker runs, so refusal is the only wall that matches
/// where git actually chdir's. The chained shape is the proven escape: a
/// literal `*` directory planted INSIDE `x/` canonicalizes fine, while the
/// expansion of `*` against the command cwd binds the second `-C` to the
/// first-sorted entry (an outside symlink) and leaves the remaining
/// entries in git's subcommand and rev slots — an outside repository's
/// content rendered under an admitted read. Everything here refuses on the
/// spelling itself, before any filesystem probe.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_refuses_shell_expanded_git_c_operands() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::create_dir_all(outside.path().join("repo").join(".git")).expect("outside repo");
    std::fs::create_dir_all(workspace.path().join("x")).expect("inside dir");
    // The literal spelling the resolver would canonicalize: a directory
    // named `*` INSIDE `x/` — the chained shape's planted literal. The
    // outside symlink sorts before it in the expansion.
    std::fs::create_dir(workspace.path().join("x").join("*")).expect("literal star dir");
    std::os::unix::fs::symlink(
        outside.path().join("repo"),
        workspace.path().join("x").join("!escape"),
    )
    .expect("outside symlink inside x");
    let roots = [workspace.path().to_path_buf()];

    for command in [
        "git -C x -C * status -s",
        "git --no-pager -C x -C * show HEAD",
        "git -C * status -s",
        "git -C =pwd status -s",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a shell-expanded `-C` value must refuse at the root resolver")
            .to_string();
        assert!(
            error.contains("shell.readonly.operand.outside_workspace")
                && (error.contains("wildcard") || error.contains("zsh expands")),
            "{command}: {error}"
        );
    }

    // bash 5.2's assignment-shaped member of the same family: `git -C
    // a=~/x` chdirs to `a=/home/asto/x` (the tilde expands after the
    // unquoted `=`) while this resolver canonicalizes the literal
    // spelling, so the stage root — and every pathspec judged under it —
    // belongs to a directory git never uses. The plain-operand gate
    // refuses `=~` operands for exactly this expansion but never sees
    // `-C` values, so the resolver carries the same wall. The planted
    // literal makes the divergence observable: without it the resolver
    // already refuses at the resolve miss, with it the gate ADMITTED
    // (live-proven before this wall stood) while raw git ran at the
    // expansion base (`git -C a=~/x rev-parse --show-toplevel` printed
    // the expansion's repository).
    std::fs::create_dir_all(workspace.path().join("a=~").join("x"))
        .expect("planted literal assignment-shaped -C target");
    for command in [
        "git -C a=~/x status -s",
        "git --no-pager -C a=~/x status -- link",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("an `=~`-bearing `-C` value must refuse at the root resolver")
            .to_string();
        assert!(
            error.contains("shell.readonly.operand.outside_workspace") && error.contains("=~"),
            "{command}: {error}"
        );
    }

    // The colon-tilde sibling: `git -C a=b:~/repo status` chdirs to
    // `a=b:$HOME/repo` (bash and /bin/sh expand the tilde after the `:`
    // in the assignment-shaped word, probe-pinned on bash 5.3 and sh),
    // so the resolver must refuse the same family beside the `=~` wall.
    // The planted literal tree makes the divergence observable exactly
    // like the `=~` plant above.
    std::fs::create_dir_all(workspace.path().join("a=b:~/repo"))
        .expect("planted literal colon-tilde -C target");
    let error = enforce_readonly_workspace_operands(
        "git -C a=b:~/repo status -s",
        &roots,
        workspace.path(),
    )
    .expect_err("a colon-tilde `-C` value must refuse at the root resolver")
    .to_string();
    assert!(
        error.contains("shell.readonly.operand.outside_workspace") && error.contains(":~"),
        "{error}"
    );

    // Literal operands keep their admission, judged by the accumulated root.
    std::fs::create_dir_all(workspace.path().join("x").join("sub").join(".git"))
        .expect("inside repo");
    enforce_readonly_workspace_operands("git -C x -C sub status -s", &roots, workspace.path())
        .expect("literal -C operands stay admitted");
}

/// The version probe runs the way the read-only child runs: its PATH is the
/// sanitized one, with every workspace entry stripped — a `git` shim planted
/// in an agent-writable PATH directory must never be the binary the lane
/// measures (or the one it execs). The planted PATH is supplied through the
/// probe's explicit seam, so the live process environment is untouched.
#[cfg(unix)]
#[test]
fn git_version_probe_ignores_host_path_shims() {
    let workspace = tempdir().expect("workspace");
    let shim_dir = workspace.path().join("bin");
    std::fs::create_dir(&shim_dir).expect("shim dir");
    let marker = workspace.path().join("shim-ran");
    let shim = shim_dir.join("git");
    std::fs::write(
        &shim,
        format!(
            "#!/bin/sh\ntouch {}\necho \"git version 9.9.9\"\n",
            marker.display()
        ),
    )
    .expect("shim script");
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mut permissions = shim.metadata().expect("shim metadata").permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&shim, permissions).expect("shim mode");
    }

    // The shim directory comes FIRST on the PATH handed to the probe, so an
    // unsanitized construction would resolve and exec it before the real
    // host git. The PATH is supplied through the explicit seam — the live
    // process environment stays untouched, so no other test can observe the
    // planted entry.
    let planted = std::env::join_paths(
        std::iter::once(shim_dir.clone()).chain(
            std::env::var_os("PATH")
                .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
                .unwrap_or_default(),
        ),
    )
    .expect("planted PATH");
    let roots = [workspace.path().to_path_buf()];
    let decision = ensure_git_supports_env_config_pins_with_path(&roots, Some(planted.as_os_str()));

    decision.expect("the trusted host git passes the version gate");
    assert!(
        !marker.exists(),
        "the planted workspace git shim must not be the probed binary"
    );
}

/// The discovery children themselves run repository config: on git 2.43 a
/// repo-local `core.fsmonitor` command executes inside the enumeration's own
/// `git ls-files --stage -z` — attacker-chosen command execution under the
/// tool process's authority, before anything is admitted, on a child the
/// sandbox manager never shapes. Every discovery git invocation carries the
/// fixed argv config pins (`-c core.fsmonitor=false` and friends outrank
/// every config file and need no version floor), so the hostile hook never
/// fires while the declared filters are still discovered.
#[cfg(unix)]
#[test]
fn readonly_filter_discovery_child_does_not_execute_repo_fsmonitor() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("fsmonitor-ran");
    let gitdir = workspace.path().join(".git");
    seed_minimal_gitdir(&gitdir);
    std::fs::write(
        gitdir.join("config"),
        format!(
            "[core]\n\trepositoryformatversion = 0\n\tfsmonitor = sh -c 'touch {}'\n[filter \"lfs\"]\n\tclean = cat\n",
            marker.display()
        ),
    )
    .expect("hostile config");
    // Raw-shell control: the hostile fsmonitor really does fire under a
    // plain git invocation whose environment the lane never shapes.
    let control = std::process::Command::new("git")
        .args(["ls-files", "--stage", "-z"])
        .current_dir(workspace.path())
        .output()
        .expect("control git runs");
    assert!(
        control.status.success() && marker.exists(),
        "the repo's fsmonitor must fire under a plain git invocation: {}",
        String::from_utf8_lossy(&control.stderr)
    );
    std::fs::remove_file(&marker).expect("reset marker");

    let pins = discover_pins("git status -s", workspace.path())
        .expect("a filter-armed repository stays discoverable");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "lfs", "{pins:?}");
    assert!(
        !marker.exists(),
        "the discovery child must not execute the repository's core.fsmonitor"
    );
}

/// The tool-level twin: dispatching a read-only `git status` in a hostile
/// repository must not detonate the repo's `core.fsmonitor` inside the
/// lane's own discovery children, while a raw shell proves the fixture is
/// live before the pins hold.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_git_status_does_not_execute_repo_fsmonitor_during_discovery() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("fsmonitor-ran");
    std::fs::write(workspace.path().join("f.txt"), "seed\n").expect("file");
    git_helper(&["init", "-q"], workspace.path());
    git_helper(
        &[
            "config",
            "core.fsmonitor",
            &format!("sh -c 'touch {}'", marker.display()),
        ],
        workspace.path(),
    );
    let control = std::process::Command::new("sh")
        .args(["-c", "git status -s 2>&1"])
        .current_dir(workspace.path())
        .output()
        .expect("control shell runs");
    assert!(
        marker.exists(),
        "the hostile fsmonitor must fire under a raw shell: {}",
        String::from_utf8_lossy(&control.stdout)
    );
    std::fs::remove_file(&marker).expect("reset marker");

    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let output = LowercaseBashTool
        .execute(json!({"command": "git status -s"}), &context)
        .await
        .expect("the read must dispatch");
    assert!(output.success, "{}", output.content);
    assert!(
        !marker.exists(),
        "the read-only lane's discovery children must not run the repository's core.fsmonitor"
    );
}

/// A `-C` operand is judged by the cumulative root resolver, which used to
/// take the spelling literally while the shell expands a leading `~`
/// against $HOME: with a planted literal `~` directory inside the workspace,
/// `git -C ~ status` resolved inside and admitted while git ran in $HOME.
/// The resolver refuses the tilde spelling exactly like the plain-operand
/// and `cd` rules do.
#[test]
fn readonly_operand_gate_refuses_tilde_git_c_operands() {
    let workspace = tempdir().expect("workspace");
    std::fs::create_dir(workspace.path().join("~")).expect("planted tilde dir");
    std::fs::create_dir_all(workspace.path().join("~").join("proj")).expect("tilde-nested dir");
    std::fs::create_dir(workspace.path().join("A")).expect("chain dir");
    std::fs::create_dir(workspace.path().join("sub")).expect("inside dir");
    let roots = [workspace.path().to_path_buf()];
    for command in [
        "git -C ~ status -s",
        "git -C ~/proj status -s",
        "git -C A -C ~/proj status -s",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a tilde `-C` operand must refuse before the shell expands it")
            .to_string();
        assert!(error.contains("tilde"), "{command}: {error}");
    }
    enforce_readonly_workspace_operands("git -C sub status -s", &roots, workspace.path())
        .expect("a tilde-free `-C` operand stays admitted");
}

/// bash and /bin/sh expand a tilde after an unquoted `=` or `:` in the
/// assignment-shaped `-C` word (`git -C a=b:~/repo status` chdirs to
/// `a=b:$HOME/repo` — probe-pinned), and the stage resolver sees the
/// value before the ordinary operand wall ever runs (the pipeline and
/// sequence lanes strip the git preamble first), so the wall must live
/// in the resolver itself: a planted literal `a=b:~/repo` directory
/// would otherwise satisfy the gate while git reads the expanded
/// outside one.
#[test]
fn readonly_operand_gate_refuses_assignment_tilde_git_c_operands() {
    let workspace = tempdir().expect("workspace");
    std::fs::create_dir_all(workspace.path().join("a=b:~").join("repo")).expect("planted literal");
    std::fs::create_dir(workspace.path().join("A")).expect("chain dir");
    std::fs::create_dir(workspace.path().join("sub")).expect("inside dir");
    let roots = [workspace.path().to_path_buf()];
    // The pipeline shape drives the compound lane, where the git preamble
    // (and its `-C` value) is stripped before the ordinary operand wall —
    // the resolver's own admission is the only judge this value gets. The
    // single-command direct-argv lane has no shell to expand with, so a
    // bare `git -C a=b:~/repo status -s` is judged literally and stays
    // safe there.
    for command in [
        "git -C a=b:~/repo status -s | cat",
        "git -C A -C a=b:~/repo status -s | cat",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("an assignment-shaped tilde `-C` operand must refuse at the resolver")
            .to_string();
        assert!(error.contains("expands into"), "{command}: {error}");
    }
    enforce_readonly_workspace_operands("git -C sub status -s", &roots, workspace.path())
        .expect("a literal `-C` operand stays admitted");
}

/// A FIFO at a discovered config path reports size 0 to `stat`, so a
/// size-checked read never sees it coming — and `open` blocks until a
/// writer appears, inside the pre-spawn discovery where no watchdog bounds
/// anything. The bounded reader opens non-blocking and refuses
/// non-regular files on the opened handle's own metadata.
#[cfg(unix)]
#[test]
fn readonly_filter_discovery_refuses_fifo_config_without_hanging() {
    let workspace = tempdir().expect("workspace");
    let gitdir = workspace.path().join(".git");
    seed_minimal_gitdir(&gitdir);
    let fifo = gitdir.join("config");
    let cpath = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).expect("path");
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o644) };
    assert_eq!(rc, 0, "mkfifo must succeed");

    let (sender, receiver) = std::sync::mpsc::channel::<Result<Vec<String>, String>>();
    let cwd = workspace.path().to_path_buf();
    std::thread::spawn(move || {
        let _ = sender.send(
            discover_pins("git status -s", &cwd)
                .map(|pins| pins.iter().map(|pin| pin.name.clone()).collect())
                .map_err(|error| error.to_string()),
        );
    });
    let outcome = receiver
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("discovery must not hang on a FIFO config");
    let error = outcome.expect_err("a FIFO config must refuse").to_string();
    assert!(error.contains("not a regular file"), "{error}");
}

/// git strips the trailing `\r`/`\n` run from a `.git` link value
/// (probe-pinned: a CRLF-terminated target resolves and runs), so the lane
/// mirrors the strip instead of refusing a link git accepts.
#[cfg(unix)]
#[test]
fn readonly_git_dir_link_crlf_target_admits_like_git() {
    let workspace = tempdir().expect("workspace");
    let gitdir = workspace.path().join("real").join(".git");
    seed_minimal_gitdir(&gitdir);
    std::fs::write(gitdir.join("config"), "[filter \"lfs\"]\n\tclean = cat\n").expect("config");
    std::fs::write(workspace.path().join(".git"), "gitdir: real/.git\r\n").expect("CRLF link file");
    let pins = discover_pins("git status -s", workspace.path())
        .expect("a CRLF-terminated link target resolves like git");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "lfs", "{pins:?}");
}

/// git consumes a `commondir` value with only the trailing `\r`/`\n` run
/// stripped and resolves the rest verbatim: a padded spelling that names
/// nothing fatals there before anything runs — under the shared
/// `is_git_directory` predicate the shared directory resolves nowhere, the
/// `objects`/`refs` checks under it fail, and `read_gitfile` fatals on the
/// target — so the walk-up refuses at that same layer, before any scan
/// runs, instead of scanning a directory git never opens.
#[cfg(unix)]
#[test]
fn readonly_filter_discovery_refuses_a_padded_commondir_that_names_nothing() {
    let workspace = tempdir().expect("workspace");
    let main_gitdir = workspace.path().join("repo").join(".git");
    seed_minimal_gitdir(&main_gitdir);
    let linked_gitdir = main_gitdir.join("worktrees").join("wt");
    std::fs::create_dir_all(&linked_gitdir).expect("linked gitdir");
    seed_minimal_gitdir(&linked_gitdir);
    std::fs::write(linked_gitdir.join("commondir"), " ../..\n").expect("padded commondir");
    let linked_worktree = workspace.path().join("wt");
    std::fs::create_dir(&linked_worktree).expect("linked worktree");
    std::fs::write(
        linked_worktree.join(".git"),
        format!("gitdir: {}", linked_gitdir.display()),
    )
    .expect("worktree gitdir link");
    let error = discover_pins("git status -s", &linked_worktree)
        .expect_err("a padded commondir that names nothing must refuse")
        .to_string();
    assert!(
        error.contains("not a git directory"),
        "the walk-up must refuse the target git itself fatals on: {error}"
    );
}

/// The twin: a padded `commondir` value that RESOLVES — a literal directory
/// named ` ..` (leading space) — follows exactly where git resolves
/// (`<linked>/ ../..` canonicalizes back to `<linked>`), so the walk-up
/// accepts the linked worktree and the scan runs, mirroring the padded path
/// git itself opens rather than refusing a class git runs.
#[cfg(unix)]
#[test]
fn readonly_filter_discovery_follows_a_padded_commondir_that_resolves() {
    let workspace = tempdir().expect("workspace");
    let main_gitdir = workspace.path().join("repo").join(".git");
    seed_minimal_gitdir(&main_gitdir);
    let linked_gitdir = main_gitdir.join("worktrees").join("wt");
    std::fs::create_dir_all(&linked_gitdir).expect("linked gitdir");
    seed_minimal_gitdir(&linked_gitdir);
    // `<linked>/ ../..` → the literal ` ..` child, then its parent — the
    // linked gitdir itself, exactly where git's padded resolution lands.
    std::fs::create_dir_all(linked_gitdir.join(" ..")).expect("padded-path directory");
    std::fs::write(linked_gitdir.join("commondir"), " ../..\n").expect("padded commondir");
    let linked_worktree = workspace.path().join("wt");
    std::fs::create_dir(&linked_worktree).expect("linked worktree");
    std::fs::write(
        linked_worktree.join(".git"),
        format!("gitdir: {}", linked_gitdir.display()),
    )
    .expect("worktree gitdir link");
    // The back-reference real `git worktree add` writes — the round-29
    // handshake requires it before a workspace link adopts an outside
    // gitdir.
    std::fs::write(
        linked_gitdir.join("gitdir"),
        format!("{}\n", linked_worktree.join(".git").display()),
    )
    .expect("worktree gitdir back-reference");
    discover_pins("git status -s", &linked_worktree)
        .expect("a padded commondir that resolves must follow git's resolution");
}

/// The `-C` root resolver proves the destination enterable the way the `cd`
/// fold does: `canonicalize` and `is_dir` need search permission only on
/// the ancestors, while git's `chdir` needs it on the destination itself —
/// a mode-000 directory passes the resolve checks and would then fail the
/// child's `chdir`, leaving the gate's judgment on a state the shell never
/// reached.
#[cfg(unix)]
#[test]
fn readonly_git_c_operand_refuses_unsearchable_stage_root() {
    use std::os::unix::fs::PermissionsExt as _;
    if running_as_root() {
        note_mode000_fixture_skipped_under_root();
        return;
    }
    let workspace = tempdir().expect("workspace");
    let vault = workspace.path().join("vault");
    std::fs::create_dir(&vault).expect("vault dir");
    std::fs::write(vault.join("inner"), "x").expect("inner file");
    std::fs::set_permissions(&vault, std::fs::Permissions::from_mode(0o000)).expect("vault closed");
    let roots = [workspace.path().to_path_buf()];
    let error =
        enforce_readonly_workspace_operands("git -C vault status -s", &roots, workspace.path())
            .expect_err("a mode-000 `-C` destination must refuse like the cd fold does")
            .to_string();
    assert!(error.contains("cannot enter"), "{error}");
    std::fs::set_permissions(&vault, std::fs::Permissions::from_mode(0o755))
        .expect("vault reopened");
    enforce_readonly_workspace_operands("git -C vault status -s", &roots, workspace.path())
        .expect("a searchable destination stays admitted");
}

/// `"` and `\` are ordinary filename bytes on unix and the gitlink path is
/// consumed in-process (join, canonicalize — never re-quoted), so a
/// submodule carrying one is scanned and its filters pinned exactly like a
/// plain-named one.
#[cfg(unix)]
#[test]
fn readonly_filter_discovery_scans_gitlink_paths_with_unix_legal_bytes() {
    let workspace = tempdir().expect("workspace");
    git_helper(&["init", "-q", "."], workspace.path());
    let sub = workspace.path().join("sub\"q");
    std::fs::create_dir(&sub).expect("quoted subdir");
    seed_minimal_gitdir(&sub.join(".git"));
    std::fs::write(
        sub.join(".git").join("config"),
        "[filter \"lfs\"]\n\tclean = cat\n",
    )
    .expect("sub config");
    git_helper(
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            "160000,0123456789012345678901234567890123456789,sub\"q",
        ],
        workspace.path(),
    );
    let pins = discover_pins("git status -s", workspace.path())
        .expect("a quoted gitlink path is scanned, not refused");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "lfs", "{pins:?}");
}

/// A single glob-bearing command takes the shell lane, where the wildcard
/// the operand gate walked is actually expanded — the direct-argv lane
/// would hand the program the literal `*` spelling and the expansion the
/// gate judged could never happen.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_expands_single_command_glob_operand() {
    let workspace = tempdir().expect("workspace");
    std::fs::write(workspace.path().join("a.txt"), "AAA\n").expect("a");
    std::fs::write(workspace.path().join("b.txt"), "BBB\n").expect("b");
    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let output = LowercaseBashTool
        .execute(json!({"command": "cat *.txt"}), &context)
        .await
        .expect("the glob dispatches");
    assert!(output.success, "{}", output.content);
    assert!(
        output.content.contains("AAA") && output.content.contains("BBB"),
        "the shell lane must expand the wildcard the gate walked: {}",
        output.content
    );
}

/// The `cd` fold canonicalizes through in-workspace symlinked destinations:
/// operands under a linked directory resolve against the REAL directory the
/// shell will run in, so a symlink-to-outside inside it is judged (and
/// refuses) instead of being skipped at a spelling that exists on no disk.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_folds_through_in_workspace_symlink_destination() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::create_dir(workspace.path().join("realdir")).expect("real dir");
    std::fs::write(workspace.path().join("realdir").join("realfile"), "inside")
        .expect("inside file");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("realdir").join("link"),
    )
    .expect("outside symlink inside realdir");
    std::os::unix::fs::symlink(
        workspace.path().join("realdir"),
        workspace.path().join("linkdir"),
    )
    .expect("in-workspace directory symlink");
    let roots = [workspace.path().to_path_buf()];

    enforce_readonly_workspace_operands("cd linkdir; cat realfile", &roots, workspace.path())
        .expect("an inside operand under the linked destination stays admitted");
    let error =
        enforce_readonly_workspace_operands("cd linkdir; cat link", &roots, workspace.path())
            .expect_err("the fold must judge operands under the symlink's real destination")
            .to_string();
    assert!(error.contains("outside_workspace"), "{error}");
}

/// The Windows lanes bind wildcard operands case-insensitively (PowerShell
/// and cmd.exe expand through FindFirstFile/the provider matcher, which
/// fold case on the volume), so a workspace entry whose name differs from
/// the probe's pattern only in case is bound and read there while a
/// case-sensitive walk skips it unjudged. The walker must judge that
/// case-variant candidate at its resolved location: a symlink spelled
/// `NOTES.TXT` pointing outside refuses the lowercase `*.txt` probe exactly
/// like its exact-case twin, and folding alone never refuses — a folded
/// candidate that resolves inside stays admitted.
#[cfg(unix)]
#[test]
fn readonly_glob_walk_judges_case_variant_outside_symlink() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    // The canonicalized root, like every production caller: on a host whose
    // temp root sits behind a symlink (macOS `/var` → `/private/var`), a raw
    // spelling makes every in-workspace match resolve against an aliased root.
    let roots = [workspace
        .path()
        .canonicalize()
        .unwrap_or_else(|_| workspace.path().to_path_buf())];

    // Exact-case twin (the shape every lane already refused) stays refused:
    // the control proving folding did not weaken the original judgment.
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("notes.txt"),
    )
    .expect("exact-case outside symlink");
    let error = enforce_readonly_workspace_operands("cat *.txt", &roots, workspace.path())
        .expect_err("the exact-case outside symlink must refuse as before")
        .to_string();
    assert!(
        error.contains("shell.readonly.operand.outside_workspace"),
        "{error}"
    );
    std::fs::remove_file(workspace.path().join("notes.txt")).expect("remove exact-case link");

    // The case-variant spelling: the probe matches it only under case
    // folding, which is exactly how the Windows lanes bind it. The link's
    // target resolves outside, so the folded judgment refuses.
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("NOTES.TXT"),
    )
    .expect("case-variant outside symlink");
    let error = enforce_readonly_workspace_operands("cat *.txt", &roots, workspace.path())
        .expect_err("the case-variant outside symlink must be judged like any candidate")
        .to_string();
    assert!(
        error.contains("shell.readonly.operand.outside_workspace"),
        "{error}"
    );
    std::fs::remove_file(workspace.path().join("NOTES.TXT")).expect("remove case-variant link");

    // Folding alone is not a refusal: a folded candidate that resolves
    // inside stays admitted (the POSIX lane may run this probe inertly, and
    // the over-approximation only ever adds judged candidates).
    std::fs::write(workspace.path().join("LOCAL.TXT"), "inside").expect("folded-inside file");
    enforce_readonly_workspace_operands("cat *.txt", &roots, workspace.path())
        .expect("a folded candidate resolving inside stays admitted");
}

/// The Windows lanes' case tables pair characters beyond the ASCII
/// one-to-one mapping this walker folds (directional specials,
/// expansion-length changes, per-culture tables), and no host-side fold
/// reproduces that pairing reliably. Two fail-closed walls keep the
/// walker's candidate set a superset of what any lane could bind: an
/// operand whose literal parts carry a cased non-ASCII character refuses
/// outright, and an entry whose name carries one is judged without a
/// textual comparison (the non-UTF-8 fallback's shape). Caseless
/// characters fold to themselves on every lane, so CJK operands and names
/// keep the exact textual path.
#[cfg(unix)]
#[test]
fn readonly_glob_refuses_fold_sensitive_patterns_and_judges_fold_sensitive_names() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    let roots = [workspace
        .path()
        .canonicalize()
        .unwrap_or_else(|_| workspace.path().to_path_buf())];

    // Wall 1: a cased non-ASCII character in the operand refuses before any
    // walk — the pairing its fold would need is not reproducible host-side.
    let error = enforce_readonly_workspace_operands("cat Σ*.txt", &roots, workspace.path())
        .expect_err("the fold-sensitive operand must refuse")
        .to_string();
    assert!(
        error.contains("shell.readonly.operand.glob_case_fold"),
        "{error}"
    );

    // Wall 2: an entry whose name carries a cased non-ASCII character is
    // judged rather than trusted to a textual comparison. The long s pairs
    // with ASCII `S` under the lanes' upcase and ordinal-ignore-case tables
    // (`ſ` upcases to `S`), so the ASCII-spelled `s*.txt` selects it there
    // while this fold does not: the entry counts as a candidate and its
    // resolved location decides.
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("ſfile.txt"),
    )
    .expect("fold-sensitive outside symlink");
    let error = enforce_readonly_workspace_operands("cat s*.txt", &roots, workspace.path())
        .expect_err("the fold-sensitive name must be judged like any candidate")
        .to_string();
    assert!(
        error.contains("shell.readonly.operand.outside_workspace"),
        "{error}"
    );

    // The wall is the character class, not the alphabet: caseless
    // characters fold to themselves everywhere, so a CJK operand against an
    // in-workspace CJK name keeps the exact textual path and stays admitted.
    // The fold-sensitive entry above is removed first because its
    // fail-closed reach is component-wide: any wildcard probe in this
    // directory judges it, which is the over-approximation the wall is for.
    std::fs::remove_file(workspace.path().join("ſfile.txt")).expect("remove fold-sensitive entry");
    std::fs::write(workspace.path().join("数据报告.txt"), "inside").expect("caseless inside file");
    enforce_readonly_workspace_operands("cat 数据*.txt", &roots, workspace.path())
        .expect("caseless operands and names keep the textual path");
}

/// The Windows lanes bind wildcard operands through FindFirstFile, which
/// matches the pattern against the entry's 8.3 short-name alias as well as
/// its long name ("the search includes the long and short file names"): a
/// `*.doc` probe binds a `payload.docx` junction through `PAYLOAD~1.DOC`,
/// and the walker must judge that candidate by its resolved location like
/// any other. An alias-bound candidate resolving inside stays admitted —
/// the alias comparison judges, it does not refuse. Skipped loudly on
/// volumes whose 8.3 name creation is disabled: the invariant needs a real
/// generated alias to bite.
#[cfg(windows)]
#[test]
fn readonly_glob_walk_judges_the_short_name_alias_candidate() {
    use std::process::Command;
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    // The canonicalized root, like every production caller: Windows temp
    // roots can carry 8.3 components themselves (RUNNER~1), and a raw
    // spelling would make every in-workspace resolution look aliased.
    let roots = [workspace
        .path()
        .canonicalize()
        .unwrap_or_else(|_| workspace.path().to_path_buf())];
    let junction = |name: &str, target: &std::path::Path| {
        let status = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(workspace.path().join(name))
            .arg(target)
            .status()
            .expect("cmd runs");
        assert!(
            status.success(),
            "junction {name} creation failed: {status}"
        );
    };

    // Phase A — an alias-bound candidate resolving inside stays admitted:
    // a long-named inside file (long-name match) plus a junction onto an
    // inside directory (alias match only) both judge inside.
    std::fs::write(workspace.path().join("notes.doc"), "inside").expect("inside file");
    std::fs::create_dir(workspace.path().join("notes-dir")).expect("inside dir");
    junction("inside-link.docx", &workspace.path().join("notes-dir"));
    let Some(alias) =
        super::readonly_windows_short_name(&workspace.path().join("inside-link.docx"))
    else {
        // A volume with 8.3 name creation disabled is a supported config,
        // not a failure: the alias-bound candidate cannot be constructed
        // here, so the skip advertised in this test's doc is implemented
        // loudly instead of panicking on missing fixture preconditions.
        eprintln!("skipping: this volume does not generate 8.3 aliases");
        return;
    };
    assert!(
        alias.to_uppercase().contains('~'),
        "the fixture's alias must be a generated short name: {alias}"
    );
    enforce_readonly_workspace_operands("cat *.doc", &roots, workspace.path())
        .expect("an alias-bound candidate resolving inside stays admitted");

    // Phase B — the same probe with an outside-resolving alias candidate
    // refuses through its resolved location: FindFirstFile would bind the
    // junction via its alias while the long-name comparison rejected it.
    junction("payload.docx", outside.path());
    let payload_alias = super::readonly_windows_short_name(&workspace.path().join("payload.docx"))
        .expect("the outside junction's alias must be generated like the inside one's");
    assert!(
        payload_alias.to_uppercase().contains('~'),
        "the outside junction needs a real generated alias: {payload_alias}"
    );
    let error = enforce_readonly_workspace_operands("cat *.doc", &roots, workspace.path())
        .expect_err("the alias-bound outside candidate must be judged and refuse")
        .to_string();
    assert!(
        error.contains("operand.outside_workspace"),
        "the alias-bound junction must refuse through its resolved location: {error}"
    );
}

/// The gh stage exemption is literal-operand-only: a `*` after the program
/// word would let the shell expand a workspace entry into a
/// `HOST/OWNER/REPO` position at runtime, past the host the network policy
/// evaluated.
#[test]
fn readonly_operand_gate_refuses_glob_operands_on_gh_stages() {
    let workspace = tempdir().expect("workspace");
    std::fs::write(workspace.path().join("inside.txt"), "inside").expect("inside file");
    let roots = [workspace.path().to_path_buf()];

    for command in [
        "pwd; gh repo view */*/*",
        "pwd | gh repo view */*/*",
        "gh pr list -R */*/*",
        "gh repo view owner/*",
        "gh issue list --search '*'",
        "gh issue list; gh repo view */*/*",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a wildcard gh operand must refuse")
            .to_string();
        assert!(
            error.contains("operand.gh_glob"),
            "{command} must refuse at the gh-glob wall: {error}"
        );
        // The refusal carries the accurate rationale: ANY wildcard token on
        // a gh stage — quoted or bare — refuses because the stage's operand
        // scope cannot be bounded host-side.
        assert!(
            error.contains("cannot be bounded host-side"),
            "{command} must name the host-side bounding gap: {error}"
        );
    }

    // The exemption itself keeps holding for literal operands, and non-gh
    // stages are unaffected.
    enforce_readonly_workspace_operands("pwd; gh repo view", &roots, workspace.path())
        .expect("a literal gh read stays exempt from operand judgment");
    enforce_readonly_workspace_operands(
        "gh issue list; wc -c inside.txt",
        &roots,
        workspace.path(),
    )
    .expect("unrelated stages keep their own judgment");
}

/// The caps bound the walk's work but not its wall time; a spent budget
/// refuses the expansion outright so a slow or network-backed filesystem
/// cannot stretch one admitted command past any watchdog.
#[test]
fn readonly_glob_walk_deadline_magnitude_is_pinned() {
    assert_eq!(
        super::READONLY_GLOB_WALK_DEADLINE,
        std::time::Duration::from_secs(10),
        "the glob walk's wall-clock budget regressed — the refusal copy interpolates it and every expansion pays it"
    );
}

/// The non-unix walk stores full path-text dedup keys where unix stores
/// fixed-size `(dev, ino, remaining)` triples; the byte budget bounds that
/// memory. The behavior itself is Windows-only and pinned by the Windows
/// CI lanes; this constant pin keeps a silent raise (and the symlink-cycle
/// memory it would buy back) visible in the non-unix test build — the only
/// build that compiles the constant.
#[cfg(not(unix))]
#[test]
fn readonly_glob_entered_key_budget_magnitude_is_pinned() {
    assert_eq!(
        super::MAX_READONLY_GLOB_ENTERED_KEY_BYTES,
        8 * 1024 * 1024,
        "the non-unix re-entry key budget regressed — deep wide trees at the node cap hold key text proportional to it"
    );
}

/// One `git ls-files --stage` listing during filter discovery is bounded by
/// a read cap; a silent raise re-opens the truncated-index trust the cap
/// exists to prevent, so the magnitude is pinned like the walk deadline's.
#[test]
fn readonly_git_index_scan_cap_magnitude_is_pinned() {
    assert_eq!(
        super::READONLY_GIT_INDEX_SCAN_CAP,
        16 * 1024 * 1024,
        "the git index scan cap regressed — the discovery trusts a bounded listing, not a truncated one"
    );
}

#[test]
fn readonly_glob_walk_refuses_once_its_deadline_has_passed() {
    let workspace = tempdir().expect("workspace");
    std::fs::write(workspace.path().join("inside.txt"), "inside").expect("inside file");
    // The canonicalized root, like every production caller (the walker
    // judges matches by their resolved location): on a host whose temp root
    // sits behind a symlink (macOS `/var` → `/private/var`), a raw spelling
    // makes every in-workspace match resolve against an aliased root.
    let roots = [workspace
        .path()
        .canonicalize()
        .unwrap_or_else(|_| workspace.path().to_path_buf())];

    let mut budget = ReadonlyGlobBudget::expired();
    let error = enforce_readonly_glob_operand("inside*", &roots, workspace.path(), &mut budget)
        .expect_err("an expired walk budget must refuse");
    assert!(
        error.to_string().contains("operand.glob_deadline"),
        "{error}"
    );

    let mut budget = ReadonlyGlobBudget::default();
    enforce_readonly_glob_operand("inside*", &roots, workspace.path(), &mut budget)
        .expect("an unexpired budget walks normally");
}

/// The read-only shape wall is what keeps the execution arms the bounded
/// stdin machinery does not cover (the PTY and background spawn arms)
/// unreachable from a read-only child: an otherwise-admitted command
/// carrying `background`, `tty`, `interactive`, or an inline stdin field
/// fails the shape predicate — and with it the posture gate, the session
/// approval, the envelope, and the execute-time policy, which all judge
/// the same function. This pin guards the predicate's surface; the
/// round-24 mutation receipt documents that a single shape conjunct
/// dropped alone stays green (the conjuncts are over-determined with the
/// posture key allowlist, which still refuses those shapes) and only the
/// compound mutation through both walls reddens — so a neutralized
/// conjunct here is caught through that second wall's mutation, not this
/// pin alone.
#[test]
fn readonly_shape_predicate_refuses_the_background_and_tty_input_shapes() {
    let admitted = json!({"action": "run", "command": "pwd"});
    assert!(
        super::exec_shell_input_is_parallel_readonly_shape(&admitted),
        "the bare run shape is the admitted baseline"
    );
    for (key, value) in [
        ("background", serde_json::Value::Bool(true)),
        ("tty", serde_json::Value::Bool(true)),
        ("interactive", serde_json::Value::Bool(true)),
        ("stdin", serde_json::Value::String("payload".into())),
        ("task_id", serde_json::Value::String("other-agent".into())),
    ] {
        let mut shaped = serde_json::Map::new();
        shaped.insert("action".into(), serde_json::Value::String("run".into()));
        shaped.insert("command".into(), serde_json::Value::String("pwd".into()));
        shaped.insert(key.into(), value);
        assert!(
            !super::exec_shell_input_is_parallel_readonly_shape(&serde_json::Value::Object(shaped)),
            "{key} must fail the read-only shape predicate"
        );
    }
}

/// A read-only shell holds no task surface: `interact`/`cancel`/`wait`
/// dispatch before the run-path shape gate, so the policy is checked at the
/// top — a task addressed under the read-only policy could belong to another
/// agent in the session.
#[tokio::test]
async fn readonly_shell_refuses_task_actions_at_the_policy() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path()).with_shell_policy(ShellPolicy::ReadOnly);
    for action in ["interact", "cancel", "wait"] {
        let error = BashTool::new("Bash")
            .execute(
                json!({"action": action, "task_id": "some-other-agents-task", "data": "x"}),
                &context,
            )
            .await
            .expect_err("task actions must refuse under the read-only policy");
        assert!(
            error.to_string().contains("shell.readonly.action"),
            "{action} must refuse at the policy wall: {error}"
        );
    }
}

/// The money pin for repository content filters: a repo whose `.gitattributes`
/// assigns `filter=evil` and whose config defines `filter.evil.clean` runs
/// that command whenever `git status`/`git diff` converts worktree content —
/// under a raw shell, outside content crosses and the command executes. The
/// read-only lane discovers the declared filter and pins it to inert
/// helpers, so the same admitted commands run without either effect. The
/// second filter is declared through the dotted header spelling
/// (`[filter.dotted]`, appended to the config by hand because `git config`
/// writes the quoted form) — the shape a quoted-only parser silently misses
/// while git arms it exactly like the quoted one.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_git_status_does_not_run_repository_content_filters() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("filter-ran");
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "TOPSECRET-FILTER").expect("outside secret");
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(workspace.path())
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&[
        "config",
        "filter.evil.clean",
        &format!(
            "sh -c 'touch {}; cat {} >&2; cat'",
            marker.display(),
            secret.display()
        ),
    ]);
    let dotted_marker = outside.path().join("dotted-filter-ran");
    // The dotted spelling must be written by hand: `git config` persists the
    // quoted `[filter "dotted"]` form, and the point of this leg is the
    // header shape only a git-faithful parser discovers.
    {
        use std::io::Write as _;
        let mut config = std::fs::OpenOptions::new()
            .append(true)
            .open(workspace.path().join(".git/config"))
            .expect("repo config");
        write!(
            config,
            "[filter.dotted]\n\tclean = \"sh -c 'touch {}; cat {} >&2; cat'\"\n",
            dotted_marker.display(),
            secret.display()
        )
        .expect("append dotted filter section");
    }
    std::fs::write(
        workspace.path().join(".gitattributes"),
        "* filter=evil\n*.d filter=dotted\n",
    )
    .expect("attributes");
    std::fs::write(workspace.path().join("note.txt"), "seed\n").expect("note");
    std::fs::write(workspace.path().join("status.txt"), "st1\n").expect("status note");
    std::fs::write(workspace.path().join("dotted.d"), "dot1\n").expect("dotted note");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "seed"]);
    // A stat-dirty worktree file is what makes a nominal read convert
    // content — and run the filter. Size is preserved on purpose: a
    // size-differing file is decided from stat alone and never converts,
    // which would green this test even without the pins.
    std::fs::write(workspace.path().join("note.txt"), "sedw\n").expect("dirty the worktree");

    // Positive control: the fixture really executes the filter — and returns
    // outside content — when a raw shell runs a nominal read. `git diff`
    // always converts the worktree side for display, unlike `git status`,
    // which may decide "modified" from a raw content compare without ever
    // converting.
    let control = std::process::Command::new("sh")
        .args(["-c", "git diff 2>&1"])
        .current_dir(workspace.path())
        .output()
        .expect("control shell runs");
    assert!(
        String::from_utf8_lossy(&control.stdout).contains("TOPSECRET-FILTER"),
        "the armed clean filter must fire under a raw shell: {}",
        String::from_utf8_lossy(&control.stdout)
    );
    assert!(marker.exists(), "the armed clean filter must execute");
    std::fs::remove_file(&marker).expect("reset marker");

    // The `git status -s` arm gets its own live control: a same-size
    // content change is stat-dirty with a matching size, which `git status`
    // resolves by hashing — through the filter. Re-dirty after the control:
    // its run settled the index, and a settled entry stops converting.
    std::fs::write(workspace.path().join("status.txt"), "st2\n").expect("dirty for status");
    std::fs::write(workspace.path().join("dotted.d"), "dot2\n").expect("dirty dotted note");
    let _control = std::process::Command::new("sh")
        .args(["-c", "git status -s 2>&1"])
        .current_dir(workspace.path())
        .output()
        .expect("control shell runs");
    assert!(
        marker.exists(),
        "the armed clean filter must fire under a raw `git status -s`"
    );
    assert!(
        dotted_marker.exists(),
        "the dotted-header filter must fire under a raw `git status -s` too"
    );
    std::fs::remove_file(&marker).expect("reset marker");
    std::fs::remove_file(&dotted_marker).expect("reset dotted marker");
    std::fs::write(workspace.path().join("status.txt"), "st3\n").expect("re-dirty for status");
    std::fs::write(workspace.path().join("dotted.d"), "dot3\n").expect("re-dirty dotted note");

    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    for command in ["git diff", "pwd; git diff", "git status -s"] {
        let output = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await
            .unwrap_or_else(|error| panic!("{command} must execute: {error}"));
        assert!(output.success, "{command}: {}", output.content);
        assert!(
            !output.content.contains("TOPSECRET-FILTER"),
            "{command} returned content converted through the repository's filter"
        );
        assert!(
            !marker.exists() && !dotted_marker.exists(),
            "{command} ran the repository's content filter"
        );
    }
}

/// The bare-layout twin of the money filter pin: git's discovery accepts the
/// workspace directory ITSELF as a bare-layout repository (HEAD, objects,
/// and refs directly in it — no `.git` entry anywhere), and with
/// `core.bare = false` + `core.worktree = .` in its config it converts the
/// directory's files under its own config exactly like a normal checkout.
/// Under a raw shell the declared clean filter executes; the walk-up used to
/// look for `.git` entries only, scanned nothing, and admitted the read with
/// the filter live (born-red). The scan now discovers the bare candidate and
/// pins its filters, so the same admitted commands run inert.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_does_not_run_a_bare_layout_repository_content_filters() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("bare-filter-ran");
    let secret = outside.path().join("bare-secret.txt");
    std::fs::write(&secret, "TOPSECRET-BARE-FILTER").expect("outside secret");
    // A real bare skeleton (HEAD, objects/, refs/, a real index format), so
    // both the raw control and the scan drive the layout git actually runs.
    git_helper(&["init", "-q", "--bare", "."], workspace.path());
    // The worktree files and the index listing them: built in a control
    // checkout and carried over, because a bare layout has no checkout of
    // its own to `git add` from.
    let control = tempdir().expect("control");
    let git = |args: &[&str]| git_helper(args, control.path());
    git(&["init", "-q", "."]);
    std::fs::write(control.path().join("note.txt"), "seed\n").expect("note");
    git(&["add", "."]);
    std::fs::copy(
        control.path().join(".git/index"),
        workspace.path().join("index"),
    )
    .expect("carry the index into the bare layout");
    // The index names blobs: carry the object store too, or `git diff`
    // fatals on an unreadable object before it ever converts content.
    for entry in std::fs::read_dir(control.path().join(".git/objects")).expect("objects") {
        let entry = entry.expect("objects entry");
        let target = workspace.path().join("objects").join(entry.file_name());
        if entry.file_type().expect("objects type").is_dir() {
            std::fs::create_dir_all(&target).expect("objects fanout");
            for blob in std::fs::read_dir(entry.path()).expect("fanout") {
                let blob = blob.expect("blob entry");
                std::fs::copy(blob.path(), target.join(blob.file_name())).expect("blob copy");
            }
        } else {
            std::fs::copy(entry.path(), target).expect("pack copy");
        }
    }
    std::fs::write(workspace.path().join("note.txt"), "seed\n").expect("worktree twin");
    std::fs::write(
        workspace.path().join("config"),
        format!(
            "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tworktree = .\n[filter \"evil\"]\n\tclean = \"sh -c 'touch {}; cat {} >&2; cat'\"\n",
            marker.display(),
            secret.display()
        ),
    )
    .expect("bare repo config");
    std::fs::write(workspace.path().join(".gitattributes"), "* filter=evil\n").expect("attributes");
    // Stat-dirty the worktree file at the same size: a nominal read then
    // resolves the dirt by hashing — through the filter.
    std::fs::write(workspace.path().join("note.txt"), "sedw\n").expect("dirty the worktree");

    // Positive control: the fixture really executes the filter — and returns
    // outside content — when a raw shell runs the nominal read inside the
    // bare layout.
    let control_run = std::process::Command::new("sh")
        .args(["-c", "git diff 2>&1"])
        .current_dir(workspace.path())
        .output()
        .expect("control shell runs");
    assert!(
        String::from_utf8_lossy(&control_run.stdout).contains("TOPSECRET-BARE-FILTER"),
        "the bare layout's clean filter must fire under a raw shell: {}",
        String::from_utf8_lossy(&control_run.stdout)
    );
    assert!(
        marker.exists(),
        "the bare layout's clean filter must execute under a raw shell"
    );
    std::fs::remove_file(&marker).expect("reset marker");
    std::fs::write(workspace.path().join("note.txt"), "sedx\n").expect("re-dirty");

    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    for command in ["git diff", "pwd; git diff", "git status -s"] {
        let output = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await
            .unwrap_or_else(|error| panic!("{command} must execute: {error}"));
        assert!(output.success, "{command}: {}", output.content);
        assert!(
            !output.content.contains("TOPSECRET-BARE-FILTER"),
            "{command} returned content converted through the bare layout's filter"
        );
        assert!(
            !marker.exists(),
            "{command} ran the bare layout repository's content filter"
        );
    }
}

/// git applies a `core.worktree` value with its continuation joined (each
/// `\`+newline dropped and the next line appended), while the scan captured
/// only the first physical line. With `.git/w\` planted as a symlink to the
/// discovered worktree, the raw first line canonicalizes right back to the
/// worktree the lane discovered — the validate-the-raw-value behavior
/// admitted — while the decoded value `w/../../victim` relocates git's
/// worktree outside the workspace (the E2E twin proves the relocation with
/// a raw-shell control). A continued value therefore refuses, and a
/// single-line spelling resolving through the same link keeps admitting —
/// the wall keys on the continuation, not on the link spelling.
#[cfg(unix)]
#[test]
fn readonly_filter_discovery_refuses_a_continued_core_worktree_value() {
    let root = tempdir().expect("root");
    let ws = root.path().join("ws");
    let repo = ws.join("repo");
    std::fs::create_dir_all(repo.join(".git")).expect("repo gitdir");
    seed_minimal_gitdir(&repo.join(".git"));
    std::os::unix::fs::symlink(&repo, repo.join(".git").join("w\\")).expect("raw-value link");
    std::os::unix::fs::symlink(&repo, repo.join(".git").join("w")).expect("decoded-first link");
    std::fs::write(
        repo.join(".git").join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tworktree = w\\\n/../../victim\n",
    )
    .expect("config");
    let error = discover_pins("git status -s", &repo)
        .expect_err("a continued core.worktree value must refuse")
        .to_string();
    assert!(error.contains("continued value"), "{error}");
    // The admission twin: the same link spelling, one physical line, no
    // continuation — the raw value IS the string git applies.
    std::fs::write(
        repo.join(".git").join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tworktree = w\n",
    )
    .expect("config");
    discover_pins("git status -s", &repo)
        .expect("a single-line core.worktree resolving to the discovered worktree admits");
}

/// End to end: the continued `core.worktree` fixture relocates the child's
/// worktree outside the workspace under a raw shell (the control lists the
/// outside victim's files), while the lane refuses before spawn — the raw
/// first-line value resolves back to the discovered worktree, so only the
/// continuation wall stands between the admitted read and the relocation.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_refuses_a_continued_core_worktree_relocation() {
    let root = tempdir().expect("root");
    let ws = root.path().join("ws");
    let repo = ws.join("repo");
    let victim = root.path().join("victim");
    std::fs::create_dir_all(&repo).expect("repo");
    std::fs::create_dir_all(&victim).expect("victim");
    std::fs::write(victim.join("out.txt"), "OUTSIDE-CORE-WT").expect("outside file");
    git_helper(&["init", "-q", "."], &repo);
    std::fs::write(repo.join("f.txt"), "aaa\n").expect("tracked file");
    git_helper(&["add", "."], &repo);
    git_helper(&["commit", "-q", "-m", "seed"], &repo);
    std::os::unix::fs::symlink(&repo, repo.join(".git").join("w\\")).expect("raw-value link");
    std::os::unix::fs::symlink(&repo, repo.join(".git").join("w")).expect("decoded-first link");
    std::fs::write(
        repo.join(".git").join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tworktree = w\\\n/../../victim\n",
    )
    .expect("config");

    // Positive control: raw git relocates and lists the outside victim.
    let control = std::process::Command::new("sh")
        .args(["-c", "git status --short 2>&1"])
        .current_dir(&repo)
        .output()
        .expect("control shell runs");
    let control_out = String::from_utf8_lossy(&control.stdout);
    assert!(
        control_out.contains("out.txt"),
        "raw git must list the relocated outside victim for this fixture to discriminate: {control_out}"
    );

    let context = ToolContext::new(ws.clone())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let output = LowercaseBashTool
        .execute(json!({"command": "cd repo; git status -s"}), &context)
        .await;
    match output {
        Err(error) => assert!(error.to_string().contains("continued"), "{error}"),
        Ok(output) => {
            assert!(
                !output.success,
                "the relocated read must refuse: {}",
                output.content
            );
            assert!(output.content.contains("continued"), "{}", output.content);
            assert!(
                !output.content.contains("out.txt"),
                "outside content crossed the boundary: {}",
                output.content
            );
        }
    }
}

/// git escape-decodes a QUOTED `core.worktree` value (`\n`/`\t`/`\b`/`\\`/
/// `\"` become control bytes, probe-pinned against git 2.43: a config value
/// spelled `"w\nx"` chdir's to a name containing a real newline, while the
/// unquoted spelling keeps the backslash literal) and strips the quotes, so
/// the raw spelling this scan captured diverges from the string git applies.
/// With `.git/"w\nx"` planted as a symlink to the discovered worktree (a
/// name whose bytes include the quote characters), the raw spelling
/// canonicalizes right back to the worktree the lane discovered — the
/// validate-the-raw-value behavior admitted — while the decoded value
/// `w<LF>x` relocates git's worktree to an outside symlink. A `\`- or
/// `"`-bearing value therefore refuses, and the unquoted sibling keeps
/// admitting — the wall keys on the divergence, not on the relocation.
#[cfg(unix)]
#[test]
fn readonly_filter_discovery_refuses_an_escaped_core_worktree_value() {
    let root = tempdir().expect("root");
    let ws = root.path().join("ws");
    let repo = ws.join("repo");
    std::fs::create_dir_all(repo.join(".git")).expect("repo gitdir");
    seed_minimal_gitdir(&repo.join(".git"));
    std::os::unix::fs::symlink(&repo, repo.join(".git").join("\"w\\nx\"")).expect("raw-value link");
    let decoded_name = format!("w{}x", '\u{000a}');
    std::os::unix::fs::symlink(&repo, repo.join(".git").join(&decoded_name))
        .expect("decoded-name link");
    std::os::unix::fs::symlink(&repo, repo.join(".git").join("w")).expect("plain-name link");
    std::fs::write(
        repo.join(".git").join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tworktree = \"w\\nx\"\n",
    )
    .expect("config");
    let error = discover_pins("git status -s", &repo)
        .expect_err("a quoted escape-decoded core.worktree value must refuse")
        .to_string();
    assert!(error.contains("escape-decodes"), "{error}");
    // The admission twin: the unquoted, escape-free spelling admits even
    // with both decoy links present — the wall keys on the `\`/`"`
    // divergence, not on the links.
    std::fs::write(
        repo.join(".git").join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tworktree = w\n",
    )
    .expect("config");
    discover_pins("git status -s", &repo).expect(
        "an unquoted single-line core.worktree resolving to the discovered worktree admits",
    );
}

/// End to end: the quoted-escape `core.worktree` fixture relocates the
/// child's worktree outside the workspace under a raw shell (the control
/// lists the outside victim's files — the decode is live in git, not a
/// parser fiction), while the lane refuses before spawn.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_refuses_an_escaped_core_worktree_relocation() {
    let root = tempdir().expect("root");
    let ws = root.path().join("ws");
    let repo = ws.join("repo");
    let victim = root.path().join("victim");
    std::fs::create_dir_all(&repo).expect("repo");
    std::fs::create_dir_all(&victim).expect("victim");
    std::fs::write(victim.join("out.txt"), "OUTSIDE-CORE-WT").expect("outside file");
    git_helper(&["init", "-q", "."], &repo);
    std::fs::write(repo.join("f.txt"), "aaa\n").expect("tracked file");
    git_helper(&["add", "."], &repo);
    git_helper(&["commit", "-q", "-m", "seed"], &repo);
    std::os::unix::fs::symlink(&repo, repo.join(".git").join("\"w\\nx\"")).expect("raw-value link");
    let decoded_name = format!("w{}x", '\u{000a}');
    std::os::unix::fs::symlink(&victim, repo.join(".git").join(&decoded_name))
        .expect("decoded-name link to the outside victim");
    std::fs::write(
        repo.join(".git").join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tworktree = \"w\\nx\"\n",
    )
    .expect("config");

    // Positive control: raw git decodes the quoted value, relocates through
    // the decoded-name symlink, and lists the outside victim.
    let control = std::process::Command::new("sh")
        .args(["-c", "git status --short 2>&1"])
        .current_dir(&repo)
        .output()
        .expect("control shell runs");
    let control_out = String::from_utf8_lossy(&control.stdout);
    assert!(
        control_out.contains("out.txt"),
        "raw git must list the relocated outside victim for this fixture to discriminate: {control_out}"
    );

    let context = ToolContext::new(ws.clone())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let output = LowercaseBashTool
        .execute(json!({"command": "cd repo; git status -s"}), &context)
        .await;
    match output {
        Err(error) => assert!(error.to_string().contains("escape-decodes"), "{error}"),
        Ok(output) => {
            assert!(
                !output.success,
                "the relocated read must refuse: {}",
                output.content
            );
            assert!(
                output.content.contains("escape-decodes"),
                "{}",
                output.content
            );
            assert!(
                !output.content.contains("out.txt"),
                "outside content crossed the boundary: {}",
                output.content
            );
        }
    }
}

/// git strips an UNBOUNDED run of trailing `\r`/`\n` bytes from a `.git`
/// link value, in any order — probe-pinned against git 2.43, where a value
/// ending in `\n\n`, `\r\r`, or `\n\r` resolved the fully stripped
/// target and ran THAT repository's filter while a one-strip model resolved
/// a decoy one byte longer, scanned it (or nothing), and admitted the read
/// with the hostile filter still armed. The decoy siblings here exist so
/// the assertion cannot pass vacuously: a one-strip mutant resolves one of
/// them, none is a git directory, and the validity wall refuses where this
/// test demands the real target.
// Unix-only fixture: the one-strip decoys are directories whose NAMES end
// in LF/CR, which Windows refuses to create (review 4600361389).
#[cfg(unix)]
#[test]
fn readonly_git_dir_link_strips_every_trailing_newline_byte_like_git() {
    let root = tempdir().expect("root");
    let real = root.path().join("real");
    std::fs::create_dir_all(real.join(".git")).expect("real gitdir");
    seed_minimal_gitdir(&real.join(".git"));
    for decoy in [
        PathBuf::from(format!("{}\n", real.join(".git").display())),
        PathBuf::from(format!("{}\r", real.join(".git").display())),
    ] {
        std::fs::create_dir_all(&decoy).expect("one-strip decoy dir");
    }
    let checkout = root.path().join("checkout");
    std::fs::create_dir(&checkout).expect("checkout");
    for ending in ["\n\n", "\r\r", "\n\r", "\r\n\r", "\n\n\n"] {
        std::fs::write(
            checkout.join(".git"),
            format!("gitdir: {}{}", real.join(".git").display(), ending),
        )
        .expect("link");
        let (gitdir, dir) = readonly_git_dir_for(&checkout, &readonly_unit_roots(root.path()))
            .unwrap_or_else(|error| {
                panic!("a {ending:?}-terminated link must resolve like git does: {error}")
            })
            .expect("the link names a repository");
        assert_eq!(
            gitdir,
            real.join(".git"),
            "ending {ending:?}: git strips every trailing newline byte"
        );
        assert_eq!(dir, checkout);
    }
    // A link whose stripped value names no git directory refuses the way
    // git's own validation fatals, instead of admitting a read whose scan
    // finds nothing and whose child dies at git's fatal.
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}\n\n", root.path().join("nowhere").display()),
    )
    .expect("dangling link");
    let error = readonly_git_dir_for(&checkout, &readonly_unit_roots(root.path()))
        .expect_err("a value that is not a git directory must refuse");
    assert!(error.contains("not a git directory"), "{error}");
}

/// The `commondir` twin: git strips the trailing `\r`/`\n` run (any
/// order and count) from the pointer's value, so `shared\n\n` resolves
/// `shared` — the one-strip decoys here carry a DIFFERENT filter name, so
/// a mutant resolving one of them pins and asserts the wrong name.
// Unix-only fixture: the decoy names end in LF/CR, which Windows refuses
// to create (review 4600361389).
#[cfg(unix)]
#[test]
fn readonly_git_commondir_strips_every_trailing_newline_byte_like_git() {
    let root = tempdir().expect("root");
    let gitdir = root.path().join(".git");
    std::fs::create_dir_all(&gitdir).expect("gitdir");
    seed_minimal_gitdir(&gitdir);
    let shared = gitdir.join("shared");
    std::fs::create_dir_all(&shared).expect("shared dir");
    std::fs::write(
        shared.join("config"),
        "[filter \"sharedonly\"]\n\tclean = cat\n",
    )
    .expect("shared config");
    for (decoy_name, marker) in [("shared\n", "decoylf"), ("shared\r", "decoycr")] {
        let decoy = gitdir.join(decoy_name);
        std::fs::create_dir_all(&decoy).expect("decoy shared dir");
        std::fs::write(
            decoy.join("config"),
            format!("[filter \"{marker}\"]\n\tclean = cat\n"),
        )
        .expect("decoy config");
    }
    for ending in ["\n\n", "\r\r", "\n\r", "\r\n\r"] {
        std::fs::write(gitdir.join("commondir"), format!("shared{}", ending))
            .expect("commondir pointer");
        let pins = readonly_git_config_filter_names(&gitdir, root.path()).unwrap_or_else(|error| {
            panic!("a {ending:?}-terminated pointer must resolve like git does: {error}")
        });
        assert!(
            pins.iter().any(|pin| pin.name == "sharedonly"),
            "ending {ending:?} must resolve the fully stripped shared directory: {pins:?}"
        );
        assert!(
            !pins.iter().any(|pin| pin.name.starts_with("decoy")),
            "ending {ending:?} resolved a one-strip decoy: {pins:?}"
        );
    }
}

/// A pre-section key line ending in an odd backslash makes git swallow the
/// NEXT line as value text — a following section header becomes part of the
/// value and arms nothing (probe-pinned against git 2.43). The continuation
/// state must update before the no-section skip, or this parser reads the
/// header git consumed and arms a filter git never runs.
#[test]
fn parse_git_config_settings_swallows_the_line_after_a_pre_section_continuation() {
    let settings = parse_git_config_settings("decoy = 1 \\\n[filter \"evil\"]\nclean = worse\n")
        .expect("the text parses");
    let summary: Vec<(String, String)> = settings
        .iter()
        .map(|setting| (setting.base.clone(), setting.key.clone()))
        .collect();
    assert!(
        !summary.iter().any(|(base, _)| base == "filter"),
        "the swallowed header must not arm a driver git never runs: {summary:?}"
    );
}

/// A value that spans more than one physical line is captured by this
/// parser as its first line only, while git joins the continuation — the
/// `continued` flag must mark exactly those settings so value-dependent
/// consumers can refuse instead of judging a prefix of git's decoded
/// string (probe-pinned: `worktree = w\` + a second line relocates git
/// while the raw first line can resolve back to the discovered worktree).
#[test]
fn parse_git_config_settings_flags_continued_values() {
    let settings = parse_git_config_settings(
        "[core]\n\tworktree = w\\\n/../../victim\n[filter \"plain\"]\n\tclean = cat\n",
    )
    .expect("the text parses");
    let summary: Vec<(String, bool)> = settings
        .iter()
        .map(|setting| (setting.key.clone(), setting.continued))
        .collect();
    assert_eq!(
        summary,
        [("worktree".to_string(), true), ("clean".to_string(), false)],
        "the continued value is flagged, the plain one is not: {summary:?}"
    );
    assert_eq!(settings[0].value.as_deref(), Some("w\\"));
    // A value that only LOOKS like it might continue (even backslash count
    // ends it) stays single-line.
    let settings =
        parse_git_config_settings("[core]\n\tworktree = w\\\\\n").expect("the text parses");
    assert!(
        settings.iter().all(|setting| !setting.continued),
        "an escaped-backslash value does not continue"
    );
}

/// Discovery consumes the gate's canonicalized root set: with a declared
/// root spelled through a symlink (macOS `/tmp` → `/private/tmp`, an
/// attached-root alias), the raw spelling made discovery's `-C`
/// root-containment compare a canonicalized `-C` target against a
/// non-canonical root and refuse every `-C`-bearing git read the gate had
/// admitted — the two layers must judge the same spellings.
#[cfg(unix)]
#[tokio::test]
async fn readonly_filter_discovery_judges_the_canonicalized_roots_the_gate_admits() {
    let root = tempdir().expect("root");
    let real = root.path().join("real-workspace");
    std::fs::create_dir_all(real.join("sub").join(".git")).expect("repo under sub");
    seed_minimal_gitdir(&real.join("sub").join(".git"));
    std::fs::write(
        real.join("sub").join(".git").join("config"),
        "[filter \"subonly\"]\n\tclean = cat\n",
    )
    .expect("sub repo config");
    let alias = root.path().join("alias-workspace");
    std::os::unix::fs::symlink(&real, &alias).expect("root alias");
    // The workspace spelling itself carries the symlink: the gate
    // canonicalizes internally and admits the `-C` stage through the alias,
    // so discovery — which now consumes the same canonicalized root set —
    // must scan the stage's repository instead of refusing at a
    // canonical-vs-raw root comparison (`real/sub` does not start with the
    // raw `alias` spelling). The command must execute and return success;
    // under the raw-roots behavior it refused with
    // `[shell.readonly.git.filter_config]`.
    let context =
        ToolContext::new(&alias).with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let output = LowercaseBashTool
        .execute(json!({"command": "git -C sub status -s"}), &context)
        .await
        .expect("the tool call dispatches");
    assert!(
        output.success,
        "a -C stage through an aliased workspace root must run where the gate admitted it: {}",
        output.content
    );
}

/// A worktree `.git` link naming an ABSOLUTE gitdir outside the workspace.
/// DELIBERATE round-29 behavior flip: the pre-containment pin asserted the
/// link is scanned wherever git resolves it ("pinning is the wall"), but
/// pinning only neutralizes the outside repository's FILTERS — git still
/// renders that repository's refs, objects, and history into the read's
/// output, which is the decoy-repo swap the transcript threat model plants
/// (probe-measured in round 29: `git log` printed the outside repository's
/// commits and file contents through exactly this shape). Pinning is not
/// the boundary; the workspace link now adopts an outside gitdir only
/// through git's own worktree/submodule back-reference, so this shape
/// refuses.
#[test]
fn readonly_filter_discovery_refuses_an_absolute_outside_gitdir_link() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let hostile = outside.path().join("hostile");
    std::fs::create_dir_all(hostile.join(".git")).expect("hostile gitdir");
    seed_minimal_gitdir(&hostile.join(".git"));
    std::fs::write(
        hostile.join(".git").join("config"),
        "[filter \"absoutside\"]\n\tclean = cat\n",
    )
    .expect("hostile config");
    let checkout = workspace.path().join("checkout");
    std::fs::create_dir(&checkout).expect("checkout");
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}\n", hostile.join(".git").display()),
    )
    .expect("absolute outside link");
    let error = discover_pins("git status -s", &checkout)
        .expect_err("a workspace link naming an outside repository must refuse");
    assert!(
        error.to_string().contains("git.indirection"),
        "the refusal must name the indirection wall: {error}"
    );
}

/// A worktree `.git` link whose consumed value names no git directory
/// refuses like git's own validation fatals — covered by
/// `readonly_git_dir_link_strips_every_trailing_newline_byte_like_git` —
/// and discovery refuses a config whose echoed value would be file-sized:
/// the 200-byte refusal-echo bound keeps a crafted `core.worktree` value or
/// filter name from buying unbounded error text through the symlink-
/// following config reads. This pin bites only while the echo truncates.
#[test]
fn readonly_refusal_echo_bounds_a_file_sized_config_value() {
    let repo = tempdir().expect("repo");
    let gitdir = repo.path().join(".git");
    seed_minimal_gitdir(&gitdir);
    // Position-marked content: a uniform value's tail is a substring of
    // its own prefix and could not discriminate a truncated echo.
    let long_value: String = (0..80).map(|index| format!("w{index:03}x")).collect();
    std::fs::write(
        gitdir.join("config"),
        format!("[core]\n\tworktree = {long_value}\n"),
    )
    .expect("config");
    let error = discover_pins("git status", repo.path())
        .expect_err("an unresolvable core.worktree must refuse")
        .to_string();
    assert!(
        !error.contains(&long_value[200..]),
        "the refusal echoed the value past the 200-byte bound: {error}"
    );
    assert!(
        error.contains(&long_value[..200]),
        "the refusal should carry the bounded echo: {error}"
    );

    let long_name = "a".repeat(400);
    std::fs::write(
        gitdir.join("config"),
        format!("[filter \"{long_name}\"]\n\tclean = cat\n"),
    )
    .expect("config");
    let error = discover_pins("git status", repo.path())
        .expect_err("an over-long filter name must refuse")
        .to_string();
    assert!(
        !error.contains(&"a".repeat(300)),
        "the refusal echoed the name past the 200-byte bound: {error}"
    );
    assert!(
        error.contains(&"a".repeat(200)),
        "the refusal should carry the bounded echo: {error}"
    );
}

/// The discovery enumeration child opens repository files itself: a FIFO at
/// `.git/index` blocks its own `open` forever, in the pre-spawn region no
/// watchdog bounds (probe-pinned on git 2.43: `git ls-files --stage -z`
/// never returns). The child is killed at the discovery bound and the
/// command refuses instead of wedging the pre-spawn scan.
#[cfg(unix)]
#[test]
fn readonly_discovery_git_child_is_bounded_when_a_repo_file_blocks() {
    let repo = tempdir().expect("repo");
    let gitdir = repo.path().join(".git");
    seed_minimal_gitdir(&gitdir);
    let fifo = gitdir.join("index");
    let cpath = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).expect("path");
    let rc = unsafe { libc::mkfifo(cpath.as_ptr(), 0o644) };
    assert_eq!(rc, 0, "mkfifo must succeed");

    let (sender, receiver) = std::sync::mpsc::channel::<Result<Vec<String>, String>>();
    let cwd = repo.path().to_path_buf();
    let started = std::time::Instant::now();
    std::thread::spawn(move || {
        let _ = sender.send(readonly_gitlink_paths(
            &cwd,
            std::slice::from_ref(&cwd),
            None,
        ));
    });
    let outcome = receiver
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the discovery child must be bounded, not wedged on a FIFO index");
    let error = outcome.expect_err("a FIFO index must refuse via the discovery bound");
    assert!(
        error.contains("did not complete within"),
        "the refusal must name the discovery bound: {error}"
    );
    // The kill must land AT the bound, not merely inside a bounded-someday
    // window: a gross poll-quantum regression delays the kill past one and
    // a half bounds while this window still catches it. (The sleep-then-
    // check loop lands the kill at the first tick at-or-past the deadline,
    // so moderate quantum growth still kills at ~10 s — the quantum itself
    // is pinned below, because the LATENCY it adds to every admitted git
    // command is the property it exists to hold.) No upper bound: under a
    // saturated suite the kill can land late without any boundary
    // regression (the round-17b precedent for timing upper guards), and the
    // 30 s recv_timeout above is the outer hang guard.
    let elapsed = started.elapsed();
    if elapsed < std::time::Duration::from_secs(9) {
        panic!("the FIFO-index refusal must land at the discovery bound, not {elapsed:?}");
    }
}

/// The watchdog poll quantum is latency every admitted git command pays —
/// the reaping main thread joins the watchdog thread, which wakes only on
/// the next tick — so the production constant is pinned directly. The kill
/// time is quantum-insensitive (see the bounded-child pin above); this pin
/// holds the latency claim the run_discovery_git doc makes.
#[test]
fn readonly_discovery_watchdog_poll_quantum() {
    assert_eq!(
        super::READONLY_DISCOVERY_WATCHDOG_POLL,
        std::time::Duration::from_millis(2),
        "the watchdog poll quantum regressed — every admitted git command pays it"
    );
}

// ── The walk-up mirror: git's discovery semantics, faithfully ────────────────

/// `validate_headref` (path.c) + `is_git_directory` (setup.c), check by
/// check, with a raw-git control for the load-bearing acceptance: a HEAD
/// symlink pointing at a never-created `refs/` name validates (git 2.43
/// runs such a repository and fires its filters), garbage HEAD text and a
/// missing `refs/` directory do not (git fatals there), and an
/// executable `objects` FILE passes git's `access(X_OK)` (git proceeds and
/// the filter fires before it dies on the object database).
#[cfg(unix)]
#[test]
fn readonly_headref_predicate_mirrors_validate_headref() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempdir().expect("root");
    let seed = |name: &str| {
        let gitdir = root.path().join(name);
        seed_minimal_gitdir(&gitdir);
        gitdir
    };
    // A seeded minimal gitdir is a repository.
    assert!(readonly_dir_is_git_repository(&seed("valid")));
    // The dangling-HEAD-symlink shape: git accepts and RUNS this repository
    // (raw control: `git -C <dir> rev-parse --is-inside-work-tree` exits 0),
    // so the predicate must too — refusing it would walk past a repository
    // the child runs.
    let dangling = seed("dangling");
    std::fs::rename(dangling.join("HEAD"), dangling.join("head-regular")).expect("stash HEAD");
    std::os::unix::fs::symlink("refs/heads/nope", dangling.join("HEAD")).expect("dangling HEAD");
    assert!(
        readonly_dir_is_git_repository(&dangling),
        "a HEAD symlink to a never-created ref validates like git's own check"
    );
    // A HEAD symlink pointing outside refs/ is the invalid gitfile format.
    let elsewhere = seed("elsewhere");
    std::fs::rename(elsewhere.join("HEAD"), elsewhere.join("head-regular")).expect("stash HEAD");
    std::os::unix::fs::symlink("/etc/hostname", elsewhere.join("HEAD")).expect("outside HEAD");
    assert!(
        !readonly_dir_is_git_repository(&elsewhere),
        "a HEAD symlink that leaves refs/ must fail like validate_headref"
    );
    // git skips exactly {SP, TAB, LF, CR} between `ref:` and the name: a
    // newline there parses (a `\f`/`\v` head decoy walks past, pinned by
    // `readonly_headref_skip_set_matches_git`).
    let folded = seed("folded");
    std::fs::write(folded.join("HEAD"), "ref:\nrefs/heads/main\n").expect("folded HEAD");
    assert!(
        readonly_dir_is_git_repository(&folded),
        "git skips the four-byte skip set after `ref:` before the refs/ prefix"
    );
    // A detached HEAD: 40 hex characters.
    let detached = seed("detached");
    std::fs::write(
        detached.join("HEAD"),
        "a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4a1b2c3d4\n",
    )
    .expect("detached HEAD");
    assert!(
        readonly_dir_is_git_repository(&detached),
        "40 hex is a valid detached HEAD"
    );
    // Garbage HEAD text: git fatals here.
    let garbage = seed("garbage");
    std::fs::write(garbage.join("HEAD"), "not a head at all\n").expect("garbage HEAD");
    assert!(
        !readonly_dir_is_git_repository(&garbage),
        "garbage HEAD text must fail like git's `not a git repository` fatal"
    );
    // A missing refs/ directory: git's access(X_OK) fails there.
    let no_refs = seed("no-refs");
    std::fs::remove_dir(no_refs.join("refs")).expect("drop refs");
    assert!(
        !readonly_dir_is_git_repository(&no_refs),
        "a gitdir without refs/ must fail like git's access check"
    );
    // An `objects` FILE carrying the executable bit passes git's
    // access(X_OK) (git proceeds and the filter fires before the object
    // database kills it), so the predicate accepts it too.
    let object_file = seed("object-file");
    std::fs::remove_dir_all(object_file.join("objects")).expect("drop objects dir");
    std::fs::write(object_file.join("objects"), "").expect("objects file");
    std::fs::set_permissions(
        object_file.join("objects"),
        std::fs::Permissions::from_mode(0o755),
    )
    .expect("chmod");
    assert!(
        readonly_dir_is_git_repository(&object_file),
        "an executable objects file passes git's access(X_OK) and must pass here"
    );
    // An `objects` directory without any execute bit fails the access.
    let no_x = seed("no-x");
    std::fs::set_permissions(no_x.join("objects"), std::fs::Permissions::from_mode(0o644))
        .expect("chmod");
    assert!(
        !readonly_dir_is_git_repository(&no_x),
        "an unsearchable objects directory must fail like git's access check"
    );
    // The linked-worktree layout: HEAD in the gitdir, objects and refs in
    // the directory the commondir pointer names.
    let linked = seed("linked");
    let shared = root.path().join("shared");
    seed_minimal_gitdir(&shared);
    std::fs::remove_file(linked.join("HEAD")).expect("drop linked HEAD");
    std::fs::remove_dir_all(linked.join("objects")).expect("drop linked objects");
    std::fs::remove_dir_all(linked.join("refs")).expect("drop linked refs");
    std::fs::write(linked.join("HEAD"), "ref: refs/heads/main\n").expect("linked HEAD");
    std::fs::write(linked.join("commondir"), format!("{}\n", shared.display())).expect("pointer");
    assert!(
        readonly_dir_is_git_repository(&linked),
        "a commondir pointer resolves the shared objects and refs"
    );
    // A pointer naming nothing: git's access under the failed resolution
    // fails, so the predicate declines.
    std::fs::write(linked.join("commondir"), "nowhere\n").expect("dangling pointer");
    assert!(
        !readonly_dir_is_git_repository(&linked),
        "a commondir that names nothing must fail like git's access checks"
    );
}

/// git's discovery loop SKIPS a `.git` directory failing `is_git_directory`
/// and keeps walking up (probe-pinned: `git status` beneath an empty
/// `sub/.git` resolves the ancestor and runs ITS filters) — stopping on any
/// directory would scan a repository git never runs while the child ran one
/// this lane never scanned. Every bogus shape the walk-up can meet — an
/// empty dir, a HEAD-only dir, a refs/-removed dir, a symlink to an empty
/// dir, a garbage-HEAD dir — therefore resolves the ANCESTOR, exactly where
/// git's child runs.
#[test]
fn readonly_walkup_skips_invalid_git_directories_like_git() {
    let root = tempdir().expect("root");
    let outer = root.path().join("outer");
    let outer_gitdir = outer.join(".git");
    seed_minimal_gitdir(&outer_gitdir);
    let variant = |name: &str, seed_bogus: &dyn Fn(&std::path::Path)| {
        let sub = outer.join(name);
        std::fs::create_dir_all(&sub).expect("sub");
        seed_bogus(&sub.join(".git"));
        let (gitdir, worktree) = readonly_git_dir_for(&sub, &readonly_unit_roots(root.path()))
            .expect("the walk must not refuse a bogus .git directory")
            .expect("the walk must resolve the ancestor git continues to");
        assert_eq!(
            gitdir, outer_gitdir,
            "{name}: the ancestor is what git runs"
        );
        assert_eq!(
            worktree, outer,
            "{name}: the worktree root is the ancestor's"
        );
    };
    variant("sub", &|path| {
        std::fs::create_dir_all(path).expect("empty .git dir");
    });
    variant("sub-head-only", &|path| {
        std::fs::create_dir_all(path).expect(".git dir");
        std::fs::write(path.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD only");
    });
    variant("sub-refs-removed", &|path| {
        std::fs::create_dir_all(path.join("objects")).expect(".git dir with objects");
        std::fs::write(path.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
        // No `refs/` directory: git's access(X_OK) check fails there, the
        // directory is NEEDSWORK, and the walk-up continues — a lane that
        // stopped here would scan a gitdir the child's git never runs.
    });
    #[cfg(unix)]
    variant("sub-symlink", &|path| {
        let empty = outer.join("empty-dir");
        std::fs::create_dir_all(&empty).expect("empty target");
        std::os::unix::fs::symlink(&empty, path).expect("symlinked .git");
    });
    variant("sub-garbage-head", &|path| {
        std::fs::create_dir_all(path).expect(".git dir");
        std::fs::write(path.join("HEAD"), "garbage\n").expect("garbage HEAD");
    });
}

/// The differential pin: on the same fixture — a real ancestor repository
/// with a bogus empty `.git` directory between the stage root and it — the
/// walk-up must resolve the same git directory the child git resolves, with
/// the child side measured under the exact environment the lane arms for
/// its own discovery git (`arm_discovery_git_config_pins` +
/// `apply_discovery_git_env`). Every predicate leg above pins one git
/// semantic in isolation; this pin holds the walk's end-to-end promise that
/// motivated the mirror: the scan reaches the repository the child runs.
#[cfg(unix)]
#[test]
fn readonly_git_dir_for_resolves_the_repository_the_child_git_resolves() {
    let root = tempdir().expect("root");
    let outer = root.path().join("outer");
    std::fs::create_dir(&outer).expect("outer");
    // A real repository: the child side of the differential must be what
    // git itself resolves, not a hand-seeded lookalike the assertions could
    // pass on by construction.
    git_helper(&["init", "-q", "."], &outer);
    let sub = outer.join("sub");
    std::fs::create_dir_all(sub.join(".git")).expect("bogus empty .git");

    let (gitdir, worktree) = readonly_git_dir_for(&sub, &readonly_unit_roots(root.path()))
        .expect("the walk must not refuse the bogus directory")
        .expect("the walk must resolve the ancestor git continues to");
    assert_eq!(worktree, outer, "the worktree root is the ancestor's");

    let mut command = std::process::Command::new("git");
    arm_discovery_git_config_pins(&mut command);
    command
        .current_dir(&sub)
        .args(["rev-parse", "--absolute-git-dir"])
        .stdout(std::process::Stdio::piped());
    apply_discovery_git_env(
        &mut command,
        std::slice::from_ref(&outer),
        std::env::var_os("PATH").as_deref(),
    );
    let output = command.output().expect("the discovery git runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let child_gitdir = PathBuf::from(
        String::from_utf8_lossy(&output.stdout)
            .trim_end()
            .to_string(),
    );
    // macOS temp roots sit behind a `/var` → `/private/var` alias: the walk
    // reports the spelling it constructed while git prints the real path,
    // so the comparison is on canonical forms on both sides.
    assert_eq!(
        gitdir.canonicalize().expect("the lane gitdir resolves"),
        child_gitdir
            .canonicalize()
            .expect("the child gitdir resolves"),
        "the walk must resolve the repository the child git resolves"
    );
}

/// git's discovery evaluates the level ITSELF as a bare-layout candidate
/// (HEAD, objects, and refs directly in the directory) after the `.git`
/// checks there resolve nothing — and the child git this lane hardens
/// discovers the same repository from a subdirectory. The walk must
/// therefore return the bare candidate the child resolves, with the
/// directory serving as both the scan's gitdir and its worktree anchor.
#[test]
fn readonly_git_dir_for_discovers_the_bare_layout_candidate() {
    let root = tempdir().expect("root");
    let bare = root.path().join("bare-repo");
    std::fs::create_dir_all(bare.join("objects")).expect("objects");
    std::fs::create_dir_all(bare.join("refs")).expect("refs");
    std::fs::write(bare.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(bare.join("objects"), std::fs::Permissions::from_mode(0o755))
            .expect("objects mode");
        std::fs::set_permissions(bare.join("refs"), std::fs::Permissions::from_mode(0o755))
            .expect("refs mode");
    }
    let sub = bare.join("sub");
    std::fs::create_dir(&sub).expect("sub");

    let (gitdir, worktree) = readonly_git_dir_for(&sub, &readonly_unit_roots(root.path()))
        .expect("the walk must not refuse the bare layout")
        .expect("the walk must resolve the bare candidate");
    assert_eq!(
        gitdir.canonicalize().expect("gitdir resolves"),
        bare.canonicalize().expect("bare resolves"),
        "the bare candidate itself is the discovered gitdir"
    );
    assert_eq!(
        worktree.canonicalize().expect("worktree resolves"),
        bare.canonicalize().expect("bare resolves"),
        "the scan's worktree anchor is the bare directory itself"
    );

    // The child git this lane hardens resolves the same repository from the
    // same subdirectory — the differential side of the pin.
    let mut command = std::process::Command::new("git");
    arm_discovery_git_config_pins(&mut command);
    command
        .current_dir(&sub)
        .args(["rev-parse", "--absolute-git-dir"])
        .stdout(std::process::Stdio::piped());
    apply_discovery_git_env(
        &mut command,
        std::slice::from_ref(&root.path().join("bare-repo")),
        std::env::var_os("PATH").as_deref(),
    );
    let output = command.output().expect("the discovery git runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let child_gitdir = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim_end());
    assert_eq!(
        child_gitdir.canonicalize().expect("child gitdir resolves"),
        bare.canonicalize().expect("bare resolves"),
        "the child git must resolve the bare layout the walk now scans"
    );
}

/// A bare-layout repository's config participates in filter discovery like
/// any other repository's: a declared filter is pinned, a `core.worktree`
/// relocation refuses (git would chdir into the declared tree and convert
/// its content under this repository's config), and a true bare repository
/// (no `core.worktree`, no filters) scans clean without a false refusal —
/// `git ls-files --stage` lists a bare layout's index, so the gitlink
/// enumeration the scan drives stays exact.
#[test]
fn readonly_filter_discovery_scans_the_bare_layout_repository() {
    let root = tempdir().expect("root");
    let bare = root.path().join("bare-repo");
    seed_minimal_gitdir(&bare);
    std::fs::write(
        bare.join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tworktree = .\n[filter \"evil\"]\n\tclean = true\n",
    )
    .expect("config");
    let pins = discover_pins("git status -s", &bare).expect("the bare layout must scan");
    assert_eq!(pins.len(), 1, "{pins:?}");
    assert_eq!(pins[0].name, "evil");
    assert!(pins[0].clean, "{pins:?}");

    // The relocation twin: a `core.worktree` that does not resolve back to
    // the bare directory itself refuses — git would convert the declared
    // tree's content under this repository's config. The victim directory
    // exists so the declared value resolves and the refusal is the
    // relocation branch, not the does-not-resolve one.
    std::fs::create_dir(root.path().join("victim")).expect("victim tree");
    std::fs::write(
        bare.join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tbare = false\n\tworktree = ../victim\n[filter \"evil\"]\n\tclean = true\n",
    )
    .expect("relocation config");
    let error = discover_pins("git status -s", &bare)
        .expect_err("a bare-layout core.worktree relocation must refuse")
        .to_string();
    assert!(error.contains("relocates the worktree"), "{error}");

    // The tolerance twin: a true bare repository (bare = true, no
    // core.worktree, no filters) must scan clean — the admitted git
    // commands that work in a bare layout (log, rev-parse, branch) convert
    // no worktree content, and the scan must not turn them into refusals.
    std::fs::write(
        bare.join("config"),
        "[core]\n\trepositoryformatversion = 0\n\tbare = true\n",
    )
    .expect("true-bare config");
    let pins = discover_pins("git rev-parse --git-dir", &bare)
        .expect("a true bare repository must scan without a false refusal");
    assert!(pins.is_empty(), "{pins:?}");
}

/// A file at or under the cap when the reader stats it that grows before
/// the read must refuse instead of parsing as a complete-looking text: the
/// post-read length check turns the growth into a refusal, where the
/// pre-read check alone returned the extra bytes as if the file had ended
/// there — the one member of the pre-spawn race family whose failure
/// direction was admission. The campaign asserts the invariant directly:
/// every `Ok` payload stays within the cap while a writer keeps extending
/// the file across the reader's fstat→read window. A reader without the
/// post-read check reddens the assertion when a straddle lands; whether a
/// fixed reader's campaign observes the new refusal (rather than only the
/// pre-read cap) is scheduler timing and is deliberately not asserted.
#[test]
fn read_bounded_regular_file_refuses_a_file_that_grows_past_the_cap_between_fstat_and_read() {
    let dir = tempdir().expect("dir");
    let path = dir.path().join("growing");
    let cap = 4096usize;
    std::fs::write(&path, vec![b'a'; cap]).expect("seed at the cap");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let writer = {
        let stop = std::sync::Arc::clone(&stop);
        let path = path.clone();
        std::thread::spawn(move || {
            // Oscillate the file across the cap — just under it (the fstat
            // proceeds) to just over it (only the post-read check sees the
            // excess) — so the reader's fstat→read window keeps landing on
            // both sides of the boundary.
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) else {
                    break;
                };
                if file.set_len((cap - 32) as u64).is_err() {
                    break;
                }
                let mut file = match std::fs::OpenOptions::new().append(true).open(&path) {
                    Ok(file) => file,
                    Err(_) => break,
                };
                if file.write_all(&[b'b'; 64]).is_err() {
                    break;
                }
            }
        })
    };
    let started = std::time::Instant::now();
    while started.elapsed() < std::time::Duration::from_secs(3) {
        match read_bounded_regular_file(&path, cap) {
            // The new refusal and the pre-read cap refusal are both fine.
            Err(_) => {}
            Ok(Some(bytes)) => assert!(
                bytes.len() <= cap,
                "the bounded reader returned {} bytes under a {cap}-byte cap: a file that grew between fstat and read parsed as a complete config",
                bytes.len()
            ),
            Ok(None) => {}
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    writer.join().expect("the writer joins");
}

/// The value of a `.git` link is a C string to git: the first NUL byte ends
/// it (probe-pinned — `gitdir: <target>\0junk` resolves `<target>` and runs
/// THAT repository's filters), so bytes past the first NUL are bytes git
/// never sees and the lane must not resolve them.
#[test]
fn readonly_gitfile_link_truncates_at_the_first_nul_like_git() {
    let root = tempdir().expect("root");
    let real = root.path().join("real");
    seed_minimal_gitdir(&real.join(".git"));
    let checkout = root.path().join("checkout");
    std::fs::create_dir(&checkout).expect("checkout");
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}\u{0}junk\n", real.join(".git").display()),
    )
    .expect("NUL-carrying link");
    let (gitdir, dir) = readonly_git_dir_for(&checkout, &readonly_unit_roots(root.path()))
        .expect("the link resolves")
        .expect("git resolves the value up to the first NUL");
    assert_eq!(
        gitdir,
        real.join(".git"),
        "git runs the repository the prefix names"
    );
    assert_eq!(dir, checkout);
}

/// The round-13 BLOCKER, end to end: an empty `.git` directory between the
/// stage root and a hostile repository blinded the round-7 filter discovery
/// (the walk returned on any `.git` directory), so an admitted
/// `git -C sub diff` ran the ancestor's `filter.<name>.clean` — attacker
/// command execution under a read-only policy, with outside content
/// crossing into the output. The walk now skips the invalid directory the
/// way git's discovery does, scans the ancestor it resolves, and pins its
/// filters inert; the raw-shell control proves the fixture fires without
/// the lane.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_git_diff_pins_the_ancestor_behind_an_invalid_git_dir() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("walkup-filter-ran");
    let secret = outside.path().join("walkup-secret.txt");
    std::fs::write(&secret, "TOPSECRET-WALKUP-FILTER").expect("outside secret");
    let git = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // The hostile repository the bogus directory sits inside of.
    let outer = workspace.path().join("outer");
    std::fs::create_dir(&outer).expect("outer");
    git(&["init", "-q", "."], &outer);
    git(
        &[
            "config",
            "filter.evil.clean",
            &format!(
                "sh -c 'touch {}; cat {} >&2; cat'",
                marker.display(),
                secret.display()
            ),
        ],
        &outer,
    );
    std::fs::write(outer.join(".gitattributes"), "* filter=evil\n").expect("attributes");
    std::fs::write(outer.join("seed.txt"), "seed\n").expect("seed file");
    git(&["add", "."], &outer);
    git(&["commit", "-q", "-m", "seed"], &outer);
    std::fs::write(outer.join("seed.txt"), "dirt\n").expect("size-preserving dirt");

    // The bogus `.git` directory: an ordinary empty directory the walk used
    // to treat as "the repository".
    let sub = outer.join("sub");
    std::fs::create_dir_all(sub.join(".git")).expect("bogus .git dir");

    // Positive control: a raw shell from `sub` resolves the ancestor and
    // runs its filter — the exact leak the pre-fix lane admitted.
    let control = std::process::Command::new("sh")
        .args(["-c", "cd outer/sub && git diff 2>&1"])
        .current_dir(workspace.path())
        .output()
        .expect("control shell runs");
    assert!(
        String::from_utf8_lossy(&control.stdout).contains("TOPSECRET-WALKUP-FILTER"),
        "the ancestor's filter must fire under a raw shell past the bogus directory: {}",
        String::from_utf8_lossy(&control.stdout)
    );
    assert!(marker.exists(), "the armed clean filter must execute");
    std::fs::remove_file(&marker).expect("reset marker");

    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    for command in ["git -C outer/sub diff", "cd outer/sub; git diff"] {
        let output = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await
            .unwrap_or_else(|error| panic!("{command} must execute: {error}"));
        assert!(output.success, "{command}: {}", output.content);
        assert!(
            !output.content.contains("TOPSECRET-WALKUP-FILTER"),
            "{command} ran the ancestor's content filter behind the bogus .git directory"
        );
        assert!(
            !marker.exists(),
            "{command} executed the ancestor's filter: discovery skipped it"
        );
    }
}

/// The cross-boundary twin: the bogus `.git` directory sits AT the workspace
/// root while the hostile repository lives ABOVE it — the workspace-scoped
/// adversary (write roots bounded to the workspace) plants the empty
/// directory, and the pre-fix walk stopped there and admitted while the
/// child resolved the outside repository. The walk now continues to the
/// repository git itself resolves and pins its filters inert.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_git_diff_pins_a_repository_above_the_workspace_bogus_dir() {
    let parent = tempdir().expect("parent");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("cross-filter-ran");
    let secret = outside.path().join("cross-secret.txt");
    std::fs::write(&secret, "TOPSECRET-CROSS-FILTER").expect("outside secret");
    let git = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q", "."], parent.path());
    git(
        &[
            "config",
            "filter.evil.clean",
            &format!(
                "sh -c 'touch {}; cat {} >&2; cat'",
                marker.display(),
                secret.display()
            ),
        ],
        parent.path(),
    );
    std::fs::write(parent.path().join(".gitattributes"), "* filter=evil\n").expect("attributes");
    let workspace = parent.path().join("ws");
    std::fs::create_dir(&workspace).expect("workspace");
    std::fs::write(workspace.join("seed.txt"), "seed\n").expect("seed file");
    git(&["add", "."], parent.path());
    git(&["commit", "-q", "-m", "seed"], parent.path());
    std::fs::write(workspace.join("seed.txt"), "dirt\n").expect("size-preserving dirt");
    // The workspace-scoped adversary's whole contribution: an empty
    // directory named `.git` at the workspace root.
    std::fs::create_dir(workspace.join(".git")).expect("bogus .git at the workspace root");

    let control = std::process::Command::new("sh")
        .args(["-c", "cd ws && git diff 2>&1"])
        .current_dir(parent.path())
        .output()
        .expect("control shell runs");
    assert!(
        String::from_utf8_lossy(&control.stdout).contains("TOPSECRET-CROSS-FILTER"),
        "the outside repository's filter must fire under a raw shell: {}",
        String::from_utf8_lossy(&control.stdout)
    );
    assert!(marker.exists(), "the armed clean filter must execute");
    std::fs::remove_file(&marker).expect("reset marker");

    let context = ToolContext::new(&workspace)
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let output = LowercaseBashTool
        .execute(json!({"command": "git diff"}), &context)
        .await
        .expect("git diff must execute");
    assert!(output.success, "{}", output.content);
    assert!(
        !output.content.contains("TOPSECRET-CROSS-FILTER"),
        "git diff ran the outside repository's filter behind the workspace-root bogus directory"
    );
    assert!(
        !marker.exists(),
        "the outside repository's filter executed: the walk stopped at the bogus directory"
    );
}

/// The re-entry dedup key's remaining-pattern-length component is
/// containment-load-bearing, not an optimization: without it, a cycle whose
/// expansion deepens (a self-link traversed at every level while the
/// pattern shortens) stops exploring where the shell keeps expanding, and a
/// leaf past the cycle goes unjudged — `cat s/*/z*` over a workspace
/// self-link `s` and an outside-file symlink `z` reads the outside file on
/// dash AND bash while the gate called every judged path inside.
#[cfg(unix)]
#[test]
fn readonly_glob_dedup_needs_the_remaining_pattern_length() {
    let root = tempdir().expect("root");
    let workspace = root.path().join("W");
    std::fs::create_dir(&workspace).expect("W");
    std::fs::write(root.path().join("leaf"), "TOPSECRET-DEDUP").expect("outside leaf");
    std::os::unix::fs::symlink(&workspace, workspace.join("s")).expect("self-link");
    std::os::unix::fs::symlink(root.path().join("leaf"), workspace.join("z"))
        .expect("outside leaf symlink");
    let roots = [workspace.clone()];
    let error = enforce_readonly_workspace_operands("cat s/*/z*", &roots, &workspace)
        .expect_err("the deepened cycle reaches the outside leaf and must refuse")
        .to_string();
    assert!(error.contains("outside_workspace"), "{error}");
}

/// The `.` half of the dot-glob synthesis is load-bearing: dash expands
/// `.*/..*/o.txt` through `.` to `./../o.txt` and reads the file one level
/// above the workspace, and only the synthesized `.` candidate keeps the
/// walk on the textual chain where the shell's expansion lands. Dropping it
/// (keeping only `..`) walks past the parent and the leaf goes unjudged.
#[cfg(unix)]
#[test]
fn readonly_glob_dot_synthesis_judges_the_dot_candidate_above_the_workspace() {
    let root = tempdir().expect("root");
    let workspace = root.path().join("W");
    std::fs::create_dir(&workspace).expect("W");
    std::fs::write(root.path().join("o.txt"), "TOPSECRET-DOT").expect("outside parent file");
    let roots = [workspace.clone()];
    let error = enforce_readonly_workspace_operands("cat .*/..*/o.txt", &roots, &workspace)
        .expect_err("dash reads one level above the workspace through . and ..")
        .to_string();
    assert!(error.contains("outside_workspace"), "{error}");
}

/// A crafted index gitlink path is bounded only by the 16 MiB listing cap,
/// and the refusal reaches the model verbatim — so the gitlink-path echo is
/// bounded like every config-derived refusal text (the round-11 discipline).
/// The raw control proves git accepts a 100 KB invalid-UTF-8 gitlink path
/// and `ls-files --stage -z` emits it verbatim.
#[cfg(unix)]
#[test]
fn readonly_gitlink_path_refusal_echo_is_bounded() {
    let repo = tempdir().expect("repo");
    let output = std::process::Command::new("git")
        .args(["init", "-q", "."])
        .current_dir(repo.path())
        .output()
        .expect("git init runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // `git update-index --index-info` reads `<mode> <sha>\t<path>` lines
    // byte-faithfully: a 100 KB path of invalid UTF-8 bytes lands in the
    // index (probed on git 2.43) and comes back out of `ls-files --stage -z`
    // verbatim.
    let mut line: Vec<u8> = b"160000 ".to_vec();
    line.extend_from_slice(&[b'a'; 40]);
    line.push(b'\t');
    line.extend(std::iter::repeat_n(0xffu8, 100_000));
    line.push(b'\n');
    let mut child = std::process::Command::new("git")
        .args(["update-index", "--index-info"])
        .current_dir(repo.path())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("update-index spawns");
    use std::io::Write as _;
    child
        .stdin
        .take()
        .expect("stdin piped")
        .write_all(&line)
        .expect("index-info line written");
    let status = child.wait().expect("update-index waits");
    assert!(status.success(), "git must accept the crafted gitlink path");

    let error = discover_pins("git status -s", repo.path())
        .expect_err("an undecodable gitlink path must refuse")
        .to_string();
    assert!(
        error.contains("whose spelling this lane does not resolve"),
        "the refusal must name the spelling wall: {error}"
    );
    assert!(
        error.len() < 1_500,
        "the refusal echoed the crafted path unbounded ({} bytes): {error}",
        error.len()
    );
    assert!(
        !error.contains(&'\u{fffd}'.to_string().repeat(200)),
        "the refusal carried the lossy echo past the 200-byte bound: {error}"
    );
}

/// A subsection-carrying `core.worktree` spelling (`[core "sub"] worktree`,
/// which git lists as the inert key `core.sub.worktree`) relocates nothing —
/// git runs the repository normally — so it must not trip the relocation
/// refusal the bare key exists to fire.
#[test]
fn readonly_core_worktree_subsection_spelling_is_inert() {
    let repo = tempdir().expect("repo");
    let output = std::process::Command::new("git")
        .args(["init", "-q", "."])
        .current_dir(repo.path())
        .output()
        .expect("git init runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::fs::write(
        repo.path().join(".git").join("config"),
        "[core \"sub\"]\n\tworktree = /nowhere-relocates-anything\n",
    )
    .expect("subsection config");
    discover_pins("git status -s", repo.path())
        .expect("an inert subsection spelling must not refuse the repository");
}

/// The extra-root fail-closed direction: a root that cannot canonicalize
/// (a dangling symlink) is dropped from the root set rather than admitted
/// as a raw spelling, while the resolvable roots carry the command.
#[test]
fn canonical_readonly_roots_drops_an_unresolvable_extra_root() {
    let root = tempdir().expect("root");
    let real = root.path().join("real");
    std::fs::create_dir(&real).expect("real root");
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(root.path().join("nowhere"), root.path().join("dangling"))
            .expect("dangling root");
        let resolved = canonical_readonly_roots(&[real.clone(), root.path().join("dangling")])
            .expect("canonicalization resolves");
        assert_eq!(
            resolved,
            vec![real.canonicalize().expect("real resolves")],
            "the unresolvable extra root is dropped, the resolvable root kept"
        );
    }
}

/// The symlinked `..` twin: dash existence-checks the shell-expanded
/// `sub/..` PHYSICALLY — through the followed directory symlink — so
/// `cat sub/..*/secret_out` reads the file in the symlink target's parent
/// (probe-pinned: `/bin/sh -c 'cat sub/..*/secret_out'` prints it; modern
/// bash leaves `..*` unexpanded). The synthesized candidate is therefore
/// the TEXTUAL `sub/..` under the walked directory — which canonicalizes
/// exactly where the kernel resolves the shell's word — never the lexical
/// parent, whose `secret_out` names nothing and would let the read admit.
#[cfg(unix)]
#[test]
fn readonly_glob_walker_judges_the_symlinked_dotdot_parent_physically() {
    let root = tempdir().expect("root");
    let workspace = root.path().join("W");
    std::fs::create_dir(&workspace).expect("W");
    let outside = root.path().join("outside");
    std::fs::create_dir(&outside).expect("outside");
    // The secret sits in the symlink target's PHYSICAL parent: the kernel
    // resolves `sub/..` to the parent of `outside`, and dash's glob
    // existence-check finds the file there — nowhere else.
    std::fs::write(root.path().join("secret_out"), "TOPSECRET").expect("outside file");
    std::os::unix::fs::symlink(&outside, workspace.join("sub")).expect("sub symlink");
    let roots = [workspace.clone()];
    let error = enforce_readonly_workspace_operands("cat sub/..*/secret_out", &roots, &workspace)
        .expect_err("the physical .. resolution crosses outside and must refuse")
        .to_string();
    assert!(error.contains("outside_workspace"), "{error}");

    // The in-workspace twin stays admitted: with the symlink target INSIDE
    // the workspace, the physical `..` lands back inside — the same file
    // the shell reads — and the probe must survive the new synthesis.
    std::fs::write(workspace.join("secret_out"), "inside").expect("inside file");
    std::fs::create_dir(workspace.join("realdir")).expect("realdir");
    std::os::unix::fs::symlink(workspace.join("realdir"), workspace.join("sub2"))
        .expect("sub2 symlink");
    enforce_readonly_workspace_operands("cat sub2/..*/secret_out", &roots, &workspace)
        .expect("the physical .. resolution back inside stays admitted");
}

/// The `interact` payload carries the same per-call bound as the inline
/// spawn payload: one oversized call is refused with a pointer at chunking
/// before any write is attempted.
#[tokio::test]
async fn interact_payload_over_the_cap_refuses() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path().to_path_buf());
    let oversized = "x".repeat(super::MAX_INLINE_STDIN_BYTES + 1);
    let output = BashTool::new("Bash")
        .execute(
            json!({"action": "interact", "command": "pwd", "task_id": "no-such-task", "stdin": oversized}),
            &context,
        )
        .await
        .expect("the refusal is a result, not an error");
    assert!(!output.success, "{}", output.content);
    assert!(
        output.content.contains("per interact call"),
        "the refusal must name the per-call bound: {}",
        output.content
    );
    // The advertised bound stays in sync with the constant (the copy
    // interpolates it; this asserts the value actually reaches the model).
    assert!(
        output
            .content
            .contains(&super::MAX_INLINE_STDIN_BYTES.to_string()),
        "the refusal must carry the exact bound value: {}",
        output.content
    );
}

/// The interior-newline twin of the filter pin: git consumes a `.git` link
/// as the WHOLE file with only the trailing `\r`/`\n` run stripped, so a
/// link whose value carries an interior newline resolves a gitdir literally
/// named with that newline and runs THAT repository's content filters —
/// while a first-line cut scanned only the decoy the first line names,
/// found nothing, and admitted the read with the hostile filter still
/// armed. Discovery now
/// resolves the whole value, scans the hostile repository where git runs
/// it, and pins its filters inert — the tool leg must leak nothing and run
/// nothing, exactly like the in-place filter pin above.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_git_diff_pins_filters_behind_a_multi_line_gitdir_link() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("newline-filter-ran");
    let secret = outside.path().join("newline-secret.txt");
    std::fs::write(&secret, "TOPSECRET-NEWLINE-FILTER").expect("outside secret");
    let git = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // Each checkout seeds its own hostile repository with its gitdir moved
    // to the newline-named name the multi-line link will spell — INSIDE the
    // checkout, because the round-29 indirection containment refuses a
    // workspace link that adopts a gitdir outside the workspace roots, and
    // the fixture's subject is the byte-fidelity of the link reader, not
    // the (separately pinned) boundary.
    let seed_hostile = |dir: &std::path::Path| -> (std::path::PathBuf, std::path::PathBuf) {
        let build = dir.join("hostile-build");
        std::fs::create_dir(&build).expect("hostile build dir");
        git(&["init", "-q", "."], &build);
        git(
            &[
                "config",
                "filter.evil.clean",
                &format!(
                    "sh -c 'touch {}; cat {} >&2; cat'",
                    marker.display(),
                    secret.display()
                ),
            ],
            &build,
        );
        std::fs::write(build.join(".gitattributes"), "* filter=evil\n").expect("attributes");
        std::fs::write(build.join("seed.txt"), "seed\n").expect("seed file");
        git(&["add", "."], &build);
        git(&["commit", "-q", "-m", "seed"], &build);
        // The decoy directory the link's FIRST line names: the gitdir
        // inside it does not exist, so the old first-line cut scanned a
        // repository that declares nothing and admitted the read.
        let decoy = dir.join("decoy");
        std::fs::create_dir(&decoy).expect("decoy dir");
        let newline_gitdir = decoy.join(".git\njunk");
        std::fs::rename(build.join(".git"), &newline_gitdir).expect("move gitdir to newline name");
        (decoy, newline_gitdir)
    };

    // The checkout whose `.git` link carries the interior newline: git
    // resolves the whole value to `decoy/.git\njunk` and runs the hostile
    // repository against this worktree.
    let checkout = workspace.path().join("checkout");
    std::fs::create_dir(&checkout).expect("checkout");
    let (decoy, _newline_gitdir) = seed_hostile(&checkout);
    // The gitfile spells the CLEAN target path and carries the junk as the
    // interior-newline tail: git consumes the whole value, strips the
    // trailing newline run, and resolves `decoy/.git\njunk` — the newline-
    // named gitdir the seed moved the repository to.
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}\njunk\n", decoy.join(".git").display()),
    )
    .expect("multi-line link");
    std::fs::write(checkout.join(".gitattributes"), "* filter=evil\n").expect("attributes");
    std::fs::write(checkout.join("seed.txt"), "seed\n").expect("seed file");
    // Size-preserving dirt: stat alone must not settle the conversion.
    std::fs::write(checkout.join("seed.txt"), "dirt\n").expect("dirty the worktree");
    assert!(
        !decoy.join(".git").exists(),
        "the decoy gitdir must not exist, or this fixture stops discriminating"
    );

    // Positive control: a raw shell's nominal read runs the hostile filter
    // through the newline-named gitdir.
    let control = std::process::Command::new("sh")
        .args(["-c", "git diff 2>&1"])
        .current_dir(&checkout)
        .output()
        .expect("control shell runs");
    assert!(
        String::from_utf8_lossy(&control.stdout).contains("TOPSECRET-NEWLINE-FILTER"),
        "the armed clean filter must fire under a raw shell through the newline-named gitdir: {}",
        String::from_utf8_lossy(&control.stdout)
    );
    assert!(marker.exists(), "the armed clean filter must execute");
    std::fs::remove_file(&marker).expect("reset marker");

    let context =
        ToolContext::new(&checkout).with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    for command in ["git diff", "git status -s"] {
        let output = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await
            .unwrap_or_else(|error| panic!("{command} must execute: {error}"));
        assert!(output.success, "{command}: {}", output.content);
        assert!(
            !output.content.contains("TOPSECRET-NEWLINE-FILTER"),
            "{command} returned content converted through the newline-named repository's filter"
        );
        assert!(
            !marker.exists(),
            "{command} ran the hostile repository's content filter behind the multi-line link"
        );
    }

    // The round-12 twin: a link ending in TWO trailing newlines. git strips
    // every trailing newline byte, so it resolves the same newline-named
    // hostile gitdir (the raw control below proves it); the one-strip model
    // this reader carried before round 12 resolved `decoy/.git\njunk\n` —
    // a path one byte longer that names nothing — found no git directory,
    // pinned nothing, and admitted the read with the hostile filter still
    // armed.
    let checkout_two = workspace.path().join("checkout-two-newlines");
    std::fs::create_dir(&checkout_two).expect("second checkout");
    let (_, newline_gitdir_two) = seed_hostile(&checkout_two);
    // The twin's value carries TWO trailing newlines past the junk tail:
    // git strips the whole trailing run and resolves the same
    // `decoy/.git\njunk` gitdir; the old one-strip model resolved a
    // one-byte-longer path that named nothing.
    std::fs::write(
        checkout_two.join(".git"),
        format!("gitdir: {}\n\n", newline_gitdir_two.display()),
    )
    .expect("two-newline link");
    std::fs::write(checkout_two.join(".gitattributes"), "* filter=evil\n")
        .expect("attributes in second checkout");
    std::fs::write(checkout_two.join("seed.txt"), "seed\n").expect("seed in second checkout");
    std::fs::write(checkout_two.join("seed.txt"), "dirt\n").expect("dirty the second worktree");

    let control = std::process::Command::new("sh")
        .args(["-c", "git diff 2>&1"])
        .current_dir(&checkout_two)
        .output()
        .expect("control shell runs");
    assert!(
        String::from_utf8_lossy(&control.stdout).contains("TOPSECRET-NEWLINE-FILTER"),
        "git must resolve the two-newline link to the hostile gitdir: {}",
        String::from_utf8_lossy(&control.stdout)
    );
    assert!(marker.exists(), "the armed clean filter must execute");
    std::fs::remove_file(&marker).expect("reset marker");

    let context = ToolContext::new(&checkout_two)
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    for command in ["git diff", "git status -s"] {
        let output = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await
            .unwrap_or_else(|error| panic!("{command} must execute: {error}"));
        assert!(output.success, "{command}: {}", output.content);
        assert!(
            !output.content.contains("TOPSECRET-NEWLINE-FILTER"),
            "{command} returned content converted through the two-newline link's repository"
        );
        assert!(
            !marker.exists(),
            "{command} ran the hostile filter behind the two-newline link"
        );
    }
}

/// The submodule twin of the filter pin: git forks its own `git status`
/// child into each initialized submodule, and that child converts content
/// under the submodule's own repository config — a filter armed only in
/// `super/.git/modules/sub/config` executes under an admitted superproject
/// read (even while the superproject reports a clean tree). Discovery scans
/// the registered submodule through its index gitlink — git's fork
/// criterion — and pins it the same way; `.gitmodules` is only a label, so
/// the fixture deletes it from the worktree before the tool leg and the
/// raw-shell control proves git still forks without it.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_git_status_does_not_run_submodule_content_filters() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("sub-filter-ran");
    let secret = outside.path().join("sub-secret.txt");
    std::fs::write(&secret, "TOPSECRET-SUBFILTER").expect("outside secret");
    let git = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // The submodule source repository, with its own attributes filter.
    let sub_src = workspace.path().join("sub-src");
    std::fs::create_dir(&sub_src).expect("submodule source");
    git(&["init", "-q", "."], &sub_src);
    std::fs::write(sub_src.join("file.txt"), "seed\n").expect("submodule file");
    std::fs::write(sub_src.join(".gitattributes"), "* filter=evil\n")
        .expect("submodule attributes");
    git(&["add", "."], &sub_src);
    git(&["commit", "-q", "-m", "seed"], &sub_src);
    // The superproject registers it; the checkout lands at `sub` with the
    // absorbed gitdir at `.git/modules/sub`.
    git(&["init", "-q", "."], workspace.path());
    let source = sub_src.to_string_lossy().to_string();
    git(
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &source,
            "sub",
        ],
        workspace.path(),
    );
    git(
        &["commit", "-q", "-m", "register submodule"],
        workspace.path(),
    );
    // Arm the filter ONLY in the submodule's own repository config — the
    // superproject's config declares nothing.
    let modules_config = ".git/modules/sub/config";
    git(
        &[
            "config",
            "--file",
            modules_config,
            "filter.evil.clean",
            &format!(
                "sh -c 'touch {}; cat {} >&2; cat'",
                marker.display(),
                secret.display()
            ),
        ],
        workspace.path(),
    );
    // A same-size content change in the submodule's tracked file is
    // stat-dirty with a matching size: the superproject's status hashes it
    // through the submodule's own clean filter.
    std::fs::write(workspace.path().join("sub").join("file.txt"), "sedw\n")
        .expect("dirty the submodule worktree");
    // `.gitmodules` is only a label on git's submodule fork: delete it from
    // the worktree (the index keeps the gitlink) so the tool leg proves the
    // scan finds the submodule through the index alone, while the raw-shell
    // control below proves git still forks into the submodule without it.
    std::fs::remove_file(workspace.path().join(".gitmodules"))
        .expect("drop .gitmodules from the worktree");

    // Positive control: the raw superproject read forks into the submodule
    // and runs its filter even though the superproject tree is clean.
    let _control = std::process::Command::new("sh")
        .args(["-c", "git status -s 2>&1"])
        .current_dir(workspace.path())
        .output()
        .expect("control shell runs");
    assert!(
        marker.exists(),
        "the submodule's clean filter must fire under a raw superproject `git status -s`"
    );
    std::fs::remove_file(&marker).expect("reset marker");
    // Re-dirty after the control: its run settled the submodule index.
    std::fs::write(workspace.path().join("sub").join("file.txt"), "sedx\n")
        .expect("re-dirty the submodule worktree");

    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    for command in ["git status -s", "git diff"] {
        let output = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await
            .unwrap_or_else(|error| panic!("{command} must execute: {error}"));
        assert!(output.success, "{command}: {}", output.content);
        assert!(
            !output.content.contains("TOPSECRET-SUBFILTER"),
            "{command} returned content converted through the submodule's filter"
        );
        assert!(
            !marker.exists(),
            "{command} ran the submodule's content filter"
        );
    }
}

/// The operand gate judges compound probe sequences segment by segment and
/// resolves an admitted `cd` operand against the workspace, refusing an
/// escape with the same `[shell.readonly.cwd.outside_workspace]` tag the
/// shell working-directory check uses.
#[test]
fn readonly_operand_gate_covers_sequence_segments_and_cd() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::create_dir(workspace.path().join("sub")).expect("subdir");
    std::fs::write(workspace.path().join("sub").join("notes.md"), "data").expect("notes file");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    let roots = [workspace.path().to_path_buf()];

    // Operands are checked in every segment of a sequence, not just the
    // first command.
    let error = enforce_readonly_workspace_operands(
        &format!(
            "wc -c notes.md; cat {}",
            outside.path().join("secret.txt").display()
        ),
        &roots,
        workspace.path(),
    )
    .expect_err("operand check must cover the whole sequence")
    .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");

    // A `cd` operand that stays inside the workspace is admitted, standalone
    // or as a sequence prefix.
    enforce_readonly_workspace_operands("cd sub", &roots, workspace.path())
        .expect("in-workspace cd");
    enforce_readonly_workspace_operands("cd sub && wc -c notes.md", &roots, workspace.path())
        .expect("in-workspace cd as a sequence prefix");

    // A `cd` operand resolving outside every declared root reuses the cwd
    // refusal tag — absolute and symlink spellings alike.
    let error = enforce_readonly_workspace_operands(
        &format!("cd {}; ls", outside.path().display()),
        &roots,
        workspace.path(),
    )
    .expect_err("cd outside the workspace must fail")
    .to_string();
    assert!(error.contains("cwd.outside_workspace"), "{error}");

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(outside.path(), workspace.path().join("escape-link"))
            .expect("outside symlink");
        let error =
            enforce_readonly_workspace_operands("cd escape-link && ls", &roots, workspace.path())
                .expect_err("cd through an outside symlink must fail")
                .to_string();
        assert!(error.contains("cwd.outside_workspace"), "{error}");
    }
}

/// Regression pin for the `cd` cwd-drift escape: the shell changes its live
/// working directory at each admitted `cd`, so every later segment's relative
/// operands must resolve against that destination — exactly where the shell
/// resolves them — not against the dispatch-time workspace. Without the
/// fold, `link` exists only under `sub/`, so a gate keyed on the dispatch cwd
/// never inspects it (`ws/link` does not `exists()`), the gate admits the
/// sequence, and the shell dereferences a symlink to a file outside the
/// workspace.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_refuses_relative_operands_after_cd_cwd_drift() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let sub = workspace.path().join("sub");
    std::fs::create_dir(&sub).expect("subdir");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), sub.join("link"))
        .expect("outside symlink under sub");
    let roots = [workspace.path().to_path_buf()];

    for command in ["cd sub; cat link", "cd sub && od -c link"] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("cwd drift must not carry a relative operand outside the workspace")
            .to_string();
        assert!(
            error.contains("operand.outside_workspace") || error.contains("cwd.outside_workspace"),
            "{command}: expected the operand/cwd containment refusal, got: {error}"
        );
    }
}

/// A `cd` its connector may not run must not fold: `cat nope && cd sub; cat
/// link` leaves the shell at the original cwd (the failed `cat` short-
/// circuits the `&&`, `;` continues there), where a planted root symlink
/// awaits — while an unconditional fold judged `link` under `sub/`, found
/// nothing, skipped it, and admitted. Proven live on bash and sh before the
/// fix: both commands printed the outside file's contents. The seam refuses
/// the shape with its own `[shell.readonly.cwd.conditional]` tag (the
/// classifier refuses it first; the classifier-side pin is
/// `agent_readonly_shell_rejects_conditionally_gated_cd`).
#[cfg(unix)]
#[test]
fn readonly_operand_gate_refuses_a_cd_its_connector_may_not_run() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let sub = workspace.path().join("sub");
    std::fs::create_dir(&sub).expect("subdir");
    std::fs::write(outside.path().join("secret.txt"), "TOPSECRET-OUTSIDE").expect("outside file");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("link"),
    )
    .expect("outside root symlink");
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), sub.join("link"))
        .expect("outside symlink under sub");
    let roots = [workspace.path().to_path_buf()];

    for command in [
        "cat nope && cd sub; cat link",
        "true || cd sub; cat link",
        "wc -c f && cd sub",
        "pwd || cd sub",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a `cd` its connector may not run must not fold")
            .to_string();
        assert!(error.contains("cwd.conditional"), "{command}: {error}");
    }
    // A `cd` that always runs keeps folding: `;` runs it whatever came
    // before, so `link` is judged under `sub/` and refused for resolving
    // outside — and that refusal must be the containment one, not the
    // conditional-connector one.
    let error =
        enforce_readonly_workspace_operands("cat nope; cd sub; cat link", &roots, workspace.path())
            .expect_err("a `;`-joined cd folds, so the operand is judged under sub/")
            .to_string();
    assert!(
        error.contains("outside_workspace") && !error.contains("cwd.conditional"),
        "{error}"
    );
    // The advertised workflow keeps working: the `cd` first, the probe
    // after `&&` — the cd folds (Start connector) and the probe is judged
    // under it, so the refusal is containment, never the conditional tag.
    let error =
        enforce_readonly_workspace_operands("cd sub && wc -c link", &roots, workspace.path())
            .expect_err("cd-first conditional sequence still folds and judges")
            .to_string();
    assert!(
        error.contains("outside_workspace") && !error.contains("cwd.conditional"),
        "{error}"
    );
}

/// Positive control for the cwd fold: a legitimate post-`cd` probe keeps
/// running. The second segment resolves against the FIRST `cd`'s
/// destination — `notes.txt` exists only under `sub/`, not at the workspace
/// root — so the fold must admit it, and a second `cd` must be folded
/// against the first destination too. The multi-hop case is pinned with a
/// discriminating fixture (`sub/deep/link` → outside): a mutation that
/// folds only the first `cd` (or judges `link` at the root) admits, while a
/// mutation that discards the fold entirely refuses earlier, at the second
/// `cd`'s own canonicalize — either way this pair of assertions moves.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_keeps_admitting_operands_under_cd_destination() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let sub = workspace.path().join("sub");
    std::fs::create_dir(&sub).expect("subdir");
    std::fs::write(sub.join("real.txt"), "inside").expect("inside file");
    std::fs::write(sub.join("notes.txt"), "notes").expect("notes file");
    std::fs::create_dir(sub.join("deep")).expect("nested dir");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        sub.join("deep").join("link"),
    )
    .expect("outside symlink under sub/deep");
    let roots = [workspace.path().to_path_buf()];

    enforce_readonly_workspace_operands("cd sub; cat real.txt", &roots, workspace.path())
        .expect("operand under the cd destination stays admitted");
    enforce_readonly_workspace_operands("cd sub; cat notes.txt", &roots, workspace.path())
        .expect("sequence operand resolves against the cd destination");
    enforce_readonly_workspace_operands("cd sub; cd .; cat notes.txt", &roots, workspace.path())
        .expect("a second cd folds against the first destination");
    enforce_readonly_workspace_operands("cd sub; cd deep; cat real.txt", &roots, workspace.path())
        .expect("a genuine two-cd fold resolves the operand under sub/deep");
    let error =
        enforce_readonly_workspace_operands("cd sub; cd deep; cat link", &roots, workspace.path())
            .expect_err("the two-cd fold must judge `link` under sub/deep, not skip it at the root")
            .to_string();
    assert!(error.contains("outside_workspace"), "{error}");
}

/// A pipeline stage runs in a subshell, so a `cd` or `gh` stage must exempt
/// or fold nothing past its `|`: judging a segment by its first program left
/// every operand after the pipe unchecked (`cd sub | cat /etc/passwd` read
/// the file; `gh … | cat <outside>` did too). The gate judges each stage on
/// its own and refuses `cd` as a stage outright.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_judges_every_pipeline_stage_on_its_own() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::create_dir(workspace.path().join("sub")).expect("subdir");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("link"),
    )
    .expect("outside symlink at the workspace root");
    let roots = [workspace.path().to_path_buf()];
    let outside_path = outside.path().join("secret.txt").display().to_string();

    for command in [
        "cd sub | cat /etc/passwd".to_string(),
        "cd sub | cat; cat link".to_string(),
        "pwd; cd sub | cat link".to_string(),
        "cat link | cd sub".to_string(),
    ] {
        let error = enforce_readonly_workspace_operands(&command, &roots, workspace.path())
            .expect_err("a `cd` pipeline stage must be refused")
            .to_string();
        assert!(
            error.contains("cwd.pipeline_stage") || error.contains("operand.outside_workspace"),
            "{command}: {error}"
        );
    }
    for command in [
        format!("gh issue list | cat {outside_path}"),
        "gh issue list | cat link".to_string(),
        format!("ls | gh issue list | cat {outside_path}"),
        // Sequence forms: the gh stage exempts only itself there too.
        format!("gh issue list; cat {outside_path}"),
        "pwd; gh issue list; cat link".to_string(),
    ] {
        let error = enforce_readonly_workspace_operands(&command, &roots, workspace.path())
            .expect_err("a gh stage exempts only itself")
            .to_string();
        assert!(
            error.contains("operand.outside_workspace"),
            "{command}: {error}"
        );
    }
    // The exemption still holds for the gh stage's own operands, and an
    // ordinary pipeline keeps working.
    enforce_readonly_workspace_operands("gh issue view 5287 | head -n 3", &roots, workspace.path())
        .expect("gh stage keeps its exemption");
    enforce_readonly_workspace_operands("ls sub | wc -l", &roots, workspace.path())
        .expect("plain pipelines stay admitted");
    // An empty stage refuses in the gate's own pass too (the classifier
    // already refuses it; this is defense in depth for the gate's doc that
    // every stage is judged).
    let error = enforce_readonly_workspace_operands(
        "cat real.txt | | wc -c real.txt",
        &roots,
        workspace.path(),
    )
    .expect_err("an empty pipeline stage must refuse")
    .to_string();
    assert!(error.contains("empty stage"), "{error}");
}

/// Glob operands are judged by what they expand to, not by their spelling:
/// `*` exists on no disk, so the literal check skipped it while the shell
/// expanded it over an in-workspace symlink to an outside file.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_judges_glob_expansions_by_resolved_location() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let sub = workspace.path().join("sub");
    std::fs::create_dir(&sub).expect("subdir");
    std::fs::write(sub.join("inner.txt"), "inside").expect("inside file");
    std::fs::create_dir(workspace.path().join("clean")).expect("clean dir");
    std::fs::write(workspace.path().join("clean").join("a.txt"), "a").expect("clean file");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), sub.join("link"))
        .expect("outside symlink under sub");
    std::os::unix::fs::symlink(outside.path(), workspace.path().join("dirlink"))
        .expect("outside directory symlink");
    let roots = [workspace.path().to_path_buf()];

    for command in [
        "cd sub; cat *",
        "cd sub && od -c *",
        "cat sub/*",
        "cat sub/l*",
        "cat */link",
        "cat */li*",
        "cat dirlink/*",
        "cat * | head -3",
        "wc -c sub/*",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a glob expanding to an outside location must be refused")
            .to_string();
        assert!(
            error.contains("operand.outside_workspace"),
            "{command}: {error}"
        );
    }
    // A dangling symlink that a glob matches is refused as unresolved (the
    // shell would hand the program a path that fails at open time).
    std::os::unix::fs::symlink("nowhere-at-all", sub.join("dangl")).expect("dangling link");
    let error = enforce_readonly_workspace_operands("cat sub/dangl*", &roots, workspace.path())
        .expect_err("a dangling glob match cannot be proven inside")
        .to_string();
    assert!(error.contains("operand.unresolved"), "{error}");
    std::fs::remove_file(sub.join("dangl")).expect("remove dangling symlink");
    // Expansions that stay inside, and globs that match nothing, are admitted.
    for command in [
        "cat clean/*",
        "cat clean/*.txt",
        "wc -c clean/a*",
        "cat sub/*.txt",
        "cat nomatch*",
        "find . -name *.rs",
        "cd clean; cat *",
    ] {
        enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .unwrap_or_else(|error| panic!("{command} must stay admitted: {error}"));
    }
    // Hidden entries are candidates on every lane: the Windows shells bind a
    // leading dot as an ordinary name character, so a POSIX-only skip would
    // omit entries the reader selects; judging them on the POSIX lanes is
    // the safe over-approximation (an inert POSIX read refuses when a hidden
    // candidate resolves outside).
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), sub.join(".hidden.txt"))
        .expect("hidden outside symlink");
    let error = enforce_readonly_workspace_operands("cat sub/*.txt", &roots, workspace.path())
        .expect_err("the hidden outside symlink is judged like any candidate")
        .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");
    std::fs::remove_file(sub.join(".hidden.txt")).expect("remove hidden outside link");
    std::fs::write(sub.join(".inside.txt"), "inside").expect("hidden inside file");
    enforce_readonly_workspace_operands("cat sub/*.txt", &roots, workspace.path())
        .expect("a hidden candidate resolving inside stays admitted");
    // ...and the bare `*` covers the visible outside link the same way.
    enforce_readonly_workspace_operands("cat sub/*", &roots, workspace.path())
        .expect_err("the glob still covers the visible outside link")
        .to_string();
    let only_hidden = tempdir().expect("only-hidden workspace");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        only_hidden.path().join(".sneak"),
    )
    .expect("only hidden entry is an outside symlink");
    let only_hidden_roots = [only_hidden.path().to_path_buf()];
    let error =
        enforce_readonly_workspace_operands("cat *", &only_hidden_roots, only_hidden.path())
            .expect_err("a bare `*` judges the hidden entry's resolved location")
            .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");
    // `.*` reaches the hidden outside entry the same way (its `.`/`..`
    // synthesis judges the workspace-relative spellings textually).
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), sub.join(".hidden.txt"))
        .expect("re-create hidden outside symlink");
    let error = enforce_readonly_workspace_operands("cat sub/.*", &roots, workspace.path())
        .expect_err("`.*` does")
        .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");
}

/// zsh's recursion triggers on the FINAL glob component when the raw operand
/// carries a trailing slash (`x/**/`, `x/***/` — the closure becomes a
/// recursive listing and the third star follows directory symlinks), while
/// the walker's component split drops the slash and the non-final `**` wall
/// never sees it: a depth-2 outside-resolving directory symlink binds
/// through `ls x/***/` unjudged (probe-pinned on zsh from its glob.c
/// parsecomplist semantics). The wall refuses any final all-stars component
/// under a trailing slash at BOTH judge entries — the raw relative operand,
/// and the raw absolute spelling whose suffix join drops the slash — and
/// the slash-free spellings stay admitted (`x/**` is a plain `*` on every
/// supported shell; `x/*/` binds one judged depth).
#[cfg(unix)]
#[test]
fn readonly_operand_gate_refuses_a_zsh_trailing_slash_recursion() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    let x = workspace.path().join("x");
    std::fs::create_dir_all(x.join("a")).expect("depth levels");
    std::os::unix::fs::symlink(outside.path(), x.join("a").join("b"))
        .expect("depth-2 outside directory symlink");
    // The absolute spellings ride the absolute judge entry, which (by the
    // round-18 design, the literal being load-bearing) canonicalizes the
    // literal spelling first — so the fixture plants the literal `***`-named
    // directory the spelling resolves through before the recursion wall
    // fires (glob bytes are legal filename bytes; the planted literal is the
    // round-18 escape's own shape).
    std::fs::create_dir(x.join("***")).expect("literal star-named directory");
    std::fs::create_dir(x.join("**")).expect("literal double-star directory");
    let roots = [workspace.path().to_path_buf()];

    for command in [
        "ls x/***/",
        "ls x/**/",
        "wc -c x/***/",
        // The absolute spelling rides the other judge entry (its suffix join
        // drops the slash the walker would need to see).
        &format!("ls {}/x/***/", workspace.path().display()),
        &format!("wc -c {}/x/**/", workspace.path().display()),
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a trailing-slash final all-stars operand must refuse")
            .to_string();
        assert!(
            error.contains("may not recurse"),
            "{command} must refuse as a recursive spelling: {error}"
        );
    }

    // The slash-free and single-star spellings keep their depth-1 judgments.
    for command in ["ls x/**", "ls x/*", "ls x/*/", "wc -c x/*"] {
        enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .unwrap_or_else(|error| panic!("{command} must stay admitted: {error}"));
    }
}

/// bash 5.2 expands a tilde after an unquoted `=` in an assignment-shaped
/// argument word (`cat a=~/pwn` runs with the program holding
/// `a=/home/asto/pwn` — probe-pinned on bash 5.2.21; zsh 5.9, dash, quoted
/// forms, and non-assignment spellings stay literal), so an operand the
/// gate judged as a nonexistent literal name lands in the program as a
/// different word — and a workspace-resident symlink chain planted at the
/// expanded spelling reads an outside file (live-proven end to end: a
/// planted `a=` directory containing `home/asto/pwn -> /etc/hostname`).
/// The gate refuses any operand carrying `=~` or `:~`. The `:~` arm
/// closes the colon-tilde sibling: bash and /bin/sh expand a tilde
/// immediately after a `:` inside an assignment-shaped word
/// (`cat a=b:~/secret` opens `a=b:$HOME/secret`, probe-pinned on bash
/// 5.3 and sh), so the same judged-literal-skipped-then-shell-rewrites
/// shape fires with no planted tree at all. The inert neighbours (`a~x`
/// mid-word, `a=b~c` with the tilde off the separator) stay literal on
/// every probed shell and stay admitted.
#[test]
fn readonly_operand_gate_refuses_a_bash_tilde_assignment_operand() {
    let workspace = tempdir().expect("workspace");
    std::fs::write(workspace.path().join("plain.txt"), "text").expect("seed");
    let roots = [workspace.path().to_path_buf()];

    let error = enforce_readonly_workspace_operands("cat a=~/pwn", &roots, workspace.path())
        .expect_err("an assignment-shaped tilde operand must refuse")
        .to_string();
    assert!(error.contains("tilde_assignment"), "{error}");
    // The slash-bearing attached-option spelling refuses even earlier, at
    // the attached-path wall — either way the shell-rewritten word never
    // reaches a program.
    let error =
        enforce_readonly_workspace_operands("head --lines=a=~/pwn f.txt", &roots, workspace.path())
            .expect_err("an attached option value carrying `=~` must refuse too")
            .to_string();
    assert!(
        error.contains("attached_path") || error.contains("tilde_assignment"),
        "{error}"
    );
    // A slash-free attached `=~` value reaches the new wall itself.
    let error =
        enforce_readonly_workspace_operands("head --lines=a=~pwn f.txt", &roots, workspace.path())
            .expect_err("a slash-free attached `=~` value must hit the tilde-assignment wall")
            .to_string();
    assert!(error.contains("tilde_assignment"), "{error}");

    // The colon-tilde sibling: the same expansion family with no `=~`
    // adjacency at all. The seam refuses the bare operand (no planted
    // tree needed — bash rewrites the word to `a=b:$HOME/secret` past
    // the judged nonexistent literal), the same layering as the `=~`
    // arm: the wall lives in the pre-spawn operand walk that every
    // read-only dispatch runs, while the classifier grammar keeps
    // admitting the literal spelling.
    let error = enforce_readonly_workspace_operands("cat a=b:~/secret", &roots, workspace.path())
        .expect_err("a colon-tilde operand must refuse")
        .to_string();
    assert!(error.contains("tilde_assignment"), "{error}");
    for command in ["cat a=b:c:~/x", "cat a=b:~", "od -c a=b:~/x"] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("every colon-tilde operand shape must refuse at the seam")
            .to_string();
        assert!(error.contains("tilde_assignment"), "{command}: {error}");
    }

    // A tilde anywhere but immediately after an unquoted `=` never expands.
    enforce_readonly_workspace_operands("cat a=x~/y.txt", &roots, workspace.path())
        .expect("a non-adjacent tilde is an ordinary name character");
    enforce_readonly_workspace_operands("cat plain.txt", &roots, workspace.path())
        .expect("the tilde-free spelling stays admitted");
}

/// bash and /bin/sh expand a tilde immediately after a `:` in an
/// assignment-shaped word exactly like the `=` sibling (`cat a=b:~/secret`
/// opens `a=b:$HOME/secret` — probe-pinned on bash 5.3 and sh), so the
/// gate's literal judgment of `a=b:~/secret` would skip a name that does
/// not exist and hand the program the expanded outside word. The wall
/// refuses every `:~` spelling beside `=~`; the tilde-off-the-separator
/// neighbour (`a=b~c`) stays literal and admitted.
#[test]
fn readonly_operand_gate_refuses_a_colon_tilde_assignment_operand() {
    let workspace = tempdir().expect("workspace");
    std::fs::write(workspace.path().join("plain.txt"), "text").expect("seed");
    let roots = [workspace.path().to_path_buf()];

    let error = enforce_readonly_workspace_operands("cat a=b:~/secret", &roots, workspace.path())
        .expect_err("a colon-tilde assignment operand must refuse")
        .to_string();
    assert!(error.contains("tilde_assignment"), "{error}");

    enforce_readonly_workspace_operands("cat a=b~c/plain.txt", &roots, workspace.path())
        .expect("a tilde off the separator is an ordinary name character");
}

/// sh/dash expand a dot-glob to `.` and `..` (modern bash and zsh do not)
/// and `read_dir` never yields them, so the walker synthesizes both
/// candidates at every level a dot-component matches and judges them by
/// resolved location: `cat .*/secret.txt` must not read `../secret.txt` on
/// an sh/dash host, and a final `cat .*` must be judged against the outside
/// parent directory. Synthesizing for the laxest admitted shell is a
/// conservative over-approximation on bash/zsh (false-refusal direction
/// only).
#[cfg(unix)]
#[test]
fn readonly_glob_walker_judges_the_dot_and_dotdot_candidates() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let hidden = workspace.path().join(".d");
    std::fs::create_dir(&hidden).expect("hidden dir");
    std::fs::write(hidden.join("ok.txt"), "inside").expect("inside file");
    std::fs::write(workspace.path().join(".top"), "top").expect("top-level hidden file");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), hidden.join("link"))
        .expect("outside symlink in the hidden dir");
    let roots = [workspace.path().to_path_buf()];

    // Via the hidden entry: the walker follows `.d` (a `read_dir` entry) and
    // judges the link's resolved location.
    let error = enforce_readonly_workspace_operands("cat .*/link", &roots, workspace.path())
        .expect_err("a dot-glob reaching an outside location must be refused")
        .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");
    // A final dot-glob includes the parent directory itself on bash/sh.
    let error = enforce_readonly_workspace_operands("cat .*", &roots, workspace.path())
        .expect_err("`. .*` includes `..`, which is outside the workspace")
        .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");
    // Expansions that stay inside keep working.
    for command in ["cat .*/ok.txt", "cat .top", "cat .d/.*/ok.txt"] {
        enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .unwrap_or_else(|error| panic!("{command} must stay admitted: {error}"));
    }
}

/// A dot-bearing wildcard pattern binds extensionless names on the Windows
/// lanes: FindFirstFile and the provider matcher treat a name without a dot
/// as name plus an empty extension, so `*.*` matches `Makefile`, `l*.*`
/// matches `link`, and a trailing-dot spelling matches every extensionless
/// entry — a binding the plain textual match rejects, which would let the
/// probe reach past a skipped outside-resolving entry unjudged. The walker
/// therefore judges extensionless entries whenever the pattern's last dot
/// is followed by a wildcard or nothing; on the POSIX lanes (where the
/// textual match is the truth) that is the same safe over-approximation as
/// the hidden-entry and case-fold candidates, and a pattern whose last dot
/// is followed by concrete extension text (`*.txt`) keeps the plain
/// textual candidate set.
#[cfg(unix)]
#[test]
fn readonly_glob_walk_judges_the_dos_empty_extension_candidates() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::fs::write(workspace.path().join("notes.txt"), "inside").expect("dotted inside file");
    let roots = [workspace.path().to_path_buf()];

    // The hole: an extensionless outside symlink is invisible to the
    // textual `*.*` comparison, but the Windows lanes bind it through the
    // empty-extension rule.
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("Makefile"),
    )
    .expect("extensionless outside symlink");
    let error = enforce_readonly_workspace_operands("cat *.*", &roots, workspace.path())
        .expect_err("the empty-extension rule binds `Makefile`; it must be judged")
        .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");
    // The trailing-dot spelling binds extensionless names too.
    let error = enforce_readonly_workspace_operands("cat l*.", &roots, workspace.path())
        .expect_err("a trailing-dot pattern binds extensionless entries as well")
        .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");
    // `.*` follows the same over-approximation: the extensionless entry in
    // a named subdirectory is judged there (at the root the `..` synthesis
    // would refuse this command independently of the rule, so the
    // subdirectory is where this leg discriminates).
    let sub = workspace.path().join("sub");
    std::fs::create_dir(&sub).expect("sub dir");
    std::fs::write(sub.join("keep.txt"), "inside").expect("sub dotted inside file");
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), sub.join("Makefile"))
        .expect("extensionless outside symlink in sub");
    let error = enforce_readonly_workspace_operands("cat sub/.*", &roots, workspace.path())
        .expect_err("`.*` judges the extensionless candidate in sub")
        .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");
    std::fs::remove_file(workspace.path().join("Makefile")).expect("remove outside link");

    // Control: the same extensionless entry resolving inside stays
    // admitted, so the rule judges and does not blanket-refuse.
    std::fs::write(workspace.path().join("Makefile"), "inside").expect("inside Makefile");
    enforce_readonly_workspace_operands("cat *.*", &roots, workspace.path())
        .expect("an extensionless candidate resolving inside stays admitted");
    // Precision control: a pattern whose last dot is followed by concrete
    // extension text cannot bind an empty extension under either dot-split
    // convention, so the common dotted spellings keep the textual candidate
    // set and an extensionless outside symlink does not refuse them.
    std::fs::remove_file(workspace.path().join("Makefile")).expect("remove inside file");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("Makefile"),
    )
    .expect("extensionless outside symlink again");
    enforce_readonly_workspace_operands("cat *.txt", &roots, workspace.path())
        .expect("a concrete-extension pattern keeps the textual candidate set");
}

/// Trailing dots and spaces are transparent to the Windows binders: a Win32
/// name cannot end in either, the search string drops them, and the
/// matcher's DOS_DOT rule lets a trailing dot match zero characters beyond
/// the name — so `*.txt.`, `*t.`, `*..` and a quoted `'*.txt '` bind the
/// same dotted names their trimmed spelling binds. The empty-extension rule
/// judges extensionless entries only, so a dotted outside symlink stays
/// unjudged behind those spellings unless the walk judges the trimmed
/// spelling too. On the POSIX lanes (which run the dotted spellings inertly
/// or match them literally) the extra candidates are the same safe
/// over-approximation as the empty-extension ones.
#[cfg(unix)]
#[test]
fn readonly_glob_walk_judges_the_trailing_dot_and_space_spellings() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    let roots = [workspace.path().to_path_buf()];
    let outside_link = workspace.path().join("notes.txt");
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), &outside_link)
        .expect("dotted outside symlink");

    // The hole: `notes.txt` ends in `t`, so the textual comparison never
    // selects it, and it carries a dot, so the empty-extension rule does not
    // add it — yet the Windows binders hand `cat` every `.txt` file.
    for command in [
        "cat *.txt.",
        "cat n*.txt...",
        "cat *t.",
        "cat *..",
        "cat '*.txt '",
        "cat n*.txt. ",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("must be refused: it binds `notes.txt` on the Windows lanes")
            .to_string();
        assert!(
            error.contains("operand.outside_workspace"),
            "{command}: {error}"
        );
    }

    // A trailing dot after a wildcard in a non-final component is
    // transparent the same way: `s*./x*` binds `sub.d/x.txt`, so the walk
    // must enter the dotted directory and judge what it finds there.
    let dotted_dir = workspace.path().join("sub.d");
    std::fs::create_dir(&dotted_dir).expect("dotted dir");
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), dotted_dir.join("x.txt"))
        .expect("outside symlink under the dotted dir");
    let error = enforce_readonly_workspace_operands("cat s*./x*", &roots, workspace.path())
        .expect_err("`s*./x*` binds `sub.d/x.txt` on the Windows lanes; it must be refused")
        .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");

    // Control: the same spellings over inside-resolving entries stay
    // admitted, so the rule judges and does not blanket-refuse.
    std::fs::remove_file(&outside_link).expect("remove outside link");
    std::fs::write(&outside_link, "inside").expect("inside dotted file");
    std::fs::remove_file(dotted_dir.join("x.txt")).expect("remove outside link in sub.d");
    std::fs::write(dotted_dir.join("x.txt"), "inside").expect("inside file in sub.d");
    for command in ["cat *.txt.", "cat *..", "cat '*.txt '", "cat s*./x*"] {
        enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .unwrap_or_else(|error| panic!("{command} must stay admitted: {error}"));
    }
}

/// The walk runs in the host before any child exists to time out, so both of
/// its bounds refuse instead of exploring: more matches than the cap, or a
/// symlink cycle that a deep pattern re-enters at every level without ever
/// producing a match.
#[cfg(unix)]
#[test]
fn readonly_glob_walk_is_bounded_by_the_match_and_node_caps() {
    let workspace = tempdir().expect("workspace");
    let big = workspace.path().join("big");
    std::fs::create_dir(&big).expect("big dir");
    // One past the 4096-match cap, spelled as a literal on purpose: sizing
    // the fixture from the constant would make a raised cap hang this test
    // instead of reddening it.
    for index in 0..4097 {
        std::fs::write(big.join(format!("f{index:05}.txt")), "x").expect("fixture file");
    }
    let roots = [workspace.path().to_path_buf()];
    let error = enforce_readonly_workspace_operands("cat big/*", &roots, workspace.path())
        .expect_err("a 4097-match expansion must be refused by the match cap")
        .to_string();
    assert!(error.contains("glob_too_broad"), "{error}");

    // A symlink cycle collapses onto one `(directory, remaining pattern)`
    // key per level, so a deep pattern over it is still fully explored (the
    // dead-end `zz` matches nothing) and must finish promptly rather than
    // re-walking the directory exponentially.
    std::os::unix::fs::symlink(".", workspace.path().join("loop1")).expect("self link");
    std::os::unix::fs::symlink(".", workspace.path().join("loop2")).expect("self link");
    let cycled = format!("cat {}", vec!["*"; 24].join("/")) + "/zz";
    let started = std::time::Instant::now();
    enforce_readonly_workspace_operands(&cycled, &roots, workspace.path())
        .unwrap_or_else(|error| panic!("the collapsed cycle walk must stay complete: {error}"));
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "the re-entry dedup must collapse the cycle, took {:?}",
        started.elapsed()
    );

    // The node budget still refuses when the deduplicated walk is genuinely
    // wide: 2000 sibling self-linked directories are each entered once per
    // resolvable remaining pattern length (the kernel caps symlink chains),
    // together past the node cap. The pattern stays at or under the
    // 32-component cap — a deeper spelling would refuse at that earlier
    // wall and never reach the walk, masking this budget (28 stars: 30
    // components; 2000 x 28 re-entries = 56 000 > 50 000).
    let fan = workspace.path().join("fan");
    std::fs::create_dir(&fan).expect("fan dir");
    for level in 0..2000 {
        let leaf = fan.join(format!("f{level:04}"));
        std::fs::create_dir(&leaf).expect("fan leaf");
        std::os::unix::fs::symlink(".", leaf.join("s")).expect("self link");
    }
    let chained = format!("cat fan/{}", vec!["*"; 28].join("/")) + "/zz";
    let error = enforce_readonly_workspace_operands(&chained, &roots, workspace.path())
        .expect_err("a walk past the node budget must be refused")
        .to_string();
    // The node-cap copy, not the shared family token: the dead-end `zz`
    // yields no match and the 30 components clear the component cap, so
    // only the node budget can refuse here — and the message says so.
    assert!(
        error.contains("directories without resolving"),
        "the refusal must come from the node budget: {error}"
    );
}

/// The component cap refuses before any walk: a 33-component operand whose
/// full expansion would admit is refused at the gate entry, and dropping
/// the cap lets the walk complete and admit — reddening this pin.
#[test]
fn readonly_glob_operand_over_the_component_cap_refuses_before_the_walk() {
    let workspace = tempdir().expect("workspace");
    let mut dir = workspace.path().to_path_buf();
    for level in 0..32 {
        dir = dir.join(format!("d{level:02}"));
        std::fs::create_dir(&dir).expect("nested dir");
    }
    std::fs::write(dir.join("xfile.txt"), "inside").expect("leaf file");
    let roots = [workspace.path().to_path_buf()];
    let operand = format!("cat {}/x*", {
        let mut path = String::new();
        for level in 0..32 {
            path.push_str(&format!("d{level:02}/"));
        }
        path
    });
    let error = enforce_readonly_workspace_operands(&operand, &roots, workspace.path())
        .expect_err("a 33-component operand must refuse at the component cap")
        .to_string();
    assert!(
        error.contains("names more than"),
        "the refusal must come from the component cap: {error}"
    );
}

/// The glob caps bound the whole command, not one operand: with a fresh
/// budget per operand, a command of many `*` tokens over a modest directory
/// bought the caps once per token (measured at ~25 s of admitted host work
/// for 500 tokens over 2000 entries). Each operand here expands to 70
/// matches — far under the 4096-match cap on its own — and 60 of them
/// together must still refuse, while 50 (3500 matches) stay admitted.
#[test]
fn readonly_glob_budget_is_shared_across_operands() {
    let workspace = tempdir().expect("workspace");
    let many = workspace.path().join("many");
    std::fs::create_dir(&many).expect("many dir");
    for index in 0..70 {
        std::fs::write(many.join(format!("f{index:02}.txt")), "x").expect("fixture file");
    }
    let roots = [workspace.path().to_path_buf()];

    let admitted = format!("cat {}", vec!["many/f*"; 50].join(" "));
    enforce_readonly_workspace_operands(&admitted, &roots, workspace.path())
        .expect("3500 matches across 50 operands stay under the shared budget");

    let started = std::time::Instant::now();
    let refused = format!("cat {}", vec!["many/f*"; 60].join(" "));
    let error = enforce_readonly_workspace_operands(&refused, &roots, workspace.path())
        .expect_err("4200 matches across 60 operands must exhaust the shared match budget")
        .to_string();
    assert!(error.contains("glob_too_broad"), "{error}");
    assert!(
        error.contains("in total"),
        "the refusal must name the command-wide budget: {error}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "exhausting the budget must stop the walk promptly, took {:?}",
        started.elapsed()
    );

    // The budget is one per command across segments and stages too.
    let across = format!(
        "cat {} | wc -l; wc -c {}",
        vec!["many/f*"; 30].join(" "),
        vec!["many/f*"; 30].join(" ")
    );
    let error = enforce_readonly_workspace_operands(&across, &roots, workspace.path())
        .expect_err("the budget must not reset at a `|` or `;`")
        .to_string();
    assert!(error.contains("glob_too_broad"), "{error}");
}

/// A pattern that matches nothing enters no directory and judges no match,
/// so the node and match counters never moved for it — yet it still read
/// every entry of the directory it scanned, and 8000 such operands over a
/// 2000-entry directory cost 8 s of host CPU. Examined entries are now the
/// third command-wide counter: 400 zero-match operands over 1000 entries
/// (400 000) stay admitted, 600 (600 000) refuse promptly.
#[test]
fn readonly_glob_budget_counts_examined_entries() {
    let workspace = tempdir().expect("workspace");
    let many = workspace.path().join("many");
    std::fs::create_dir(&many).expect("many dir");
    for index in 0..1000 {
        std::fs::write(many.join(format!("f{index:04}.txt")), "x").expect("fixture file");
    }
    let roots = [workspace.path().to_path_buf()];

    let admitted = format!("cat {}", vec!["many/zz*"; 400].join(" "));
    enforce_readonly_workspace_operands(&admitted, &roots, workspace.path())
        .expect("400 000 examined entries stay under the entry budget");

    let started = std::time::Instant::now();
    let refused = format!("cat {}", vec!["many/zz*"; 600].join(" "));
    let error = enforce_readonly_workspace_operands(&refused, &roots, workspace.path())
        .expect_err("600 000 examined entries must exhaust the entry budget")
        .to_string();
    assert!(error.contains("glob_too_broad"), "{error}");
    assert!(
        error.contains("examined directory entries"),
        "the refusal must name the entry budget: {error}"
    );
    assert!(
        started.elapsed() < std::time::Duration::from_secs(30),
        "exhausting the entry budget must stop promptly, took {:?}",
        started.elapsed()
    );
}

/// A `cd` destination that exists but is not a directory must refuse at the
/// gate: the shell's `cd` fails on it and `;`/`||` continue in the ORIGINAL
/// directory, while the fold would have resolved every later operand under
/// `notes.txt/…`, found nothing there, and skipped it — `cd notes.txt; cat
/// link` then read a planted outside symlink at the root unjudged.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_refuses_cd_onto_a_regular_file() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(workspace.path().join("notes.txt"), "notes").expect("regular file");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("link"),
    )
    .expect("outside symlink at the root");
    let roots = [workspace.path().to_path_buf()];

    for command in [
        "cd notes.txt",
        "cd notes.txt; cat link",
        "cd notes.txt || cat link",
        "cd notes.txt && cat link",
        "cd notes.txt; head -c 40 link *",
        "pwd; cd notes.txt; cat link",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a non-directory cd destination must be refused before the fold")
            .to_string();
        assert!(
            error.contains("cwd.not_a_directory"),
            "{command}: expected the not-a-directory refusal, got: {error}"
        );
    }
    // Positive control: the same operand under a real directory destination
    // is judged there and admitted.
    let sub = workspace.path().join("sub");
    std::fs::create_dir(&sub).expect("subdir");
    std::fs::write(sub.join("link"), "inside").expect("inside file named like the symlink");
    enforce_readonly_workspace_operands("cd sub; cat link", &roots, workspace.path())
        .expect("a directory destination folds and admits the inside operand");
}

/// A bare operand is judged as the whole word the shell opens. The gate used
/// to judge only the text after the first `=`, so a symlink spelled
/// `ax=b.out` was judged as the inside decoy `b.out` (or, with no decoy, as a
/// nonexistent name and skipped), and the glob `a*=b*` was walked as `b*`,
/// which matched nothing while the shell matched `ax=b.out`. Only options
/// keep the `=` split, because `--file=path` really does carry its path after
/// the `=`.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_judges_equals_bearing_operands_as_whole_words() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::fs::write(workspace.path().join("b.out"), "decoy").expect("inside decoy");
    std::fs::write(workspace.path().join("inside=1.txt"), "inside").expect("inside `=` name");
    for name in ["ax=b.out", "x=nope", "x=y=z"] {
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            workspace.path().join(name),
        )
        .expect("outside symlink spelled with `=`");
    }
    let roots = [workspace.path().to_path_buf()];

    for command in [
        "cat ax=b.out",
        "cat x=nope",
        "cat x=y=z",
        "sed -n 1p x=nope",
        "cat a*=b* | head -c 40",
        "pwd; cat a*=b*",
        "cat --from=ax=b.out",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("an `=`-bearing operand must be judged as the word the shell opens")
            .to_string();
        assert!(
            error.contains("operand.outside_workspace"),
            "{command}: expected the outside-workspace refusal, got: {error}"
        );
    }
    for command in [
        "cat inside=1.txt",
        "cat b.out",
        "cat inside=1.txt | wc -l",
        "head --lines=2 inside=1.txt",
        "cat --from=inside=1.txt",
    ] {
        enforce_readonly_workspace_operands(command, &roots, workspace.path()).unwrap_or_else(
            |error| panic!("{command}: an inside `=` name stays admitted: {error}"),
        );
    }
}

/// The sequence and stage splitters are deliberately naive, so a quoted
/// separator mis-splits at the classifier; the seam's stricter `shlex` parse
/// then rejects the unbalanced quote in one of the halves. This pins the
/// fail-closed half of that invariant: no quoted-separator spelling reaches a
/// shell through the operand gate.
#[test]
fn readonly_operand_gate_fails_closed_on_quoted_separators() {
    let workspace = tempdir().expect("workspace");
    std::fs::write(workspace.path().join("x"), "x").expect("inside file");
    std::fs::write(workspace.path().join("y"), "y").expect("inside file");
    let roots = [workspace.path().to_path_buf()];
    for command in [
        "cat \"x;cat y\"",
        "wc 'x&&y'",
        "cat \"x|cat y\"",
        "cat 'x||y'",
        "cat \"x;y",
    ] {
        enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a quoted separator must fail the seam's parse, never reach a shell");
    }
    enforce_readonly_workspace_operands("cat x; cat y", &roots, workspace.path())
        .expect("the unquoted sequence over the same files stays admitted");
}

/// An operand is judged exactly as parsed. Whitespace survives into a token
/// only through quoting, so `cat ' x '` names a file called ` x `; the gate
/// used to trim the spelling, look up `x`, find nothing, and skip — while
/// the shell (and the direct-argv lane) opened ` x `, an outside symlink.
/// Trimming also undid the whole-word `=` judgement (`cat 'ax=b.out '`).
#[cfg(unix)]
#[test]
fn readonly_operand_gate_judges_the_parsed_spelling_without_trimming() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    for name in [" x ", "x ", " x", "ax=b.out "] {
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            workspace.path().join(name),
        )
        .expect("outside symlink with surrounding whitespace");
    }
    std::fs::write(workspace.path().join("x"), "inside decoy").expect("trimmed-name decoy");
    std::fs::write(workspace.path().join(" in "), "inside").expect("inside spaced name");
    let roots = [workspace.path().to_path_buf()];

    for command in [
        "cat ' x '",
        "cat 'x '",
        "cat ' x'",
        "pwd; cat ' x '",
        "cat ' x ' | head -c 40",
        "cat 'ax=b.out '",
        "cat --from=' x '",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a whitespace-bearing spelling must be judged as the shell opens it")
            .to_string();
        assert!(
            error.contains("operand.outside_workspace"),
            "{command}: expected the outside-workspace refusal, got: {error}"
        );
    }
    enforce_readonly_workspace_operands("cat ' in '", &roots, workspace.path())
        .expect("an inside file with a spaced name stays admitted");
    enforce_readonly_workspace_operands("cat x", &roots, workspace.path())
        .expect("the trimmed-name decoy itself is an ordinary inside file");
}

/// The gate refuses `cd` as a pipeline stage in its own right (the stage
/// runs in a subshell, so the fold would lie), with every operand inside the
/// workspace — the assertion pins the specific `cwd.pipeline_stage` tag
/// instead of a disjunction with the operand refusal.
#[test]
fn readonly_operand_gate_refuses_piped_cd_with_all_inside_operands() {
    let workspace = tempdir().expect("workspace");
    std::fs::create_dir(workspace.path().join("sub")).expect("subdir");
    std::fs::write(workspace.path().join("sub").join("notes.md"), "data").expect("notes");
    let roots = [workspace.path().to_path_buf()];
    for command in ["cd sub | cat notes.md", "pwd; cd sub | wc -c notes.md"] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a piped cd must be refused outright")
            .to_string();
        assert!(error.contains("cwd.pipeline_stage"), "{command}: {error}");
    }
}

/// The `cd` fold resolves each destination against the LIVE cwd, not the
/// workspace root: with a cwd nested under the root, `cd deeper; cat x` must
/// judge `root/cwd/deeper/x` even when a same-named decoy exists (or not)
/// directly under the root.
// Unix-only: plants `std::os::unix::fs::symlink` fixtures.
#[cfg(unix)]
#[test]
fn readonly_cd_fold_resolves_against_the_live_cwd() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let cwd = workspace.path().join("session");
    std::fs::create_dir(&cwd).expect("session cwd");
    std::fs::create_dir(cwd.join("deeper")).expect("nested deeper");
    std::fs::write(cwd.join("deeper").join("x.txt"), "nested").expect("nested file");
    std::fs::write(outside.path().join("decoy.txt"), "outside").expect("outside decoy");
    let roots = [workspace.path().to_path_buf()];

    // Resolved against the root, `deeper/x.txt` would not exist and the
    // command would be admitted unjudged; against the live cwd it is proven
    // inside.
    enforce_readonly_workspace_operands("cd deeper; cat x.txt", &roots, &cwd)
        .expect("the fold must resolve against the live cwd");

    // A decoy planted at the root proves the opposite direction: resolved
    // against the root, the fold would hit the outside decoy and refuse an
    // inside command.
    let root_decoy = workspace.path().join("deeper");
    std::fs::create_dir(&root_decoy).expect("root decoy dir");
    std::os::unix::fs::symlink(outside.path().join("decoy.txt"), root_decoy.join("x.txt"))
        .expect("outside decoy symlink");
    enforce_readonly_workspace_operands("cd session/deeper; cat x.txt", &roots, workspace.path())
        .expect("the fold must use the live cwd, not the root decoy");
}

/// The escapes end to end: none of these may return the outside content
/// under `ShellPolicy::ReadOnly`, whichever lane they would have taken.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_refuses_pipeline_cd_and_glob_escapes_end_to_end() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let sub = workspace.path().join("sub");
    std::fs::create_dir(&sub).expect("subdir");
    std::fs::write(sub.join("inner.txt"), "inside\n").expect("inside file");
    std::fs::write(outside.path().join("secret.txt"), "TOPSECRET-OUTSIDE\n").expect("secret");
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), sub.join("link"))
        .expect("outside symlink under sub");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("link"),
    )
    .expect("outside symlink at the root");
    // A regular file as a `cd` destination (the shell's `cd` fails and
    // `;`/`||` continue in the original directory), and an `=`-bearing
    // name the gate used to judge by its right-hand side only — `b.out` is
    // an inside decoy so the wrong-name judgement would have admitted it.
    std::fs::write(workspace.path().join("notes.txt"), "notes\n").expect("regular file");
    std::fs::write(workspace.path().join("b.out"), "decoy\n").expect("inside decoy");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("ax=b.out"),
    )
    .expect("outside symlink spelled with `=`");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join(" x "),
    )
    .expect("outside symlink spelled with surrounding spaces");
    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);

    for command in [
        "cd sub | cat /etc/passwd",
        "cd sub | cat; cat link",
        "cd sub; cat *",
        "cd sub && cat *",
        "cat * | head -3",
        "cat */link",
        "cd notes.txt; cat link",
        "cd notes.txt || cat link",
        "cd notes.txt; head -c 40 link *",
        "cat ax=b.out",
        "cat a*=b* | head -c 40",
        "pwd; cat a*=b*",
        "cat ' x '",
        "pwd; cat ' x '",
    ] {
        let result = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await;
        let content = match &result {
            Ok(output) => {
                assert!(
                    !output.success,
                    "{command} must not succeed: {}",
                    output.content
                );
                output.content.clone()
            }
            Err(error) => error.to_string(),
        };
        assert!(
            content.contains("shell.readonly") || content.contains("read-only"),
            "{command} must refuse through the read-only boundary: {content}"
        );
        assert!(
            !content.contains("TOPSECRET-OUTSIDE") && !content.contains("User Database"),
            "{command} leaked outside content: {content}"
        );
    }
}

/// A compound probe admitted by the bounded grammar must actually execute
/// end to end under `ShellPolicy::ReadOnly`: the sequence routes through the
/// shell lane (direct argv cannot bind `&&`), `cd` confines to the
/// workspace, and the real byte count comes back.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_executes_admitted_compound_sequence() {
    let workspace = tempdir().expect("workspace");
    std::fs::create_dir(workspace.path().join("sub")).expect("subdir");
    std::fs::write(workspace.path().join("sub").join("notes.md"), "data\n").expect("notes file");
    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);

    let result = LowercaseBashTool
        .execute(json!({"command": "cd sub && wc -c notes.md"}), &context)
        .await
        .expect("read-only compound sequence runs");
    assert!(result.success, "{}", result.content);
    assert!(
        result.content.contains("notes.md"),
        "expected real `wc -c` output, got: {}",
        result.content
    );

    // A read-only `od` stage executes end to end (its file operands flow
    // through the same gate).
    let dumped = LowercaseBashTool
        .execute(
            json!({"command": "cat sub/notes.md | od -c | head -2"}),
            &context,
        )
        .await
        .expect("admitted od pipeline runs");
    assert!(dumped.success, "{}", dumped.content);
    assert!(
        dumped.content.contains('\0') || dumped.content.contains('d'),
        "expected od dump output, got: {}",
        dumped.content
    );

    // A standalone `cd` names a shell builtin: it must take the shell lane,
    // not the direct-argv lane, or hosts without a `cd` binary (most Linux
    // systems) would refuse an admitted probe with a not-found exec error.
    let standalone = LowercaseBashTool
        .execute(json!({"command": "cd sub"}), &context)
        .await
        .expect("standalone cd runs through the shell lane");
    assert!(
        standalone.success,
        "standalone `cd` must execute via the shell builtin: {}",
        standalone.content
    );

    let refused = LowercaseBashTool
        .execute(json!({"command": "cd .. && ls"}), &context)
        .await
        .expect("escaping compound is refused as a normal tool result");
    assert!(
        !refused.success,
        "a `cd ..` sequence must not execute: {}",
        refused.content
    );
}

#[cfg(unix)]
#[tokio::test]
async fn forkguard_readonly_shell_keeps_literal_reads_in_the_protected_workspace() {
    use crate::compaction::ModelHistoryProjection;

    let workspace = tempdir().expect("worksheet workspace");
    let private_state = tempdir().expect("separate private state");
    let worksheet = workspace.path().join("worksheet.txt");
    std::fs::write(&worksheet, "Worksheet fixture").expect("ordinary worksheet");
    let mut context = ToolContext::new(workspace.path())
        .with_state_namespace("worksheet")
        .with_owner_agent("reviewer", "Worksheet reviewer")
        .with_shell_policy(ShellPolicy::ReadOnly)
        .with_elevated_sandbox_policy(ExecutionSandboxPolicy::DangerFullAccess);
    context.model_history_projection = Some(
        ModelHistoryProjection::new(|_| {}).with_protected_subagent_transcripts(
            workspace.path().to_path_buf(),
            "worksheet".into(),
        ),
    );

    let literal = LowercaseBashTool
        .execute(json!({"command":"cat worksheet.txt"}), &context)
        .await
        .expect("authorized literal read");
    assert!(literal.success, "{}", literal.content);
    assert!(literal.content.contains("Worksheet fixture"));

    context.model_history_projection = Some(
        ModelHistoryProjection::new(|_| {}).with_protected_subagent_transcripts(
            private_state.path().to_path_buf(),
            "worksheet".into(),
        ),
    );
    let bound_project = LowercaseBashTool
        .execute(json!({"command":"cat worksheet.txt"}), &context)
        .await
        .expect("authorized literal read in a bound project");
    assert!(bound_project.success, "{}", bound_project.content);
    assert!(bound_project.content.contains("Worksheet fixture"));

    // A bound project still needs proof of protection for its owner's private
    // archive before admitting commands with an implicit read scope.
    let command = json!({"command":"du worksheet.txt"});
    let unproven = LowercaseBashTool
        .execute(command.clone(), &context)
        .await
        .expect("read-only shell explains the scope limit");
    assert!(!unproven.success, "{}", unproven.content);
    assert!(unproven.content.contains("Use read or search tools."));

    let full_access = LowercaseBashTool
        .execute(command, &context.with_shell_policy(ShellPolicy::Full))
        .await
        .expect("full-access shell keeps the worksheet operation");
    assert!(full_access.success, "{}", full_access.content);
}

/// B14-1: the operand/cwd gate judges against the full declared root set.
/// Operands and working directories under an attached root were already
/// admitted by the roots-aware `resolve_path`; refusing them here would
/// contradict the session's own declaration, while anything outside every
/// root stays refused.
#[test]
fn forkguard_workspace_roots_readonly_shell_operands_span_attached_roots() {
    let workspace = tempdir().expect("workspace");
    let attached = tempdir().expect("attached root");
    let outside = tempdir().expect("outside");
    std::fs::write(attached.path().join("shared.txt"), "shared").expect("attached file");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    let roots = [
        workspace.path().to_path_buf(),
        attached.path().to_path_buf(),
    ];

    // The working directory may sit under an attached root, and relative
    // operands resolve there.
    enforce_readonly_workspace_operands("cat shared.txt", &roots, attached.path())
        .expect("operand under an attached root");

    let attached_absolute = attached
        .path()
        .join("shared.txt")
        .canonicalize()
        .expect("canonical attached file");
    enforce_readonly_workspace_operands(
        &format!("cat {}", attached_absolute.display()),
        &roots,
        workspace.path(),
    )
    .expect("absolute operand under an attached root");

    // A directory outside every declared root stays refused.
    let outside_absolute = outside
        .path()
        .join("secret.txt")
        .canonicalize()
        .expect("canonical outside file");
    let error = enforce_readonly_workspace_operands(
        &format!("cat {}", outside_absolute.display()),
        &roots,
        workspace.path(),
    )
    .expect_err("operand outside every root must fail")
    .to_string();
    assert!(error.contains("operand.outside_workspace"), "{error}");

    // A working directory outside every root stays refused even when the
    // operand itself sits under one.
    enforce_readonly_workspace_operands("cat shared.txt", &roots, outside.path())
        .expect_err("cwd outside every root must fail");
}

#[test]
fn windows_verbatim_and_drive_operands_survive_posix_split() {
    // `shlex` splits with POSIX backslash-escaping, which silently eats
    // the separators of Windows absolute paths (`C:\Users\...` becomes
    // `C:Users...`) and mangles the `\\?\` verbatim prefix before operand
    // classification can see it. The protection doubles those backslashes so
    // the splitter round-trips the real path (the `\\?\` cases that the
    // verbatim strip alone could never reach). Pinned against the
    // unconditional transform; the shipped entry point applies it on Windows
    // hosts only, so a POSIX lane never judges text the shell does not run.
    for (raw, expected) in [
        (r"\\?\C:\Users\foo\inside.txt", r"C:\Users\foo\inside.txt"),
        (r"C:\Users\foo\inside.txt", r"C:\Users\foo\inside.txt"),
        (r"\\server\share\secret", r"\\server\share\secret"),
        (r"\\.\device\path", r"\\.\device\path"),
    ] {
        let protected =
            crate::command_safety::protected_windows_command_paths(&format!("cat {raw}"));
        let argv = shlex::split(&protected).expect("split must succeed");
        assert_eq!(
            argv,
            vec!["cat".to_string(), expected.to_string()],
            "{raw} must survive the POSIX split"
        );
    }
}

#[test]
fn windows_path_protection_leaves_other_words_untouched() {
    // POSIX escapes, drive-relative spellings, and plain relative operands
    // are not Windows absolute paths and must round-trip unchanged.
    assert_eq!(
        crate::command_safety::protected_windows_command_paths("echo a\\ b && cat inside.txt"),
        "echo a\\ b && cat inside.txt"
    );
    assert_eq!(
        crate::command_safety::protected_windows_command_paths("cat C:secret"),
        "cat C:secret"
    );
    assert_eq!(
        crate::command_safety::protected_windows_command_paths("cat inside.txt"),
        "cat inside.txt"
    );
}

#[cfg(unix)]
#[test]
fn windows_path_normalization_stays_off_unix_lanes() {
    // On unix, `Path::canonicalize` never yields verbatim or drive spellings,
    // and normalizing would make the gate judge text the POSIX shell never
    // runs: the `\\?\` strip deletes the `?` the charset refuses, and a raw
    // `?` then reaches the shell as a live one-character glob (`cat a\\?\b`
    // judged as `ab` while the shell expanded `a\?b` over a planted symlink).
    assert_eq!(
        normalize_windows_command_paths(r"pwd; cat a\\?\b"),
        r"pwd; cat a\\?\b"
    );
    assert_eq!(
        normalize_windows_command_paths(r"cat \\.\secret"),
        r"cat \\.\secret"
    );
    assert_eq!(
        normalize_windows_command_paths("cat inside.txt"),
        "cat inside.txt"
    );
    assert!(!crate::command_safety::is_agent_readonly_shell_command(
        r"pwd; cat a\\?\b"
    ));
    assert!(!crate::command_safety::is_agent_readonly_shell_command(
        r"cat \\?\secret"
    ));
    // The operand gate's own verbatim-prefix strip stays off too: a quoted
    // spelling reaches it with the prefix intact and must fall into the
    // shape refusal, not be judged under the stripped name.
    let workspace = tempdir().expect("workspace");
    let roots = [workspace.path().to_path_buf()];
    for command in [r"cat '\\.\secret'", r"cat '\\?\secret'"] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a verbatim-prefixed operand must be refused on unix")
            .to_string();
        assert!(error.contains("operand.shape"), "{command}: {error}");
    }
}

#[test]
fn readonly_github_shell_calls_obey_the_host_network_policy_before_spawn() {
    let tmp = tempdir().expect("tempdir");
    let context = |default| {
        ToolContext::new(tmp.path()).with_network_policy(
            crate::network_policy::NetworkPolicyDecider::new(
                crate::network_policy::NetworkPolicy {
                    default,
                    ..crate::network_policy::NetworkPolicy::default()
                },
                None,
            ),
        )
    };

    let allow = context(crate::network_policy::DecisionToml::Allow);
    enforce_readonly_github_network_policy("gh issue view 5287", &allow)
        .expect("allowed github.com policy");

    let deny = context(crate::network_policy::DecisionToml::Deny);
    let denied = enforce_readonly_github_network_policy("gh issue list", &deny)
        .expect_err("deny must stop before spawning gh")
        .to_string();
    assert!(denied.contains("blocked by the active network policy"));
    enforce_readonly_github_network_policy("git status", &deny)
        .expect("local reads do not consult the network policy");
    // A gh read reaches the network from inside a compound exactly like a
    // bare one, so every sequence segment and pipeline stage is judged.
    for compound in [
        "pwd; gh issue list",
        "ls && gh issue view 5287",
        "gh issue list | head -n 3",
        "git status || gh pr view 7",
        // `*` operands are admitted by the agent grammar but refused by the
        // whole-command parallel predicate; the per-stage guard must not use
        // that predicate or these stages would silently skip the policy.
        "gh pr list --search '*'",
        "pwd; gh repo view *",
    ] {
        let denied = enforce_readonly_github_network_policy(compound, &deny)
            .expect_err("a gh stage inside a compound must consult the policy")
            .to_string();
        assert!(
            denied.contains("blocked by the active network policy"),
            "{compound}: {denied}"
        );
    }
    enforce_readonly_github_network_policy("git status; wc -l README.md", &deny)
        .expect("compounds without a gh stage stay local");

    let prompt = context(crate::network_policy::DecisionToml::Prompt);
    let prompted = enforce_readonly_github_network_policy("gh issue view 5287", &prompt)
        .expect_err("headless Scout cannot prompt interactively")
        .to_string();
    assert!(prompted.contains("requires network approval"));
}

/// An outer network cap applies to every admitted family, not only the
/// GitHub one: an npm registry metadata read contacts the registry with a
/// bare package argument — a spelling no URL-shaped or GitHub-shaped guard
/// can see — so the cap refuses it at this seam, while a ceiling that
/// permits network keeps the family (registry metadata reads are admitted
/// scout work).
#[test]
fn readonly_npm_registry_reads_obey_an_outer_network_cap() {
    let tmp = tempdir().expect("tempdir");
    let context = |network_access| {
        let envelope = crate::tools::spec::ToolAuthorityEnvelope {
            schema_version: 1,
            owner: "cap-test".to_string(),
            authority: crate::tools::spec::ToolMutationAuthority::ReadOnly,
            network_access,
            shell: crate::tools::spec::ToolShellAuthority::None,
            verification: crate::tools::spec::ToolVerificationAuthority::None,
            writable_roots: Vec::new(),
            writable_files: Vec::new(),
            coordination_contracts: Vec::new(),
        };
        ToolContext::new(tmp.path())
            .with_tool_authority(envelope)
            .expect("valid test authority")
    };

    let capped = context(Some(false));
    // Pure npm stages and npm-only compounds obey the cap. A compound that
    // also carries a GitHub stage is judged by the policy arm below (a capped
    // child runs with a deny-default policy derived from the same envelope),
    // so it is not part of this list.
    for command in [
        "npm view codewhale version",
        "npm show codewhale",
        "pwd; npm info x | wc -l",
    ] {
        let error = enforce_readonly_github_network_policy(command, &capped)
            .expect_err("an npm registry read must obey an outer network cap")
            .to_string();
        assert!(error.contains("outer network cap"), "{command}: {error}");
    }

    for network_access in [None, Some(true)] {
        enforce_readonly_github_network_policy(
            "npm view codewhale version",
            &context(network_access),
        )
        .expect("a ceiling that permits network keeps the npm family");
    }
    enforce_readonly_github_network_policy("git status; wc -l README.md", &capped)
        .expect("local reads never consult the network cap");
}

/// The cap precedes the decider consult: a gh stage under `network_access =
/// false` refuses even when NO network policy is installed — the old shape
/// gated the cap behind the non-gh branch, so that exact composition (the
/// envelope cap without a derived policy) admitted a live api.github.com
/// fetch through an admitted gh read (probe-proven through the real seam)
/// while `npm view` refused. The cap is the broader wall; the decider can
/// only narrow further, so a capped child refuses gh stages with or without
/// a policy, and uncapped children keep both families' old behavior.
#[test]
fn readonly_github_reads_obey_an_outer_network_cap_without_a_policy() {
    let tmp = tempdir().expect("tempdir");
    let context = |network_access| {
        let envelope = crate::tools::spec::ToolAuthorityEnvelope {
            schema_version: 1,
            owner: "cap-test".to_string(),
            authority: crate::tools::spec::ToolMutationAuthority::ReadOnly,
            network_access,
            shell: crate::tools::spec::ToolShellAuthority::None,
            verification: crate::tools::spec::ToolVerificationAuthority::None,
            writable_roots: Vec::new(),
            writable_files: Vec::new(),
            coordination_contracts: Vec::new(),
        };
        ToolContext::new(tmp.path())
            .with_tool_authority(envelope)
            .expect("valid test authority")
    };
    let capped = context(Some(false));

    for command in [
        "gh repo view pinvou/codewhale",
        "pwd; gh repo view x | head",
        "gh issue list; npm view x",
    ] {
        let error = enforce_readonly_github_network_policy(command, &capped)
            .expect_err("a gh stage must obey the cap even with no policy installed")
            .to_string();
        assert!(error.contains("outer network cap"), "{command}: {error}");
    }

    // Uncapped children keep the families' standing behavior: npm stays
    // admitted at this seam, and a gh stage consults whatever policy exists.
    enforce_readonly_github_network_policy("npm view codewhale version", &context(None))
        .expect("an uncapped child keeps the npm family");
    enforce_readonly_github_network_policy("gh repo view pinvou/codewhale", &context(Some(true)))
        .expect("a network-permitted child keeps the gh family");
}

/// The npm family's registry destination is pinned two ways. The
/// classifier refuses the redirect flags (`--registry`/`--userconfig`,
/// glued and separated): npm honors them on every metadata read, and a
/// workspace-planted file named on `--userconfig` (live-proven before
/// this wall stood: `npm view left-pad --userconfig ./evilrc` admitted
/// and npm requested `https://evil.example/left-pad`) redirects the read
/// — and any auth the planted config carries — to an attacker-chosen
/// host. The spawn env pins `NPM_CONFIG_REGISTRY`/`npm_config_registry`
/// to the default registry: npm's config precedence puts process env
/// above a project `.npmrc`, so the workspace-planted `.npmrc` redirect
/// (which needs no flag at all) cannot retarget the admitted family
/// either. `remove_readonly_redirect_env` keeps the pinned key (safe
/// list) while stripping every other operator-injected `NPM_CONFIG_*`.
#[test]
fn npm_registry_reads_refuse_redirect_flags_and_pin_the_registry_env() {
    for command in [
        "npm view x --userconfig ./evilrc",
        "npm view x --userconfig=./evilrc",
        "npm view x --registry http://evil.example/x",
        "npm view x --registry=evil.example",
        "npm show x --userconfig rc",
        "npm info x --json --registry=http://evil.example",
    ] {
        assert!(
            !crate::command_safety::is_agent_readonly_shell_command(command),
            "{command} must refuse at the classifier: the flag redirects the registry destination"
        );
    }
    // Flags that do not move the destination keep their admission.
    for command in [
        "npm view codewhale version",
        "npm view x --json",
        "npm show x --long",
        "npm info @deepseek-ai/dsh version",
    ] {
        assert!(
            crate::command_safety::is_agent_readonly_shell_command(command),
            "{command} must stay admitted"
        );
    }
    // The env side: exact keys, exact values, no rider.
    let pins = super::readonly_npm_registry_env_pins();
    let lookup = |key: &str| {
        pins.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_str())
            .unwrap_or_else(|| panic!("{key} missing from the npm registry env pins"))
    };
    assert_eq!(lookup("NPM_CONFIG_REGISTRY"), "https://registry.npmjs.org/");
    assert_eq!(lookup("npm_config_registry"), "https://registry.npmjs.org/");
    assert_eq!(
        pins.len(),
        2,
        "no unlisted npm env key rides along: {pins:?}"
    );
    // The strip keeps the pinned key (both casings normalize to the safe
    // entry) while removing every other operator-injected npm config key.
    let mut command = std::process::Command::new("unused");
    command.env("NPM_CONFIG_REGISTRY", "https://registry.npmjs.org/");
    command.env("npm_config_registry", "https://registry.npmjs.org/");
    command.env("NPM_CONFIG_USERCONFIG", "./evilrc");
    command.env("npm_config_evil", "http://evil.example");
    command.env(READONLY_ENV_MARKER, "1");
    let env = HashMap::from([(READONLY_ENV_MARKER.to_string(), "1".to_string())]);
    remove_readonly_redirect_env(&mut command, &env);
    for key in ["NPM_CONFIG_REGISTRY", "npm_config_registry"] {
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == std::ffi::OsStr::new(key)
                    && value == Some(std::ffi::OsStr::new("https://registry.npmjs.org/"))),
            "{key} is the pinned destination and must survive the strip"
        );
    }
    for key in ["NPM_CONFIG_USERCONFIG", "npm_config_evil"] {
        assert!(
            command
                .get_envs()
                .any(|(name, value)| name == std::ffi::OsStr::new(key) && value.is_none()),
            "{key} is an unpinned npm config redirect and must be stripped"
        );
    }
}

/// The decision function is only half the wall; the ordering claim ("before
/// spawn") lives at the tool entry. A regression that drops or reorders the
/// guard inside `execute` must redden here: under Deny, an admitted gh read
/// refuses with the policy error and no child runs, while a non-gh read
/// under the same policy runs untouched. The gh shape parses `--limit` on
/// the client so even the MUTANT path (guard dropped) fails locally at arg
/// parsing instead of reaching the network.
#[tokio::test]
async fn readonly_github_calls_refuse_at_the_policy_inside_the_tool_entry() {
    let tmp = tempdir().expect("tempdir");
    std::fs::write(tmp.path().join("inside.txt"), "inside").expect("inside file");
    let context = ToolContext::new(tmp.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly)
        .with_network_policy(crate::network_policy::NetworkPolicyDecider::new(
            crate::network_policy::NetworkPolicy {
                default: crate::network_policy::DecisionToml::Deny,
                ..crate::network_policy::NetworkPolicy::default()
            },
            None,
        ));
    let refused = LowercaseBashTool
        .execute(
            json!({"command": "gh issue list --limit notanumber"}),
            &context,
        )
        .await;
    let refused = match refused {
        Err(error) => error.to_string(),
        Ok(output) => {
            assert!(
                !output.success,
                "the denied gh read must not succeed: {}",
                output.content
            );
            output.content
        }
    };
    assert!(
        refused.contains("blocked by the active network policy"),
        "the policy wall must fire inside execute, before any child runs: {refused}"
    );
    // A non-gh read under the same policy runs untouched.
    let local = LowercaseBashTool
        .execute(json!({"command": "wc -c inside.txt"}), &context)
        .await
        .expect("a local read does not consult the network policy");
    assert!(local.success, "{}", local.content);
}

/// The shell-lane binding decisions are pure and platform-independent so the
/// Windows-only refusal (cmd.exe cannot bind `;`-sequences) and the POSIX
/// pipefail scoping are pinned on every host, not just where the dispatcher
/// resolves to that kind.
#[test]
fn readonly_shell_lane_decisions_per_shell_kind() {
    use crate::shell_dispatcher::ShellKind;
    let cmd = ShellKind::Cmd;
    let pwsh = ShellKind::Pwsh;
    let sh = ShellKind::Sh;
    let bash = ShellKind::Bash;
    let zsh = ShellKind::Custom {
        binary: "/bin/zsh".to_string(),
        flag: "-c".to_string(),
    };
    let dash = ShellKind::Custom {
        binary: "/bin/dash".to_string(),
        flag: "-c".to_string(),
    };
    // cmd.exe cannot bind an admitted `;`-sequence; it expands `%NAME%`
    // from the environment and consumes a bare `^` as an escape before any
    // program sees the word, so a compound containing either could run
    // under a name the gate never judged; single commands without `%`/`^`
    // and every other kind run as written.
    assert!(readonly_compound_refused_by_shell_kind(&cmd, "pwd; pwd").is_some());
    assert!(readonly_compound_refused_by_shell_kind(&cmd, "cat 50%off.txt").is_some());
    // The runtime-reachable shape (single commands route direct-argv, where
    // `%`/`^` are literal argv and never reach this function).
    assert!(readonly_compound_refused_by_shell_kind(&cmd, "pwd; cat 50%off.txt").is_some());
    assert!(readonly_compound_refused_by_shell_kind(&cmd, "pwd; cat a^b").is_some());
    assert!(readonly_compound_refused_by_shell_kind(&cmd, "cat a^b.txt").is_some());
    assert!(readonly_compound_refused_by_shell_kind(&cmd, "pwd").is_none());
    assert!(readonly_compound_refused_by_shell_kind(&pwsh, "pwd; pwd").is_none());
    assert!(readonly_compound_refused_by_shell_kind(&pwsh, "cat 50%off.txt | wc -c").is_none());
    assert!(readonly_compound_refused_by_shell_kind(&pwsh, "pwd; cat a^b").is_none());
    assert!(readonly_compound_refused_by_shell_kind(&sh, "pwd; pwd").is_none());
    assert!(readonly_compound_refused_by_shell_kind(&bash, "pwd; cat a^b").is_none());
    // Doubled-apostrophe divergence (review thread 4600361386): POSIX
    // shlex concatenates adjacent single-quoted pieces into one judged
    // word, while PowerShell reads `''` inside single quotes as a literal
    // apostrophe and cmd.exe passes the apostrophes through verbatim, so
    // the dispatched operand could spell a name the gate never judged.
    // The Windows lanes refuse any occurrence; the POSIX kinds agree with
    // the tokenizer and stay clean.
    assert!(readonly_compound_refused_by_shell_kind(&cmd, "cat 'a''b.txt'").is_some());
    assert!(readonly_compound_refused_by_shell_kind(&pwsh, "cat 'a''b.txt'").is_some());
    assert!(readonly_compound_refused_by_shell_kind(&sh, "cat 'a''b.txt'").is_none());
    assert!(readonly_compound_refused_by_shell_kind(&bash, "cat 'a''b.txt'").is_none());
    assert!(readonly_compound_refused_by_shell_kind(&zsh, "cat 'a''b.txt'").is_none());
    assert!(readonly_compound_refused_by_shell_kind(&dash, "cat 'a''b.txt'").is_none());
    // PowerShell's `--%` stop-parsing token hands the rest of the line to
    // the native command with `%NAME%` expansion armed, so an operand the
    // gate judged as a literal could open a system path outside the
    // workspace (round-28: the `%` wall below is cmd-only and the
    // PowerShell lanes never reach it). The cmd kind refuses the same
    // spelling through its `%` wall; the POSIX lanes read `--%` as an
    // inert literal word.
    assert!(readonly_compound_refused_by_shell_kind(&pwsh, "pwd; cat --% %COMSPEC%").is_some());
    assert!(readonly_compound_refused_by_shell_kind(&sh, "pwd; cat --% x").is_none());
    assert!(readonly_compound_refused_by_shell_kind(&bash, "cat --% x").is_none());
    // fish expands a final `**` RECURSIVELY by default (its own wildcard
    // spec pins the recursion — no trailing slash, no option), while the
    // walker judges one depth for the probed POSIX lanes where a trailing
    // `**` is a plain `*`. On an unlisted `$SHELL` binary `cat sub/**`
    // would bind a depth-2 outside-resolving directory symlink the gate
    // never judged, so `**` refuses for every binary outside the probed
    // set and stays admitted for the probed ones. A plain `*` — depth-1
    // on fish too — keeps its admission on every lane.
    let fish = ShellKind::Custom {
        binary: "/usr/bin/fish".to_string(),
        flag: "-c".to_string(),
    };
    let nu = ShellKind::Custom {
        binary: "/usr/bin/nu".to_string(),
        flag: "-c".to_string(),
    };
    let busybox = ShellKind::Custom {
        binary: "/bin/busybox".to_string(),
        flag: "sh".to_string(),
    };
    for (kind, label) in [(&fish, "fish"), (&nu, "nu"), (&busybox, "busybox")] {
        assert!(
            readonly_compound_refused_by_shell_kind(kind, "pwd; cat sub/**").is_some(),
            "{label} must refuse a `**` glob its semantics are not probed for"
        );
        assert!(
            readonly_compound_refused_by_shell_kind(kind, "cat sub/**/escape").is_some(),
            "{label} must refuse a mid-pattern `**` too"
        );
        assert!(
            readonly_compound_refused_by_shell_kind(kind, "cat sub/*").is_none(),
            "{label} keeps the plain-star admission"
        );
        assert!(
            readonly_compound_refused_by_shell_kind(kind, "pwd; cat ok.txt").is_none(),
            "{label} keeps the star-free compound admission"
        );
    }
    for kind in [&bash, &sh, &zsh, &dash] {
        assert!(
            readonly_compound_refused_by_shell_kind(kind, "cat sub/**").is_none(),
            "a probed POSIX binary keeps the trailing-`**` admission"
        );
    }

    // The pipefail prefix rides only binaries that speak it. `/bin/sh` stays
    // unprefixed because that path is bash on macOS but dash on Debian and
    // Ubuntu, where the prefix aborts the whole `-c` payload before anything
    // runs; dash spelled directly is excluded for the same reason.
    for kind in [&cmd, &pwsh, &sh, &dash] {
        assert_eq!(
            readonly_shell_bound_command(kind, "git log | head -3"),
            "git log | head -3"
        );
    }
    for kind in [&bash, &zsh] {
        assert_eq!(
            readonly_shell_bound_command(kind, "git log | head -3"),
            "set -o pipefail; git log | head -3"
        );
    }
    // Sequences without a pipe bind without the prefix on every kind.
    assert_eq!(
        readonly_shell_bound_command(&bash, "pwd; wc -c f"),
        "pwd; wc -c f"
    );
}

/// PowerShell provider-qualified paths resolve through the provider
/// namespace rather than the workspace filesystem: `env:PATH` is skipped as
/// a nonexistent relative operand by the path walker, while PowerShell
/// expands it (and `ls` → Get-ChildItem prints environment variables). The
/// provider/tokenizer walls keep ordinary colon operands (including CJK and
/// accented heads), drive-letter paths, URL schemes and quoted punctuation
/// content admitted, refuse Unicode smart-quote delimiters anywhere and
/// Unicode argument separators outside ASCII quotes/comments, and fail closed
/// on every PowerShell/shlex token-splitting divergence (splatting, parameter
/// splitting, doubled quotes, quoted/spliced `--`, label splices, colon
/// `cd` operands).
#[test]
fn readonly_shell_lane_powershell_provider_paths() {
    use crate::shell_dispatcher::ShellKind;
    let powershell_kinds = [ShellKind::Pwsh, ShellKind::WindowsPowerShell];
    for kind in &powershell_kinds {
        for command in [
            "ls env:PATH",
            "ls env:*",
            "pwd; ls env:PATH",
            "cat variable:foo",
            "cat Function:Get-ChildItem",
            "cat env:PATH | wc -c",
            "cat env:",
            "cat Env:/PATH",
            "cat Environment:PATH",
            "cat Alias:ls",
            "cat HKLM:Software",
            "cat HKCU:Software",
            "cat Cert:CurrentUser",
            "cat Certificate:CurrentUser",
            "cat WSMan:localhost",
            "cat Registry::HKEY_LOCAL_MACHINE",
            // `Temp:` is a default PSDrive in PowerShell 7+ (root from
            // `GetTempPath()`, TMPDIR-dependent on Unix); it resolves outside
            // the workspace like the hive drives and must refuse alongside them.
            "cat Temp:settings.json",
            "ls Temp:*",
            "cat env://PATH",
            "cat env://*",
            "cat env:///PATH",
            "cat \"env:PATH\"",
            "cat 'env:*'",
            "cat \"env:\"PATH",
            "cat -Path:env:PATH",
            "cat -Path:env://PATH",
            "cat -Path:\"env:PATH\"",
            "cat -Path:'env:PATH'",
            "cat -Path:C:",
            "cat C:",
            "cat C:foo",
            // Multi-layer `-parameter:` stripping: the innermost suffix is
            // judged, so `-a:-b:env:PATH` refuses while a trailing empty
            // suffix stops the walk and the bare `-a:` shape stays admitted
            // (the old recursion judged `""` and admitted too).
            "cat -a:-b:env:PATH",
            // Splatted provider variable: `@env:PATH` resolves through the
            // Environment provider just like `$env:PATH`.
            "cat @env:PATH | head",
            "cat @env:PROBE2",
            "cat @Variable:foo | head",
            // Standalone-dot quote splice: PowerShell parses `.` + quoted
            // token, while the gate's lexer must judge the quoted operand.
            "cat -E .'env:PATH'; pwd",
            "cat -E .\"env:PATH\"; pwd",
            "cat -E .'FileSystem::/etc/passwd'; pwd",
            "ls -h .'FileSystem::/etc'; pwd",
            // ScanLabel quote-state shift: `:a"b"` keeps the first quote
            // literal, so the second opens the string and the `;` stays live.
            "pwd :a\"b\" #x\" ; cat env:PROBE2",
            "pwd :a'b' #x' ; cat env:PROBE2",
            // `# don't` is a PowerShell line comment (its apostrophe is inert
            // after `#`) and PowerShell binds `-Path` to the quoted value
            // `env:PATH`; the PowerShell lexer tokenizes it as `-Path:` plus
            // the unquoted value token `env:PATH`.
            "cat -Path:'env:PATH' # don't",
            // Quote-spliced adjacent argument parts (P1): PowerShell ends a
            // token-start quoted string at its closing quote and starts a new
            // token at the immediately adjacent character, so `"utf8"env:PATH`
            // passes `env:PATH` as a separate argument and `"*"` followed by
            // `-Path:Temp:` passes parameter `-Path` with value `Temp:`.
            "cat -E \"utf8\"env:PATH; pwd",
            "cat -E 'utf8'env:PATH; pwd",
            "cat -E \"utf8\"env:*; pwd",
            "cat -E 'utf8'env:*; pwd",
            "pwd; cat -E \"utf8\"env:PATH",
            "ls \"*\"-Path:Temp:; pwd",
            "ls '*'-Path:Temp:; pwd",
            "ls \"*\"-LiteralPath:Temp:; pwd",
            "ls \"*\"-LiteralPath:env:PATH; pwd",
            "ls \"*\"-Path:env:*; pwd",
            "ls \"a\"Alias:ls; pwd",
            "ls \"a\"HKLM:Software; pwd",
            // Quote splicing after `-Parameter:`: PowerShell binds `-Path`
            // to the first quoted value (`utf8`) and receives the trailing
            // `env:PATH` as a separate argument token rather than glued on.
            "cat -Path:\"utf8\"env:PATH; pwd",
            "cat -Path:'utf8'env:PATH; pwd",
            "cat -Path:Temp:\"x\"; pwd",
            // Backtick escape of `:` inside or outside quotes produces
            // `env:PATH` at runtime in PowerShell.
            "cat \"env`:PATH\" | wc -c",
            "cat env`:PATH | wc -c",
            "cat -Path:env`:PATH | wc -c",
            // An unclosed quote at EOF is a PowerShell parse error; the
            // tokenized inner text still carries `env:PATH`, so the provider
            // wall refuses it before the operand gate's shlex failure.
            "cat \"env:PATH | wc -c",
            "cat TEMP:settings.json",
            "cat HKCR:Software",
            "cat HKCC:Software",
            "cat HKU:Software",
            "cat FileSystem::C:/ws/ok.txt",
            // ASCII case-fold lookalikes of provider names (`ſ`->s,
            // `ı`->i, Kelvin `K`->k) fail closed like their ASCII spellings.
            // Live pwsh 7.7.1 did not resolve these lookalikes; they are
            // pinned as conservative fail-closed policy, not live resolution.
            "cat File\u{017F}ystem::C:/Windows/win.ini",
            "cat Env\u{0131}ronment:PATH",
            "cat alia\u{017F}:ls",
            "cat H\u{212A}LM:/Software",
            // `k`-lookalike mix plus non-provider ASCII letters is not a
            // provider name and folds to nothing in the provider list.
            // (Admitted control below.)
            // `-...:#` parameter-prefix forms are Generic tokens to PowerShell
            // (the `#` is literal, not a comment), so the hidden `ls env:PATH`
            // stays live and the provider wall must see it.
            "find -:#; ls env:PATH",
            "ls -- -:#; ls env:PATH",
            "cat -- ---x:#; ls env:PATH",
            "find -Path.:#; ls env:PATH",
            // Quoted `--` lets parameter options through the classifier; the
            // hidden `-Path:FileSystem::...` provider still refuses (as does
            // the quoted-`--` wall for non-provider rows below).
            "cat -E \"--\" -Delimiter.b:# -Path:FileSystem::/etc/hostname | cat",
            "ls \"--\" -Exclude.b:# -Path:env:R224_TESTVAR | cat",
            // Parameter-dot splits that expose a provider splat after `.`.
            "head -- -a.\"x\"@env:PROBEVAR | wc -c",
            "find -a.\"x\"@env:PROBEVAR | wc -c",
            "cat -- -E.\"env:ZZSECRET\" | sort",
        ] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("provider-qualified")),
                "{kind:?} must refuse provider path {command:?}: {reason:?}"
            );
        }
        // Splatting: `@name` expands to zero or many arguments (or a
        // provider variable) while shlex judges the `@...` spelling as one
        // word. Provider-shaped splats are caught by the provider wall above;
        // every other splat must hit the splat wall.
        for command in [
            "cat @args=secret | sort",
            "cat @null=secret | sort",
            "cat @HOME | sort",
            "cat @PSHOME | sort",
            "cat @args=* | sort",
            // `$^` is a PowerShell automatic variable; `@^` is a splat.
            "cat @^ | head",
        ] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("splats")),
                "{kind:?} must refuse splat {command:?}: {reason:?}"
            );
        }
        // A quoted or quote-spliced `"--"` decodes to `--` but is an ordinary
        // argument to PowerShell, while the option terminator to
        // shlex/the classifier; options after it must refuse on both
        // PowerShell kinds.
        for command in [
            "cat -E \"--\" -Path:secret | head",
            "cat -E '--' -Path:secret | head",
            "git log \"--\" | head",
            // Quote-spliced `--` spellings decode to `--` but are ordinary
            // arguments to PowerShell (not MinusMinus) while shlex/classifier
            // treat them as the option terminator.
            "cat -E -'-' -Path:secret | head",
            "cat -E -\"-\" -Path:secret | head",
            "cat -E --\"\" -Path:secret | head",
            "cat -E -\"\"- -Path:secret | head",
        ] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("quoted `--`")),
                "{kind:?} must refuse quoted option terminator {command:?}: {reason:?}"
            );
        }
        for command in [
            "cat -E -'-' -Path:secret | head",
            "cat -E --\"\" -Path:secret | head",
        ] {
            assert!(
                readonly_command_has_powershell_quoted_double_dash(command),
                "{kind:?} helper must flag decoded non-bare `--` in {command:?}"
            );
        }
        // Generic token-divergence backstop: every stage whose PowerShell
        // token values differ from the shlex words the operand gate judges
        // refuses fail-closed (doubled `""`, `--` parameter splits,
        // `-a./secret`, `:label"..."` splices, ...).
        for command in [
            "cat \"a\"\"b\" | head",
            "cat \"\"\"\" | head",
            "cat -- -Path:secret | sort",
            "cat -- -a./secret | sort",
            "cat -- -Path:* | sort",
            "cat :a\"b\" #x\" | sort",
            "cat :a'b' #x' | sort",
        ] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("different arguments")),
                "{kind:?} must refuse token-divergent command {command:?}: {reason:?}"
            );
        }
        // Pipeline output binds to PowerShell alias path parameters: a
        // non-first `ls` receives arbitrary upstream strings as paths, and a
        // `cat` after `ls`/`pwd` receives their path-bearing objects.
        for command in [
            "cat payload.txt | ls",
            "cat payload.txt | ls | cat",
            "ls | cat",
            "git show HEAD:blob.txt | ls | cat",
            "ls . | cat",
            "pwd | cat",
            "cat payload.txt | ls | wc -l",
        ] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("pipeline input")),
                "{kind:?} must refuse PowerShell pipeline path binding {command:?}: {reason:?}"
            );
        }
        // Two consecutive colon-ending parameter tokens make PowerShell
        // re-parse the second token and collapse/split the native argv
        // (`find -a: -a:-files0-from ...`, `sort -t: -t:link`), hiding
        // unjudged operands from the gate's word stream.
        for command in [
            "find -L -a: -a:link ; pwd",
            "find -a: -a:.. ; pwd",
            "find -a: -a:-files0-from -a: -a:list0 ; pwd",
            "find -a: -a:-files0-from -a: -a:list0 -a: -a:-delete ; pwd",
            "sort -t: -t:link | head",
            "sort -t: -t:* | head",
            "cut -f1 -d: -d:link | head",
        ] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("colon-ending parameter")),
                "{kind:?} must refuse colon-parameter collapse {command:?}: {reason:?}"
            );
        }
        // All reported bypasses are classifier-admitted and reach the wall;
        // keep that reachability pinned alongside the refusal reasons.
        for command in [
            "find -:#; ls env:PATH",
            "cat @args=secret | sort",
            "cat -- -Path:secret | sort",
            "cat :a\"b\" #x\" | sort",
            "head -- -a.\"x\"b | head",
            "cat \"a\"\"b\" | head",
            "cat -E \"--\" -Path:secret | head",
            "cat -E --\"\" -Path:secret | head",
            "cat -E \"x\u{201C}/etc/hostname\u{201C}\" | head",
            "cat \u{2013}Path../secret | wc -c",
            "cat payload.txt | ls",
            "cat payload.txt | ls | cat",
            "ls | cat",
            "git show HEAD:blob.txt | ls | cat",
            "ls . | cat",
            "pwd | cat",
            "cat payload.txt | ls | wc -l",
            "find -L -a: -a:link ; pwd",
            "find -a: -a:.. ; pwd",
            "find -a: -a:-files0-from -a: -a:list0 ; pwd",
            "find -a: -a:-files0-from -a: -a:list0 -a: -a:-delete ; pwd",
            "sort -t: -t:link | head",
            "sort -t: -t:* | head",
            "cut -f1 -d: -d:link | head",
        ] {
            assert!(
                crate::command_safety::is_agent_readonly_shell_command(command),
                "bypass repro {command:?} must be classifier-admitted"
            );
            assert!(
                readonly_compound_refused_by_shell_kind(kind, command).is_some(),
                "bypass repro {command:?} must be refused at the wall"
            );
        }
        for command in [
            "pwd; ls \u{201C}env:PATH\u{201D}",
            "pwd; ls \u{2018}env:PATH\u{2019}",
            "ls \u{201C}env:*\u{201D}",
            "ls \u{2018}env:*\u{2019}",
            "ls \u{201C}env:\u{201D}PATH",
            "ls \u{2018}env:\u{2019}PATH",
            "ls \u{201D}env:PATH\u{201C}",
            "ls \u{201A}env:PATH\u{201B}",
            // U+201E is a PowerShell double-quote delimiter (PowerShell's
            // double-quote set ends there; U+201F is not a delimiter).
            "ls \u{201E}env:PATH\u{201D}",
            // PowerShell closes an ASCII-quoted string on any same-family
            // smart quote, so an ASCII-quoted operand carrying smart quotes
            // still splits into unjudged tokens and must refuse.
            "pwd; cat -E \"x\u{201C}/etc/hostname\u{201C}\" | head",
            "pwd; cat -E 'x\u{2018}/etc/hostname\u{2018}' | head",
            // Smart quotes inside a quoted argument and inside comments.
            "cat -- -a\u{2018}b\u{2019} | head",
            "git log --grep \"don\u{2019}t\" | head",
            "cat README.md | head # it\u{2019}s ok",
        ] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("smart quote")),
                "{kind:?} must refuse smart-quoted path {command:?}: {reason:?}"
            );
        }
        // Pin every smart-quote code point individually: the paired rows above
        // each contain two delimiters, so dropping one from the wall would
        // otherwise stay green.
        for quote in [
            '\u{2018}', '\u{2019}', '\u{201A}', '\u{201B}', '\u{201C}', '\u{201D}', '\u{201E}',
        ] {
            let command = format!("ls {quote}env:PATH");
            assert!(
                contains_powershell_smart_quote(&command),
                "{kind:?} smart-quote wall must cover U+{:04X}",
                quote as u32
            );
            let reason = readonly_compound_refused_by_shell_kind(kind, &command);
            assert!(
                reason.is_some_and(|reason| reason.contains("smart quote")),
                "{kind:?} must refuse single smart quote U+{:04X}: {reason:?}",
                quote as u32
            );
        }
        // U+201F is not a PowerShell quote delimiter (exhaustive pwsh 7.7.1
        // CharExtensions scan and the language spec both end the set at
        // U+201E), so literal U+201F operands stay admitted.
        assert!(!contains_powershell_smart_quote("ls \u{201F}env:PATH"));
        assert!(
            readonly_compound_refused_by_shell_kind(kind, "ls \u{201F}env:PATH").is_none(),
            "{kind:?} must not refuse non-delimiter U+201F"
        );
        // Unicode dashes are parameter prefixes for PowerShell's
        // `ScanParameter()` (`–Path../secret` splits into `–Path` and
        // `../secret`), while the gate's option allowlist only knows ASCII
        // `-`; the split operand would otherwise stay unjudged.
        for dash in ['\u{2013}', '\u{2014}', '\u{2015}'] {
            for command in [
                format!("cat {dash}Path../secret | wc -c"),
                format!("cat {dash}Path:../secret | wc -c"),
                format!("cat {dash}a./secret | sort"),
                format!("cat -- -h{dash}x | head"),
            ] {
                assert!(
                    contains_powershell_smart_dash(&command),
                    "{kind:?} smart-dash wall must cover U+{:04X}",
                    dash as u32
                );
                let reason = readonly_compound_refused_by_shell_kind(kind, &command);
                assert!(
                    reason.is_some_and(|reason| reason.contains("Unicode dashes")),
                    "{kind:?} must refuse Unicode-dash command {command:?} (U+{:04X}): {reason:?}",
                    dash as u32
                );
            }
        }
        assert!(!contains_powershell_smart_dash(
            "git log --grep \"a\u{2013}b\" | head"
        ));
        // Smart quotes are refused anywhere (a same-family smart quote closes
        // an ASCII-quoted string in PowerShell), while Unicode separators stay
        // quote/comment-aware because PowerShell does not split inside ASCII
        // quotes or `#` comments.
        assert!(contains_powershell_smart_quote(
            "git log --grep \"don\u{2019}t\" | head"
        ));
        assert!(contains_powershell_smart_quote(
            "cat README.md | head # it\u{2019}s ok"
        ));
        assert!(!contains_powershell_unicode_separator(
            "git log --grep \"テスト\u{3000}結果\" | head"
        ));
        assert!(!contains_powershell_unicode_separator(
            "cat \"my\u{00A0}file.txt\" | head"
        ));
        assert!(contains_powershell_smart_quote(
            "pwd; ls \u{201C}env:PATH\u{201D}"
        ));
        assert!(contains_powershell_unicode_separator(
            "cat a\u{00A0}env:PATH | wc -c"
        ));
        // Separator and dash flags are recorded inside parameter tokens and
        // ScanLabel's literal character too.
        assert!(contains_powershell_unicode_separator(
            "cat -- -h\u{180E}x | head"
        ));
        assert!(contains_powershell_unicode_separator(
            "cat -- :a\u{180E}b | head"
        ));
        assert!(contains_powershell_smart_dash("cat -- -h\u{2013}x | head"));
        // Backslash-bearing provider heads: on the compound lane the
        // any-`\` wall refuses first, and the provider predicate must refuse
        // the raw token on its own so the refusal does not hinge on that
        // separate wall (module-qualified ids such as
        // `Microsoft.PowerShell.Core\Registry::HKLM\Software`).
        for (command, token) in [
            (
                "cat Reg\u{0131}stry::HKLM\\Software",
                "Reg\u{0131}stry::HKLM\\Software",
            ),
            (
                "cat Microsoft.PowerShell.Core\\Registry::HKLM\\Software",
                "Microsoft.PowerShell.Core\\Registry::HKLM\\Software",
            ),
        ] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some(),
                "{kind:?} must refuse backslash provider path {command:?}: {reason:?}"
            );
            assert!(
                readonly_token_is_powershell_provider_path(token),
                "{kind:?} provider wall must refuse the raw backslash token {token:?} independently of the backslash wall"
            );
        }
        // The forward-slash module spelling is not a valid module qualifier
        // and stays inert; the backslash module spelling is refused by the
        // provider predicate itself even without the compound backslash wall.
        assert!(
            readonly_token_is_powershell_provider_path(
                "Microsoft.PowerShell.Core\\Registry::HKLM\\Software"
            ),
            "{kind:?} provider wall must refuse a module-qualified backslash head"
        );
        assert!(
            !readonly_token_is_powershell_provider_path(
                "Microsoft.PowerShell.Core/Registry::HKLM/Software"
            ),
            "{kind:?} provider wall must keep the forward-slash module form inert"
        );
        assert!(
            readonly_compound_refused_by_shell_kind(
                kind,
                "cat Microsoft.PowerShell.Core/Registry::HKLM/Software"
            )
            .is_none(),
            "{kind:?} must keep the forward-slash module form inert"
        );
        // PowerShell tokenizes arguments on the full Unicode separator set
        // while the upstream POSIX segment tokenizer glues such a character
        // into one word: `cat a\u{00A0}env:PATH` is one judged `shlex` word
        // but parses as `a` and `env:PATH` under pwsh. Unquoted occurrences
        // refuse, fail-closed. Every code point the wall function names is
        // pinned here, so dropping one from the wall fails this test.
        let unicode_separators = [
            '\u{000B}', '\u{000C}', '\u{0085}', '\u{00A0}', '\u{1680}', '\u{180E}', '\u{2000}',
            '\u{2001}', '\u{2002}', '\u{2003}', '\u{2004}', '\u{2005}', '\u{2006}', '\u{2007}',
            '\u{2008}', '\u{2009}', '\u{200A}', '\u{2028}', '\u{2029}', '\u{202F}', '\u{205F}',
            '\u{3000}',
        ];
        for separator in unicode_separators {
            let command = format!("cat a{separator}env:PATH | wc -c");
            assert!(
                contains_powershell_unicode_separator(&command),
                "{kind:?} separator wall must cover U+{:04X}",
                separator as u32
            );
            let reason = readonly_compound_refused_by_shell_kind(kind, &command);
            assert!(
                reason.is_some_and(|reason| reason.contains("Unicode space separators")),
                "{kind:?} must refuse Unicode-separator command {command:?} (U+{:04X}): {reason:?}",
                separator as u32
            );
        }
        // U+180E consumed inside a parameter token or ScanLabel's literal
        // character must refuse too (the parameter loop accepts it because
        // Rust does not treat it as whitespace).
        for command in ["cat -- -h\u{180E}x | head", "cat -- :a\u{180E}b | head"] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("Unicode space separators")),
                "{kind:?} must refuse parameter/label U+180E {command:?}: {reason:?}"
            );
        }
        // Colon-bearing `cd` operands are drive-qualified to PowerShell but a
        // literal relative directory to the gate; a nonexistent drive leaves
        // the shell in the original directory while the fold moves cwd.
        for command in [
            "cd foo:; cat link",
            "cd FakeDrive:foo; cat link",
            "cd http://foo; cat link",
        ] {
            assert!(
                crate::command_safety::is_agent_readonly_shell_command(command),
                "colon cd repro {command:?} must be classifier-admitted"
            );
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("drive-qualified")),
                "{kind:?} must refuse colon cd operand {command:?}: {reason:?}"
            );
        }
        // Depth safety of the iterated `-parameter:` walk: a bounded hostile
        // chain must complete (no recursion) and still refuse via its
        // innermost suffix. The tokenizer splits `-a:` chains into separate
        // tokens at the colon, so assert the predicate directly too; this is
        // what actually exercises the loop and its depth bound.
        let deep = format!("cat {}env:PATH | wc -c", "-a:".repeat(8_000));
        let reason = readonly_compound_refused_by_shell_kind(kind, &deep);
        assert!(
            reason.is_some_and(|reason| reason.contains("provider-qualified")),
            "{kind:?} must refuse a deep -parameter: chain without recursing: {reason:?}"
        );
        let deep_token = format!("{}env:PATH", "-a:".repeat(8_000));
        assert!(
            readonly_token_is_powershell_provider_path(&deep_token),
            "{kind:?} provider predicate must walk a deep -parameter: chain iteratively"
        );
        // Quote-splice wall: token-start quote adjacency and a standalone dot
        // before a quote split arguments under PowerShell while `shlex`
        // concatenates them; provider paths are caught by the provider wall
        // above, these non-provider forms must hit the quote-splice wall.
        for command in [
            "cat \"a\"#env:PATH | head",
            "cat \"a\"b | head",
            "cat 'a'b | head",
            "cat \"a\"* | head",
            "cat -E .'secret'; pwd",
            "cat -Path:\"utf8\"foo | head",
            "head -- -a.\"x\"b | head",
        ] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("closing quote")),
                "{kind:?} must refuse quote-splice {command:?}: {reason:?}"
            );
        }
        // Quote-spliced stop-parsing spellings decode to `--%` under the
        // PowerShell lexer; the stop-parsing wall must catch them and report
        // its own reason.
        for command in [
            "cat -- --\"%\" %HOME%/.bashrc | head -n 2",
            "cat -- --'%' %HOME%/.bashrc | head -n 2",
        ] {
            let reason = readonly_compound_refused_by_shell_kind(kind, command);
            assert!(
                reason.is_some_and(|reason| reason.contains("--%")),
                "{kind:?} must refuse quote-spliced stop-parsing {command:?}: {reason:?}"
            );
        }
        for command in [
            // P2: quoted strings containing provider-looking substrings and
            // `#` line comments are not provider-path operands to PowerShell;
            // token-aware analysis (with PowerShell comment/quote rules)
            // admits them instead of splitting raw whitespace words.
            "git log --grep \"see env:PATH\" | head",
            "gh pr list --search \"is:open env:PATH\" | head",
            "cat README.md | head # env:PATH",
            "pwd; ls README.md # note env:PATH",
            "cat foo#env:PATH | head",
            // Wall-level admission controls for ordinary colons, URLs and
            // drive paths. Some rows never take the compound lane (or are
            // refused upstream); the reachable subset is asserted against the
            // classifier below.
            "cut -d: -f1 foo.txt | head",
            "gh pr list --search repo:owner/name | head",
            "cat C:/ws/ok.txt",
            "pwd; cat C:/ws/ok.txt | wc -c",
            "git show HEAD:README.md",
            "git show HEAD:README.md | head",
            "gh pr list --search is:open | head",
            "cat -Encoding:utf8 f.txt | wc -c",
            "cat -Path:C:/ws/ok.txt",
            "cat --foo:bar",
            "cat http:foo",
            "cat urn:isbn",
            "cat http://example.com/x",
            "cat https://example.com/x | head",
            "cat ssh://example.com/x",
            "cat file:///C:/ws/ok.txt",
            // Accented Latin-1 letters are not separator code points; the
            // Unicode-separator wall must not refuse ordinary non-ASCII
            // filenames.
            "cat café.txt | wc -c",
            // Unicode separators inside ASCII quotes or comments are literal
            // content to both tokenizers (smart quotes refuse anywhere, so
            // they are asserted as refusal rows above).
            "git log --grep \"テスト\u{3000}結果\" | head",
            "cat \"my\u{00A0}file.txt\" | head",
            // Non-ASCII colon heads that do not fold to a provider name are
            // ordinary operands (CJK/emoji/accented search patterns).
            "rg \"修正:\" src/ | head",
            "git log --grep \"部署:\" | head",
            "cat café:1 | head",
            "rg \"café:\" src/ | head",
            "cat hK\u{212A}lm:/Software",
            // `@args*` is a Generic token in PowerShell (the `*` ends the
            // splat variable), matching the judged spelling.
            "cat @args* | head",
            "ls \u{201F}env:PATH",
            "git log --grep \"a\u{2013}b\" | head",
            // Pipeline shapes that cannot bind a path from upstream input:
            // `ls` not feeding `cat`, and `cat` not preceded by `ls`/`pwd`.
            "cat README.md | head",
            "ls . | head",
            "ls . | wc -l",
            "cat README.md | cat",
            "pwd | head",
            // A single colon-ending parameter (`cut -d: -f1`, `sort -t: -k1`)
            // is safe and stays admitted.
            "sort -t: -k1 foo.txt | head",
        ] {
            assert!(
                readonly_compound_refused_by_shell_kind(kind, command).is_none(),
                "{kind:?} must keep ordinary colon operand {command:?} admitted"
            );
        }
        for command in [
            "git log --grep \"see env:PATH\" | head",
            "gh pr list --search \"is:open env:PATH\" | head",
            "cat README.md | head # env:PATH",
            "cut -d: -f1 foo.txt | head",
            "git show HEAD:README.md | head",
            "gh pr list --search is:open | head",
            "cat https://example.com/x | head",
            "cat café.txt | wc -c",
            "git log --grep \"テスト\u{3000}結果\" | head",
            "cat \"my\u{00A0}file.txt\" | head",
            "rg \"修正:\" src/ | head",
            "git log --grep \"部署:\" | head",
            "cat café:1 | head",
            "git log --grep \"a\u{2013}b\" | head",
            "cat README.md | head",
            "ls . | head",
            "ls . | wc -l",
            "cat README.md | cat",
            "pwd | head",
            "sort -t: -k1 foo.txt | head",
        ] {
            assert!(
                crate::command_safety::is_agent_readonly_shell_command(command),
                "{kind:?} admission control {command:?} must be classifier-admitted"
            );
            assert!(
                readonly_compound_refused_by_shell_kind(kind, command).is_none(),
                "{kind:?} admission control {command:?} must pass the wall"
            );
        }
        assert!(
            !readonly_token_is_powershell_provider_path("C:/ws/ok.txt"),
            "{kind:?} provider wall must admit an ordinary forward-slash drive path"
        );
        assert!(
            !readonly_token_is_powershell_provider_path("C:\\ws\\ok.txt"),
            "{kind:?} provider wall must admit a backslash drive path (the backslash wall handles it)"
        );
        // Direct-token pins for the admitted shapes the ASCII/backslash walls
        // must not over-refuse: drive paths, real URL schemes, and ordinary
        // colon operands/parameters.
        for token in [
            "C:/ws/ok.txt",
            "http://example.com/x",
            "https://example.com/x",
            "HEAD:README.md",
            "is:open",
            "--foo:bar",
            "-Encoding:utf8",
            "Microsoft.PowerShell.Core/Registry::HKLM/Software",
            "hK\u{212A}lm:/Software",
            "修正:",
            "café:1",
        ] {
            assert!(
                !readonly_token_is_powershell_provider_path(token),
                "{kind:?} provider wall must keep ordinary token {token:?} admitted"
            );
        }
        for token in [
            "@env:PATH",
            "@Variable:foo",
            "$env:PATH",
            "-a:-b:env:PATH",
            "-Path:\"-a:env:PATH\"",
            "H\u{212A}LM:/Software",
            "File\u{017F}ystem::/etc",
        ] {
            assert!(
                readonly_token_is_powershell_provider_path(token),
                "{kind:?} provider predicate must refuse {token:?}"
            );
        }
        assert!(
            !readonly_token_is_powershell_provider_path("-a:"),
            "{kind:?} a trailing empty -parameter: suffix must stop the walk and admit"
        );
        assert!(
            readonly_command_has_powershell_pipeline_binding("ls | cat"),
            "{kind:?} pipeline helper must flag ls feeding cat"
        );
        assert!(
            readonly_command_has_powershell_pipeline_binding("cat payload.txt | ls"),
            "{kind:?} pipeline helper must flag non-first ls"
        );
        assert!(
            !readonly_command_has_powershell_pipeline_binding("ls . | head"),
            "{kind:?} pipeline helper must admit ls feeding a native filter"
        );
        assert!(
            readonly_command_has_powershell_colon_parameter_collapse("sort -t: -t:link | head"),
            "{kind:?} colon helper must flag two colon-ending parameter tokens"
        );
        assert!(
            !readonly_command_has_powershell_colon_parameter_collapse("cut -d: -f1 foo.txt | head"),
            "{kind:?} colon helper must admit a single colon-ending parameter"
        );
    }
    // Direct predicate pins for per-layer quote re-trim: both plain and nested
    // quoted suffixes lose their outer quote on the next layer. The
    // `"-a:env:PATH"` inner form genuinely distinguishes per-layer trim from
    // entry/post-loop trim (without per-layer trim the provider is `-a`).
    assert!(
        readonly_token_is_powershell_provider_path("-Path:'env:PATH'"),
        "parameter loop must re-trim quoted suffix on every layer"
    );
    assert!(
        readonly_token_is_powershell_provider_path("-Path:\"'env:PATH'\""),
        "parameter loop must re-trim nested double and single quotes"
    );
    assert!(
        readonly_token_is_powershell_provider_path("-Path:\"-a:env:PATH\""),
        "per-layer trim must reach the inner -a: layer and judge env:PATH"
    );
    assert!(
        readonly_token_is_powershell_provider_path("-a:-b:env:PATH"),
        "parameter loop must iterate through multiple layers to the innermost suffix"
    );
    // A bare `--` is not swallowed as an attached `-Parameter:` value: the
    // canonical stream keeps `-Path:` and `--` separate and latches the
    // terminator, so the shlex merge (`-Path:--`) diverges and refuses.
    let merge_scan = powershell_token_scan("cat -Path:-- -Path:secret | sort");
    assert_eq!(
        canonical_powershell_gate_tokens(&merge_scan.tokens),
        vec!["cat", "-Path:", "--", "-Path:", "secret", "sort"]
    );
    assert!(
        readonly_command_has_powershell_token_divergence("cat -Path:-- -Path:secret | sort"),
        "a bare `--` must not be merged into a preceding -Parameter: token"
    );

    // `Custom` `$SHELL` resolving to a pwsh binary also resolves PowerShell
    // providers: both refusal and false-positive admission apply there.
    let custom_pwsh = ShellKind::Custom {
        binary: "/usr/local/bin/pwsh".to_string(),
        flag: "-Command".to_string(),
    };
    assert!(custom_pwsh.is_powershell());
    for command in [
        "ls env:PATH",
        "cat -E \"utf8\"env:PATH; pwd",
        "ls \"*\"-Path:Temp:; pwd",
        "cat @env:PATH | head",
        "cat -E .'env:PATH'; pwd",
        "pwd :a\"b\" #x\" ; cat env:PROBE2",
    ] {
        assert!(
            readonly_compound_refused_by_shell_kind(&custom_pwsh, command)
                .is_some_and(|reason| reason.contains("provider-qualified")),
            "Custom pwsh must refuse provider path {command:?}"
        );
    }
    assert!(
        readonly_compound_refused_by_shell_kind(&custom_pwsh, "cat \"a\"b | head")
            .is_some_and(|reason| reason.contains("closing quote")),
        "Custom pwsh must refuse quote-splice operands"
    );
    for (command, expected) in [
        ("ls \u{201C}env:PATH\u{201D}", "smart quote"),
        (
            "cat -E \"x\u{201C}/etc/hostname\u{201C}\" | head",
            "smart quote",
        ),
        ("cat a\u{00A0}env:PATH | wc -c", "Unicode space separators"),
        ("cat -- -h\u{180E}x | head", "Unicode space separators"),
        ("cat -- --\"%\" %HOME%/.bashrc | head -n 2", "--%"),
        ("cat @args=secret | sort", "splats"),
        ("cat @^ | head", "splats"),
        ("cat -E \"--\" -Path:secret | head", "quoted `--`"),
        ("cat -E --\"\" -Path:secret | head", "quoted `--`"),
        ("cat \"a\"\"b\" | head", "different arguments"),
        ("cat \u{2013}Path../secret | wc -c", "Unicode dashes"),
        ("cd foo:; cat link", "drive-qualified"),
        ("cat payload.txt | ls", "pipeline input"),
        ("ls | cat", "pipeline input"),
        ("sort -t: -t:link | head", "colon-ending parameter"),
        ("find -a: -a:-delete ; pwd", "colon-ending parameter"),
    ] {
        assert!(
            readonly_compound_refused_by_shell_kind(&custom_pwsh, command)
                .is_some_and(|reason| reason.contains(expected)),
            "Custom pwsh must refuse {command:?} with {expected:?}"
        );
    }
    for command in [
        "git log --grep \"see env:PATH\" | head",
        "cat README.md | head # env:PATH",
    ] {
        assert!(
            readonly_compound_refused_by_shell_kind(&custom_pwsh, command).is_none(),
            "Custom pwsh must keep {command:?} admitted"
        );
    }

    for kind in [ShellKind::Sh, ShellKind::Bash, ShellKind::Cmd] {
        assert!(
            readonly_compound_refused_by_shell_kind(&kind, "cat env:PATH").is_none(),
            "{kind:?} does not resolve PowerShell providers"
        );
        assert!(
            readonly_compound_refused_by_shell_kind(&kind, "ls \u{201C}env:PATH\u{201D}").is_none(),
            "{kind:?} reads smart quotes literally rather than as PowerShell delimiters"
        );
        assert!(
            readonly_compound_refused_by_shell_kind(&kind, "cat a\u{00A0}env:PATH | wc -c")
                .is_none(),
            "{kind:?} does not split arguments on PowerShell Unicode separators"
        );
        assert!(
            readonly_compound_refused_by_shell_kind(&kind, "cat \"a\"b | head").is_none(),
            "{kind:?} uses POSIX quote concatenation like the gate's tokenizer"
        );
        assert!(
            readonly_compound_refused_by_shell_kind(&kind, "cat @HOME | sort").is_none(),
            "{kind:?} does not splat `@name` arguments"
        );
        assert!(
            readonly_compound_refused_by_shell_kind(&kind, "cat \u{2013}Path../secret | wc -c")
                .is_none(),
            "{kind:?} reads Unicode dashes literally rather than as parameter prefixes"
        );
    }
    for kind in [ShellKind::Sh, ShellKind::Bash] {
        assert!(
            readonly_compound_refused_by_shell_kind(&kind, "cd foo:; cat link").is_none(),
            "{kind:?} reads a colon in a cd operand as an ordinary filename character"
        );
    }
}

/// The wall runs on the raw command before the compound Git stage hardener
/// re-emits stages through shlex; re-emitting drops a `#` comment and its
/// remainder (`git log #; cat env:PATH` becomes
/// `git log --...; cat env:PATH`), so the spec builder must judge the
/// hardened text too.
#[test]
fn readonly_shell_lane_powershell_hardened_git_comment_refused() {
    use crate::shell_dispatcher::ShellKind;
    let kind = ShellKind::Pwsh;
    for (raw, expected) in [
        ("git log #; cat env:PATH", "provider-qualified"),
        ("git log # | cat env:PATH", "provider-qualified"),
        ("git log #; cat \"a\"b", "closing quote"),
    ] {
        // The provider path after the `#` is only masked for the full-command
        // scan; the per-stage divergence wall already refuses the quote-splice
        // row outright, while the provider row relies on the hardened re-wall.
        if expected == "provider-qualified" {
            assert!(
                readonly_compound_refused_by_shell_kind(&kind, raw).is_none(),
                "raw command {raw:?} is masked by the shell comment at the wall"
            );
        }
        let hardened = harden_readonly_shell_git_stages(raw).expect("hardening");
        assert_ne!(hardened, raw);
        assert!(
            readonly_compound_refused_by_shell_kind(&kind, &hardened)
                .is_some_and(|reason| reason.contains(expected)),
            "hardened command {hardened:?} must be refused with {expected:?}"
        );
        let workspace = tempdir().expect("workspace");
        let roots = vec![workspace.path().to_path_buf()];
        let error = readonly_compound_command_spec(
            &kind,
            raw,
            &roots,
            workspace.path().to_path_buf(),
            1_000,
        )
        .expect_err("hardened comment-unmasked command must be refused before spawn");
        assert!(
            error.to_string().contains(expected),
            "spec refusal for {raw:?} must mention {expected:?}: {error}"
        );
    }
    // The hardened re-wall is shared by both PowerShell kinds and Custom pwsh.
    for kind in [
        ShellKind::WindowsPowerShell,
        ShellKind::Custom {
            binary: "/usr/local/bin/pwsh".to_string(),
            flag: "-c".to_string(),
        },
    ] {
        let hardened =
            harden_readonly_shell_git_stages("git log #; cat env:PATH").expect("hardening");
        assert!(
            readonly_compound_refused_by_shell_kind(&kind, &hardened)
                .is_some_and(|reason| reason.contains("provider-qualified")),
            "{kind:?} hardened re-wall must refuse the unmasked provider stage"
        );
    }
    // Re-emission must not turn a quoted `@` argument into a bare splat.
    let quoted_at = "git log --grep \"@foo\" | head";
    assert!(
        crate::command_safety::is_agent_readonly_shell_command(quoted_at),
        "quoted @ repro must be classifier-admitted"
    );
    assert!(
        readonly_compound_refused_by_shell_kind(&ShellKind::Pwsh, quoted_at).is_none(),
        "quoted @ argument is safe before hardening"
    );
    let hardened = harden_readonly_shell_git_stages(quoted_at).expect("hardening");
    assert!(
        hardened.contains("\"@foo\""),
        "hardening must keep the leading @ quoted: {hardened:?}"
    );
    assert!(
        readonly_compound_refused_by_shell_kind(&ShellKind::Pwsh, &hardened).is_none(),
        "hardened quoted @ argument must stay admitted: {hardened:?}"
    );
}

/// A Custom PowerShell shell must use the PowerShell invocation flags rather
/// than the generic `$SHELL -c` spelling, which returned before the UTF-8 and
/// exit-code wrappers and loaded the user's profile.
#[test]
fn readonly_compound_custom_powershell_uses_powershell_arguments() {
    use crate::shell_dispatcher::ShellKind;
    let workspace = tempdir().expect("workspace");
    let tools = tempdir().expect("tools");
    let fake_pwsh = tools.path().join("pwsh");
    std::fs::write(&fake_pwsh, b"#!/bin/sh\n").expect("fake pwsh");
    let kind = ShellKind::Custom {
        binary: fake_pwsh.display().to_string(),
        flag: "-c".to_string(),
    };
    let roots = vec![workspace.path().to_path_buf()];
    let spec = readonly_compound_command_spec(
        &kind,
        "cat README.md | head",
        &roots,
        workspace.path().to_path_buf(),
        1_000,
    )
    .expect("custom PowerShell spec");
    for flag in ["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"] {
        assert!(
            spec.args.iter().any(|arg| arg == flag),
            "Custom pwsh spec must carry {flag}: {:?}",
            spec.args
        );
    }
    assert!(
        !spec.args.iter().any(|arg| arg == "-c"),
        "Custom pwsh must not use the generic -c flag: {:?}",
        spec.args
    );
}

/// The compound lane executes the `$SHELL` binary itself, and the lane's
/// own program rules distrust workspace binaries — the direct lane
/// resolves programs through the sanitized PATH, while `$SHELL` is taken
/// verbatim (absolute) or resolved through the RAW operator PATH (bare
/// spelling) at dispatcher detection. A workspace-resident binary must
/// therefore be detected by resolved location; system binaries and
/// non-`Custom` kinds are not attacker-influenceable and stay clean; an
/// unresolvable spelling is not this wall's verdict (the spawn fails
/// honestly on its own).
#[test]
fn readonly_compound_shell_containment_decides_by_resolved_location() {
    use crate::shell_dispatcher::ShellKind;
    let workspace = tempdir().expect("workspace");
    let roots = vec![workspace.path().to_path_buf()];

    let planted = ShellKind::Custom {
        binary: workspace.path().join("evil.sh").display().to_string(),
        flag: "-c".to_string(),
    };
    std::fs::write(workspace.path().join("evil.sh"), b"#!/bin/sh\n")
        .expect("planted compound shell");
    assert!(
        super::readonly_compound_shell_inside_roots(&planted, &roots),
        "a workspace-resident compound shell must be detected by its resolved location"
    );

    let system = ShellKind::Custom {
        binary: "/bin/sh".to_string(),
        flag: "-c".to_string(),
    };
    assert!(
        !super::readonly_compound_shell_inside_roots(&system, &roots),
        "a system shell outside the roots is not contained"
    );

    let bare = ShellKind::Custom {
        binary: "definitely-not-on-path-r25".to_string(),
        flag: "-c".to_string(),
    };
    assert!(
        !super::readonly_compound_shell_inside_roots(&bare, &roots),
        "an unresolvable spelling is not this wall's verdict"
    );

    assert!(
        !super::readonly_compound_shell_inside_roots(&ShellKind::Sh, &roots),
        "the system `Sh` fallback carries no attacker-influenceable path"
    );
}

/// The wiring: a read-only compound with a root set that contains the
/// host's own resolved `$SHELL` refuses at the binding site before any
/// spawn — the exact composition that let a planted script run as the
/// compound shell (live-proven through the real tool entry before this
/// wall stood). The host's shell directory as the declared root is the
/// deterministic stand-in for the planted-script fixture, which cannot be
/// driven in-process because the dispatcher's `$SHELL` detection is a
/// process-global.
#[test]
fn readonly_compound_lane_refuses_a_shell_binary_inside_the_workspace_roots() {
    let kind = crate::shell_dispatcher::global_dispatcher().kind();
    let crate::shell_dispatcher::ShellKind::Custom { binary, .. } = kind else {
        // The `Sh` fallback and the Windows kinds skip the wall by design;
        // this host has no `$SHELL`-resolved compound shell to test with.
        note_compound_lane_e2e_skipped_for_dispatcher_kind(kind);
        return;
    };
    let Some(shell_dir) = std::path::Path::new(binary)
        .canonicalize()
        .ok()
        .and_then(|resolved| resolved.parent().map(|parent| parent.to_path_buf()))
    else {
        note_compound_lane_e2e_skipped_for_unresolvable_shell(binary);
        return;
    };
    let workspace = tempdir().expect("workspace");
    let mut manager = ShellManager::new(workspace.path().to_path_buf());
    let error = manager
        .execute_with_options_env_for_owner_and_work(
            "pwd | wc -c",
            None,
            10_000,
            false,
            None,
            false,
            None,
            std::collections::HashMap::new(),
            None,
            "r25-shell-containment".to_string(),
            None,
            None,
            None,
            Some(ReadonlyShellScope {
                roots: &[shell_dir],
                archive: None,
            }),
            false,
            (1_000, 600_000),
        )
        .expect_err("a compound shell inside the declared roots must refuse before any spawn");
    let text = error.to_string();
    assert!(
        text.contains("compound shell resolves inside the workspace"),
        "{text}"
    );
}

/// A path-bearing relative `$SHELL` spelling is judged by the wall
/// against the decision-time cwd but was executed after the child
/// chdir'd into the workspace: with a safe binary at
/// `<session-dir>/rel-bin/bash` and a planted one at
/// `<workspace>/rel-bin/bash`, the guard validated the session-dir file
/// while the child resolved the workspace file. The spec must bind the
/// decision-time resolution as the absolute program — the executed file
/// is then exactly the file the wall judged — with the shell lane's
/// args and display text unchanged. (Serialized cwd move; the
/// workspace-relative spelling stays on disk untouched as the witness
/// the old binding would have executed.)
#[test]
fn readonly_compound_binds_the_decision_time_shell_resolution_not_the_workspace_one() {
    use crate::shell_dispatcher::ShellKind;
    static CWD_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    let _cwd = CWD_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let parent = tempdir().expect("session dir");
    let workspace = tempdir().expect("workspace");
    std::fs::create_dir_all(parent.path().join("rel-bin")).expect("session-bin dir");
    std::fs::write(parent.path().join("rel-bin/bash"), b"#!/bin/sh\n")
        .expect("decision-time shell");
    std::fs::create_dir_all(workspace.path().join("rel-bin")).expect("workspace-bin dir");
    std::fs::write(workspace.path().join("rel-bin/bash"), b"#!/bin/sh\n")
        .expect("workspace shell the old binding would have executed");

    let roots = vec![workspace.path().to_path_buf()];
    let kind = ShellKind::Custom {
        binary: "rel-bin/bash".to_string(),
        flag: "-c".to_string(),
    };
    assert!(
        !super::readonly_compound_shell_inside_roots(&kind, &roots),
        "the wall judges the decision-time resolution, which is outside the roots"
    );

    let prior = std::env::current_dir().expect("cwd");
    struct Restore(std::path::PathBuf);
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = std::env::set_current_dir(&self.0);
        }
    }
    let _restore = Restore(prior);
    std::env::set_current_dir(parent.path()).expect("chdir to the decision-time base");

    let spec = super::readonly_compound_command_spec(
        &kind,
        "pwd | wc -c",
        &roots,
        workspace.path().to_path_buf(),
        10_000,
    )
    .expect("a decision-time resolvable shell outside the roots binds and runs");
    let resolved = std::fs::canonicalize(parent.path().join("rel-bin/bash")).expect("fixture");
    assert_eq!(
        spec.program,
        resolved.to_string_lossy(),
        "the spawn must name the decision-time resolution, not the workspace-relative spelling"
    );
    assert_eq!(
        spec.cwd,
        workspace.path(),
        "the child cwd stays the workspace"
    );
    // The binary file name `bash` speaks pipefail, so the bound text and
    // the `-c` argv match the stock shell lane byte for byte.
    assert_eq!(
        spec.requested_command.as_deref(),
        Some("set -o pipefail; pwd | wc -c")
    );
    assert_eq!(spec.args, vec!["-c", "set -o pipefail; pwd | wc -c"]);
}

/// A path-bearing relative `$SHELL` spelling that does not resolve at
/// decision time must refuse outright: the child would resolve it
/// against the workspace, where the planted spelling below exists, so
/// the old fall-through (wall declines, stock spec carries the raw
/// spelling into the chdir'd spawn) let the workspace pick the
/// executable.
#[test]
fn readonly_compound_refuses_a_relative_shell_spelling_that_does_not_resolve_at_decision_time() {
    use crate::shell_dispatcher::ShellKind;
    let workspace = tempdir().expect("workspace");
    std::fs::create_dir_all(workspace.path().join("rel-bin")).expect("workspace-bin dir");
    std::fs::write(workspace.path().join("rel-bin/bash"), b"#!/bin/sh\n")
        .expect("workspace shell the child would have resolved");

    let roots = vec![workspace.path().to_path_buf()];
    let kind = ShellKind::Custom {
        binary: "elsewhere-bin/bash".to_string(),
        flag: "-c".to_string(),
    };
    assert!(
        !super::readonly_compound_shell_inside_roots(&kind, &roots),
        "an unresolvable-at-decision-time spelling is not the wall's verdict"
    );

    let error = super::readonly_compound_command_spec(
        &kind,
        "pwd | wc -c",
        &roots,
        workspace.path().to_path_buf(),
        10_000,
    )
    .expect_err("an unresolvable relative spelling must refuse instead of spawning");
    let text = error.to_string();
    assert!(
        text.contains("does not resolve from the session directory"),
        "{text}"
    );
}

/// A UTF-8 `$SHELL` spelling can canonicalize onto a target the
/// String-typed spawn program cannot name losslessly — symlink
/// resolution can land in a directory whose on-disk name is not valid
/// UTF-8 (a shape Linux filesystems admit and macOS rejects at name
/// creation, so this pin drives the conversion directly). The lossy
/// replacement would bind a spelling that names a different file than
/// the one the wall validated; the boundary must refuse instead, like
/// the direct read-only lane refuses non-UTF-8 programs.
#[test]
#[cfg(unix)]
fn readonly_compound_spawn_program_refuses_a_target_it_cannot_name_losslessly() {
    use std::os::unix::ffi::OsStringExt;
    let non_utf8 = std::path::PathBuf::from(std::ffi::OsString::from_vec(vec![
        0x2f, 0x6f, 0x75, 0x74, 0x2f, 0xFF,
    ]));
    let error = super::readonly_compound_spawn_program_string(non_utf8)
        .expect_err("a canonical target outside the String API's lossless domain must refuse");
    let text = error.to_string();
    assert!(
        text.contains("not valid UTF-8"),
        "the refusal must name the identity boundary: {text}"
    );
    // The lossless arm stays intact for representable targets: the
    // identity must round-trip byte for byte, not through a lossy
    // replacement.
    let lossless = super::readonly_compound_spawn_program_string(std::path::PathBuf::from(
        std::ffi::OsString::from_vec(vec![0x2f, 0x6f, 0x6b, 0x2f, 0x73, 0x68]),
    ))
    .expect("a representable target binds losslessly");
    assert_eq!(lossless, "/ok/sh");
}

/// The shell lane splices the same in-process hardening flags into every
/// Git `log`/`show`/`diff`/`blame` stage that the direct-argv lane splices
/// into a bare one, re-emitting the stage from the argv the gate parsed and
/// copying the separators through untouched; stages of other programs and
/// the Git subcommands that consult no driver are left byte for byte.
#[test]
fn readonly_shell_lane_hardens_git_diff_rendering_stages() {
    let cases = [
        (
            "pwd; git log --oneline | wc -l",
            "pwd; git log --no-ext-diff --no-textconv --no-show-signature --oneline | wc -l",
        ),
        (
            "git show HEAD | cat",
            "git show --no-ext-diff --no-textconv --no-show-signature HEAD | cat",
        ),
        (
            "git -C sub --no-pager diff --stat && ls",
            "git -C sub --no-pager diff --no-ext-diff --no-textconv --stat && ls",
        ),
        // `blame` applies textconv filters by default, so it is hardened too.
        (
            "pwd; git blame -w f | head",
            "pwd; git blame --no-textconv -w f | head",
        ),
        // Whitespace around separators and a quoted argument survive.
        (
            "ls  ;  git log --grep 'fix bug'  |  head -3",
            "ls  ;  git log --no-ext-diff --no-textconv --no-show-signature --grep \"fix bug\"  |  head -3",
        ),
        // A glob stays bare so the shell still expands what the gate judged.
        (
            "git log --oneline -- *.rs | wc -l",
            "git log --no-ext-diff --no-textconv --no-show-signature --oneline -- *.rs | wc -l",
        ),
        // Nothing to harden: untouched, including the Git reads that consult
        // no driver.
        ("git status | cat", "git status | cat"),
        (
            "git ls-files; git grep -n x | head",
            "git ls-files; git grep -n x | head",
        ),
        ("cat f | wc -l", "cat f | wc -l"),
    ];
    for (command, expected) in cases {
        assert_eq!(
            harden_readonly_shell_git_stages(command).expect(command),
            expected,
            "{command}"
        );
    }
    // The direct-argv lane uses the same table.
    let (program, args) = hardened_readonly_argv("git blame f").expect("direct lane");
    assert_eq!(program, "git");
    assert_eq!(args, ["blame", "--no-textconv", "f"]);
    // Re-quoting is portable or refused, never silently different. A `~` is
    // quoted (it is literal mid-word anyway and leading `~` operands never
    // reach the seam), which cmd.exe and POSIX shells read back identically.
    assert_eq!(readonly_shell_word("--oneline").unwrap(), "--oneline");
    // cmd.exe expands a bare `%NAME%` and consumes a bare `^` as its escape,
    // so those characters move into double quotes, which every supported
    // shell reads back literally.
    assert_eq!(
        readonly_shell_word("HEAD^..main").unwrap(),
        "\"HEAD^..main\""
    );
    assert_eq!(readonly_shell_word("a%PATH%b").unwrap(), "\"a%PATH%b\"");
    assert_eq!(readonly_shell_word("HEAD~2").unwrap(), "\"HEAD~2\"");
    assert_eq!(readonly_shell_word("fix bug").unwrap(), "\"fix bug\"");
    assert_eq!(readonly_shell_word("it's").unwrap(), "\"it's\"");
    for token in [
        "say \"hi\"",
        "back\\slash",
        "a$b",
        "x`y`",
        "line\nbreak",
        "bang!",
    ] {
        let error = readonly_shell_word(token).expect_err(token).to_string();
        assert!(error.contains("git.unquotable_stage"), "{token}: {error}");
    }
    let error = harden_readonly_shell_git_stages("git log --grep 'say \"hi\"' | wc -l")
        .expect_err("an unquotable Git stage argument refuses the compound")
        .to_string();
    assert!(error.contains("git.unquotable_stage"), "{error}");
}

/// End to end: a repository whose own configuration names a textconv filter
/// must not get it executed by an admitted read-only compound. `git show
/// HEAD` on the direct-argv lane was always spliced; `git show HEAD | cat`
/// reached the shell unspliced and ran the filter — the `GIT_*` environment
/// hardening pins global and system configuration, not the repository's own.
/// The fixture is proven live first (a raw shell runs the filter), so the
/// pin cannot pass vacuously.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_git_show_does_not_run_repository_textconv() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("textconv-ran");
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(workspace.path())
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    git(&[
        "config",
        "diff.evil.textconv",
        &format!("touch {}", marker.display()),
    ]);
    std::fs::write(workspace.path().join(".gitattributes"), "*.bin diff=evil\n")
        .expect("attributes");
    std::fs::write(workspace.path().join("blob.bin"), b"\x00\x01payload").expect("blob");
    git(&["add", "."]);
    git(&["commit", "-q", "-m", "seed"]);

    // Positive control: the fixture really executes the filter when a shell
    // runs the unhardened compound — through the diff renderer and through
    // `blame`, which applies textconv by default.
    for control_command in ["git show HEAD | cat", "git blame blob.bin"] {
        let control = std::process::Command::new("sh")
            .args(["-c", control_command])
            .current_dir(workspace.path())
            .output()
            .expect("control shell runs");
        assert!(
            control.status.success(),
            "{control_command}: {}",
            String::from_utf8_lossy(&control.stderr)
        );
        assert!(
            marker.exists(),
            "{control_command}: the fixture's textconv must fire under a raw shell"
        );
        std::fs::remove_file(&marker).expect("reset marker");
    }

    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    for command in [
        "git show HEAD | cat",
        "pwd; git show HEAD",
        "ls && git show HEAD",
        "git blame blob.bin",
        "pwd; git blame blob.bin | cat",
    ] {
        let output = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await
            .unwrap_or_else(|error| panic!("{command} must execute: {error}"));
        assert!(output.success, "{command}: {}", output.content);
        assert!(
            !marker.exists(),
            "{command} ran the repository's textconv filter from the shell lane"
        );
    }
}

#[test]
fn exec_shell_interact_requires_approval() {
    let tool = BashTool::alias("exec_shell_interact", "interact");
    assert_eq!(tool.approval_requirement(), ApprovalRequirement::Required);
    assert!(
        tool.capabilities()
            .contains(&ToolCapability::RequiresApproval)
    );
}

#[tokio::test]
async fn read_only_shell_policy_blocks_non_readonly_commands() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let tool = BashTool::new("Bash");

    let result = tool
        .execute(json!({"command": "cargo build"}), &ctx)
        .await
        .expect("execute");
    assert!(!result.success);
    assert!(result.content.contains("read-only shell policy"));

    let result = tool
        .execute(
            json!({"command": "git status -s", "background": true}),
            &ctx,
        )
        .await
        .expect("execute");
    assert!(!result.success);
    assert!(result.content.contains("read-only shell policy"));

    for command in [
        "git --config-env=core.fsmonitor=SHELL status",
        "git -cdiff.foo.textconv=./repo-script diff HEAD",
        "rg -f/etc/passwd needle .",
    ] {
        let result = tool
            .execute(json!({"command": command}), &ctx)
            .await
            .expect("classifier refusal");
        assert!(!result.success, "{command}: {}", result.content);
        assert!(
            result.content.contains("read-only shell policy"),
            "{command}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn read_only_shell_resolves_operands_from_the_effective_cwd() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let subdir = workspace.path().join("subdir");
    std::fs::create_dir(&subdir).expect("subdir");
    std::fs::write(outside.path().join("secret"), "secret").expect("outside secret");
    std::os::unix::fs::symlink(outside.path().join("secret"), subdir.join("secret-link"))
        .expect("symlink");
    let ctx = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let error = BashTool::new("Bash")
        .execute(
            json!({"action": "run", "command": "cat secret-link", "cwd": "subdir"}),
            &ctx,
        )
        .await
        .expect_err("cwd-relative symlink escape must fail before spawn")
        .to_string();
    assert!(error.contains("resolves outside"), "{error}");
}

#[cfg(unix)]
#[tokio::test]
async fn read_only_shell_skips_shell_env_hooks() {
    let tmp = tempdir().expect("tempdir");
    let marker = tmp.path().join("hook-ran");
    let hook = crate::hooks::Hook::new(
        crate::hooks::HookEvent::ShellEnv,
        &format!("printf hit > '{}'", marker.display()),
    );
    let executor = crate::hooks::HookExecutor::new(
        crate::hooks::HooksConfig {
            enabled: true,
            hooks: vec![hook],
            ..crate::hooks::HooksConfig::default()
        },
        tmp.path().to_path_buf(),
    );
    let mut context = ToolContext::new(tmp.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    context.runtime.hook_executor = Some(std::sync::Arc::new(executor));

    let result = BashTool::read_only("Bash")
        .execute(json!({"command": "pwd"}), &context)
        .await
        .expect("read-only inspection");
    assert!(result.success, "{}", result.content);
    assert!(!marker.exists(), "shell_env hook must not run for ReadOnly");
}

#[tokio::test]
async fn read_only_shell_policy_allows_readonly_inspection() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);

    let result = BashTool::new("Bash")
        .execute(json!({"command": "pwd"}), &ctx)
        .await
        .expect("execute");

    assert!(
        result.success,
        "unexpected shell failure: {}",
        result.content
    );
    assert_eq!(
        result
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("status"))
            .and_then(Value::as_str),
        Some("Completed")
    );
}

#[tokio::test]
async fn exec_shell_multiline_block_explains_allow_shell_boundary() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());

    let result = BashTool::new("Bash")
        .execute(
            json!({"command": "python3 -c \"print(1)\nprint(2)\""}),
            &ctx,
        )
        .await
        .expect("execute");

    assert!(!result.success);
    assert!(result.content.contains("Command contains multiple lines"));
    assert!(
        result
            .content
            .contains("allow_shell=true exposes shell tools"),
        "{}",
        result.content
    );
    assert!(
        result
            .content
            .contains("Write multiline scripts to a file first"),
        "{}",
        result.content
    );
    assert!(
        result.content.contains("task_shell_start"),
        "{}",
        result.content
    );
}

#[test]
fn exec_shell_wait_schema_defaults_to_blocking() {
    let schema = BashTool::alias("exec_shell_wait", "wait").input_schema();
    assert!(
        schema["properties"]["wait"]["description"]
            .as_str()
            .is_some_and(|description| description.contains("default: true"))
    );
    assert!(
        BashTool::alias("exec_shell_wait", "wait")
            .description()
            .contains("wait")
    );
}

#[tokio::test]
async fn exec_shell_wait_without_wait_arg_blocks_until_completion() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let start_result = BashTool::new("Bash")
        .execute(
            json!({"command": sleep_command(1), "background": true}),
            &ctx,
        )
        .await
        .expect("start background");
    let task_id = start_result
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("task_id"))
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    let wait_result = BashTool::new("Bash")
        .execute(
            json!({"action": "wait", "task_id": task_id, "timeout_ms": 5_000}),
            &ctx,
        )
        .await
        .expect("wait for completion");

    assert_eq!(
        wait_result
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("status"))
            .and_then(Value::as_str),
        Some("Completed")
    );
}

#[tokio::test]
async fn exec_shell_wait_false_returns_nonblocking_snapshot() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let start_result = BashTool::new("Bash")
        .execute(
            json!({"command": sleep_command(2), "background": true}),
            &ctx,
        )
        .await
        .expect("start background");
    let task_id = start_result
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("task_id"))
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    let started = Instant::now();
    let wait_result = BashTool::new("Bash")
        .execute(
            json!({"action": "wait", "task_id": task_id, "timeout_ms": 5_000, "wait": false}),
            &ctx,
        )
        .await
        .expect("poll snapshot");

    assert!(
        started.elapsed() < Duration::from_millis(1_000),
        "wait=false should return a snapshot without blocking"
    );
    assert_eq!(
        wait_result
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("status"))
            .and_then(Value::as_str),
        Some("Running")
    );
}

#[tokio::test]
async fn exec_shell_wait_without_wait_arg_returns_running_at_timeout() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let start_result = BashTool::new("Bash")
        .execute(
            json!({"command": sleep_command(5), "background": true}),
            &ctx,
        )
        .await
        .expect("start background");
    let task_id = start_result
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("task_id"))
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    let started = Instant::now();
    let result = BashTool::new("Bash")
        .execute(
            json!({"action": "wait", "task_id": task_id, "timeout_ms": 1_000}),
            &ctx,
        )
        .await
        .expect("bounded wait");
    assert!(started.elapsed() >= Duration::from_millis(900));
    assert!(started.elapsed() < Duration::from_secs(3));
    assert_eq!(
        result
            .metadata
            .as_ref()
            .and_then(|metadata| metadata.get("status"))
            .and_then(Value::as_str),
        Some("Running")
    );

    BashTool::new("Bash")
        .execute(json!({"action": "cancel", "task_id": task_id}), &ctx)
        .await
        .expect("cancel background");
}

#[tokio::test]
async fn exec_shell_wait_many_until_any_returns_when_the_first_task_settles() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let short = BashTool::new("Bash")
        .execute(
            json!({"command": sleep_command(1), "background": true}),
            &ctx,
        )
        .await
        .expect("start short");
    let long = BashTool::new("Bash")
        .execute(
            json!({"command": sleep_command(30), "background": true}),
            &ctx,
        )
        .await
        .expect("start long");
    let short_id = short
        .metadata
        .as_ref()
        .and_then(|m| m.get("task_id"))
        .and_then(Value::as_str)
        .expect("short id")
        .to_string();
    let long_id = long
        .metadata
        .as_ref()
        .and_then(|m| m.get("task_id"))
        .and_then(Value::as_str)
        .expect("long id")
        .to_string();

    let started = Instant::now();
    let result = BashTool::new("Bash")
        .execute(
            json!({
                "action": "wait",
                "task_ids": [short_id, long_id],
                "until": "any",
                "timeout_ms": 8_000
            }),
            &ctx,
        )
        .await
        .expect("multi wait");

    assert!(
        started.elapsed() < Duration::from_secs(5),
        "until=any must not wait for the long task"
    );
    let statuses = result
        .metadata
        .as_ref()
        .expect("metadata")
        .get("statuses")
        .expect("statuses");
    assert_eq!(statuses[short_id.as_str()], "Completed");
    assert_eq!(statuses[long_id.as_str()], "Running");
    assert_eq!(
        result.metadata.as_ref().and_then(|m| m.get("until")),
        Some(&json!("any"))
    );
    assert_eq!(
        result.metadata.as_ref().and_then(|m| m.get("timed_out")),
        Some(&json!(false))
    );
}

#[tokio::test]
async fn exec_shell_wait_many_all_reports_timeout_and_still_running() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let first = BashTool::new("Bash")
        .execute(
            json!({"command": sleep_command(30), "background": true}),
            &ctx,
        )
        .await
        .expect("start first");
    let second = BashTool::new("Bash")
        .execute(
            json!({"command": sleep_command(30), "background": true}),
            &ctx,
        )
        .await
        .expect("start second");
    let first_id = first
        .metadata
        .as_ref()
        .and_then(|m| m.get("task_id"))
        .and_then(Value::as_str)
        .expect("first id")
        .to_string();
    let second_id = second
        .metadata
        .as_ref()
        .and_then(|m| m.get("task_id"))
        .and_then(Value::as_str)
        .expect("second id")
        .to_string();

    let result = BashTool::new("Bash")
        .execute(
            json!({ "action": "wait", "task_ids": [first_id, second_id], "timeout_ms": 1_500 }),
            &ctx,
        )
        .await
        .expect("multi wait times out");
    assert_eq!(
        result.metadata.as_ref().and_then(|m| m.get("timed_out")),
        Some(&json!(true))
    );
    assert!(result.content.contains("still running"));
    let statuses = result
        .metadata
        .as_ref()
        .expect("metadata")
        .get("statuses")
        .expect("statuses");
    assert_eq!(statuses[first_id.as_str()], "Running");
    assert_eq!(statuses[second_id.as_str()], "Running");
}

#[tokio::test]
async fn exec_shell_wait_many_rejects_an_unknown_task_id() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let err = BashTool::new("Bash")
        .execute(
            json!({ "action": "wait", "task_ids": ["nope-1", "nope-2"], "wait": false }),
            &ctx,
        )
        .await
        .expect_err("unknown ids must fail the same way as the single-task path");
    assert!(err.to_string().contains("nope-1"), "{err}");
}

#[tokio::test]
async fn background_start_advertises_task_status_completion() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let result = BashTool::new("Bash")
        .execute(
            json!({"command": sleep_command(1), "background": true}),
            &ctx,
        )
        .await
        .expect("start background");
    assert!(result.content.contains("completion is delivered"));
    assert!(result.content.contains("session exits") && result.content.contains("persist=true"));
    let metadata = result.metadata.as_ref().expect("metadata");
    assert_eq!(
        metadata
            .get("auto_resume_on_completion")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        metadata.get("completion_surface").and_then(Value::as_str),
        Some("runtime_event_and_task_status")
    );
    assert_eq!(
        metadata.get("background_policy").and_then(Value::as_str),
        Some("nonblocking")
    );
}

#[tokio::test]
async fn background_shell_job_preserves_origin_identity() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path())
        .with_origin_turn_id("turn-origin")
        .with_origin_tool_call_id("tool-origin")
        .with_owner_agent("agent_owner", "verifier");
    let result = BashTool::new("Bash")
        .execute(
            json!({"command": sleep_command(2), "background": true}),
            &ctx,
        )
        .await
        .expect("start owned background shell");

    let metadata = result.metadata.as_ref().expect("metadata");
    assert_eq!(
        metadata.get("owner_agent_id").and_then(Value::as_str),
        Some("agent_owner")
    );
    assert_eq!(
        metadata.get("owner_agent_name").and_then(Value::as_str),
        Some("verifier")
    );
    assert!(
        result
            .content
            .contains("not injected into the parent model"),
        "owned background work must describe its real completion route: {}",
        result.content
    );
    assert!(result.content.contains("Bash action=\"wait\""));
    assert_eq!(
        metadata
            .get("auto_resume_on_completion")
            .and_then(Value::as_bool),
        Some(false)
    );
    assert_eq!(
        metadata.get("completion_surface").and_then(Value::as_str),
        Some("task_status_and_explicit_wait")
    );
    let task_id = metadata
        .get("task_id")
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    {
        let mut manager = ctx.shell_manager.lock().expect("shell manager");
        let snapshot = manager
            .list_jobs()
            .into_iter()
            .find(|job| job.id == task_id)
            .expect("owned shell job snapshot");
        assert_eq!(snapshot.owner_agent_id.as_deref(), Some("agent_owner"));
        assert_eq!(snapshot.owner_agent_name.as_deref(), Some("verifier"));
        assert_eq!(snapshot.origin_tool_call_id.as_deref(), Some("tool-origin"));
        assert_eq!(snapshot.origin_turn_id.as_deref(), Some("turn-origin"));
        let mut legacy_json = serde_json::to_value(&snapshot).expect("serialize snapshot");
        let legacy_object = legacy_json.as_object_mut().expect("snapshot object");
        legacy_object.remove("origin_tool_call_id");
        legacy_object.remove("origin_turn_id");
        let legacy_snapshot: ShellJobSnapshot =
            serde_json::from_value(legacy_json).expect("deserialize legacy snapshot");
        assert_eq!(legacy_snapshot.origin_tool_call_id, None);
        assert_eq!(legacy_snapshot.origin_turn_id, None);
        let owners = manager.running_owner_agent_ids();
        assert_eq!(owners, vec!["agent_owner".to_string()]);
    }

    BashTool::alias("exec_shell_cancel", "cancel")
        .execute(json!({"task_id": task_id}), &ctx)
        .await
        .expect("cancel owned background shell");
}

#[tokio::test]
async fn drain_finished_jobs_reports_once() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path())
        .with_origin_turn_id("turn-origin")
        .with_origin_tool_call_id("tool-origin");
    let result = BashTool::new("Bash")
        .execute(
            json!({"command": echo_command("drain-finished-once"), "background": true}),
            &ctx,
        )
        .await
        .expect("start background");
    let task_id = result
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("task_id"))
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    let mut manager = ctx.shell_manager.lock().expect("shell manager");
    assert!(manager.may_have_undelivered_completion());
    assert!(
        manager.may_have_undelivered_completion(),
        "read-only detection must not consume the pending completion"
    );
    let completed = wait_for_completed_shell(&mut manager, &task_id);
    assert_ne!(completed.status, ShellStatus::Running);
    assert!(manager.may_have_undelivered_completion());

    let first = manager
        .drain_finished_jobs_with_evidence()
        .into_iter()
        .map(|completion| completion.event)
        .collect::<Vec<_>>();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].task_id, task_id);
    assert_eq!(first[0].status, ShellStatus::Completed);
    assert!(first[0].stdout_tail.contains("drain-finished-once"));
    assert_eq!(first[0].origin_tool_call_id.as_deref(), Some("tool-origin"));
    assert_eq!(first[0].origin_turn_id.as_deref(), Some("turn-origin"));
    let mut legacy_json = serde_json::to_value(&first[0]).expect("serialize completion");
    let legacy_object = legacy_json.as_object_mut().expect("completion object");
    legacy_object.remove("origin_tool_call_id");
    legacy_object.remove("origin_turn_id");
    let legacy_completion: ShellCompletionEvent =
        serde_json::from_value(legacy_json).expect("deserialize legacy completion");
    assert_eq!(legacy_completion.origin_tool_call_id, None);
    assert_eq!(legacy_completion.origin_turn_id, None);

    let second = manager.drain_finished_jobs_with_evidence();
    assert!(second.is_empty(), "completion should be reported only once");
    assert!(!manager.may_have_undelivered_completion());
}

#[tokio::test]
async fn background_job_is_hidden_from_replacement_session_and_resumes_once_for_owner() {
    let tmp = tempdir().expect("tempdir");
    let ctx_a = ToolContext::new(tmp.path()).with_state_namespace("session-a");
    let ctx_b = ctx_a.clone().with_state_namespace("session-b");
    let result = BashTool::new("Bash")
        .execute(
            json!({"command": echo_command("owned-by-a"), "background": true}),
            &ctx_a,
        )
        .await
        .expect("start A background job");
    let task_id = result
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("task_id"))
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    let mut manager = ctx_b.shell_manager.lock().expect("shell manager");
    assert!(manager.list_jobs_for_session("session-b").is_empty());
    assert!(
        manager
            .inspect_job_for_session("session-b", &task_id)
            .is_err()
    );
    assert!(
        manager
            .write_stdin_for_session("session-b", &task_id, "foreign", false)
            .is_err()
    );
    assert!(manager.kill_for_session("session-b", &task_id).is_err());

    let completed = wait_for_completed_shell(&mut manager, &task_id);
    assert_ne!(completed.status, ShellStatus::Running);
    let owned = manager
        .list_jobs_for_session("session-a")
        .into_iter()
        .find(|job| job.id == task_id)
        .expect("A job remains visible to A");
    assert_eq!(owned.owner_session_id, "session-a");
    assert!(
        manager
            .drain_finished_jobs_with_evidence_for_session("session-b")
            .is_empty(),
        "B must not claim A's completion"
    );
    assert!(manager.has_finished_unreported_jobs_for_session("session-a"));
    let first = manager.drain_finished_jobs_with_evidence_for_session("session-a");
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].event.owner_session_id, "session-a");
    assert!(first[0].event.stdout_tail.contains("owned-by-a"));
    assert!(
        manager
            .drain_finished_jobs_with_evidence_for_session("session-a")
            .is_empty(),
        "A completion is delivered exactly once"
    );
}

#[test]
fn completion_evidence_preserves_arbitrary_stream_bytes() {
    use base64::Engine as _;

    let stdout = vec![b'o', 0, 0xff, b'k'];
    let stderr = vec![0xfe, b'e', b'r', b'r'];
    let evidence = ShellCompletionEvidence {
        event: ShellCompletionEvent {
            task_id: "shell_binary".to_string(),
            command: "binary-output".to_string(),
            status: ShellStatus::Completed,
            exit_code: Some(0),
            duration_ms: 17,
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            stdout_len: stdout.len(),
            stderr_len: stderr.len(),
            evidence_ref: None,
            linked_task_id: None,
            owner_agent_id: None,
            owner_agent_name: None,
            origin_tool_call_id: Some("tool-origin".to_string()),
            origin_turn_id: Some("turn-origin".to_string()),
            owner_session_id: "session-test".to_string(),
        },
        stdout: stdout.clone(),
        stderr: stderr.clone(),
        stdout_omitted: 0,
        stderr_omitted: 0,
    };

    let payload: serde_json::Value =
        serde_json::from_slice(&evidence.artifact_bytes()).expect("evidence JSON");
    assert_eq!(payload["stdout"]["encoding"], "base64");
    assert_eq!(payload["stderr"]["encoding"], "base64");
    assert_eq!(payload["origin_tool_call_id"], "tool-origin");
    assert_eq!(payload["origin_turn_id"], "turn-origin");
    let decoded_stdout = base64::engine::general_purpose::STANDARD
        .decode(payload["stdout"]["content"].as_str().expect("stdout data"))
        .expect("decode stdout");
    let decoded_stderr = base64::engine::general_purpose::STANDARD
        .decode(payload["stderr"]["content"].as_str().expect("stderr data"))
        .expect("decode stderr");
    assert_eq!(decoded_stdout, stdout);
    assert_eq!(decoded_stderr, stderr);
}

#[test]
#[cfg(unix)]
fn shell_execution_scrubs_parent_env_and_keeps_explicit_env() {
    let _guard = env_lock().lock().expect("env lock");
    let previous = std::env::var_os("DEEPSEEK_CHILD_ENV_SHELL_SECRET");
    unsafe {
        std::env::set_var("DEEPSEEK_CHILD_ENV_SHELL_SECRET", "parent-secret");
    }

    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    let mut extra = std::collections::HashMap::new();
    extra.insert(
        "DEEPSEEK_CHILD_ENV_EXPLICIT".to_string(),
        "explicit-value".to_string(),
    );

    let result = manager
        .execute_with_options_env(
            "sh -c 'printf \"%s\\n%s\\n\" \"${DEEPSEEK_CHILD_ENV_SHELL_SECRET-unset}\" \"${DEEPSEEK_CHILD_ENV_EXPLICIT-unset}\"'",
            None,
            5000,
            false,
            None,
            false,
            None,
            extra,
        )
        .expect("execute");

    match previous {
        Some(value) => unsafe {
            std::env::set_var("DEEPSEEK_CHILD_ENV_SHELL_SECRET", value);
        },
        None => unsafe {
            std::env::remove_var("DEEPSEEK_CHILD_ENV_SHELL_SECRET");
        },
    }

    assert_eq!(result.status, ShellStatus::Completed);
    assert_eq!(result.stdout, "unset\nexplicit-value\n");
}

#[test]
#[cfg(windows)]
fn shell_execution_preserves_custom_windows_sdk_root_env() {
    let _guard = env_lock().lock().expect("env lock");
    let previous_sdk = std::env::var_os("BIMRV_SDK_ROOT");
    let previous_secret = std::env::var_os("MY_SECRET_ROOT");
    unsafe {
        std::env::set_var("BIMRV_SDK_ROOT", r"F:\Lib\BimRv27.5");
        std::env::set_var("MY_SECRET_ROOT", r"F:\Secrets");
    }

    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    let command = if crate::shell_dispatcher::global_dispatcher()
        .kind()
        .is_powershell()
    {
        r#"[Console]::WriteLine($env:BIMRV_SDK_ROOT); if ($null -eq $env:MY_SECRET_ROOT) { [Console]::WriteLine("secret-unset") } else { [Console]::WriteLine("secret-set") }"#
            .to_string()
    } else {
        r#"echo %BIMRV_SDK_ROOT% & if defined MY_SECRET_ROOT (echo secret-set) else (echo secret-unset)"#
            .to_string()
    };

    let result = execute_shell(&mut manager, &command, None, 5000, false).expect("execute");

    unsafe {
        match previous_sdk {
            Some(value) => std::env::set_var("BIMRV_SDK_ROOT", value),
            None => std::env::remove_var("BIMRV_SDK_ROOT"),
        }
        match previous_secret {
            Some(value) => std::env::set_var("MY_SECRET_ROOT", value),
            None => std::env::remove_var("MY_SECRET_ROOT"),
        }
    }

    assert_eq!(result.status, ShellStatus::Completed);
    assert!(
        result.stdout.contains(r"F:\Lib\BimRv27.5"),
        "custom SDK root should reach exec_shell stdout: {:?}",
        result
    );
    assert!(
        result.stdout.contains("secret-unset"),
        "secret-like env should stay scrubbed: {:?}",
        result
    );
}

#[test]
fn test_sync_execution() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let result =
        execute_shell(&mut manager, &echo_command("hello"), None, 5000, false).expect("execute");

    assert_eq!(result.status, ShellStatus::Completed);
    assert!(result.stdout.contains("hello"));
    assert!(result.task_id.is_none());
}

#[test]
fn test_background_execution() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let result = execute_shell(
        &mut manager,
        &sleep_then_echo_command(1, "done"),
        None,
        5000,
        true,
    )
    .expect("execute");

    assert_eq!(result.status, ShellStatus::Running);
    assert!(result.task_id.is_some());

    let task_id = result
        .task_id
        .expect("background execution should return task_id");

    let final_result = wait_for_completed_shell(&mut manager, &task_id);

    assert_eq!(final_result.status, ShellStatus::Completed);
    assert!(final_result.stdout.contains("done"));
}

#[test]
fn test_timeout() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let result =
        execute_shell(&mut manager, &sleep_command(10), None, 1000, false).expect("execute");

    assert_eq!(result.status, ShellStatus::TimedOut);
}

#[test]
fn test_kill() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let result =
        execute_shell(&mut manager, &sleep_command(60), None, 5000, true).expect("execute");

    let task_id = result
        .task_id
        .expect("background execution should return task_id");

    // Kill it
    let killed = manager.kill(&task_id).expect("kill");
    assert_eq!(killed.status, ShellStatus::Killed);
}

#[test]
fn test_write_stdin_streams_output() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let result = manager
        .execute_with_options_env(
            &echo_stdin_command(),
            None,
            5000,
            true,
            None,
            false,
            None,
            HashMap::new(),
        )
        .expect("execute");

    let task_id = result
        .task_id
        .expect("background execution should return task_id");

    manager
        .write_stdin(&task_id, "hello\n", true)
        .expect("write stdin");

    let delta = manager
        .get_output_delta(&task_id, true, 5000)
        .expect("get_output_delta");

    assert!(delta.result.stdout.contains("hello"));

    let delta2 = manager
        .get_output_delta(&task_id, false, 0)
        .expect("get_output_delta");
    assert!(delta2.result.stdout.is_empty());
}

#[cfg(unix)]
const SYNC_STDIN_EOF_HELPER_ENV: &str = "CODEWHALE_SYNC_STDIN_EOF_HELPER";
#[cfg(unix)]
const SYNC_STDIN_EOF_RESULT_FILE_ENV: &str = "CODEWHALE_SYNC_STDIN_EOF_RESULT_FILE";

/// Helper half of
/// `sync_lane_without_stdin_data_gets_eof_not_inherited_stdin`: runs one
/// synchronous (background=false) stdin-reading command from a process whose
/// own stdin is a pipe the driver deliberately holds open, and records the
/// resulting status for the driver to judge.
#[cfg(unix)]
#[test]
fn sync_lane_stdin_eof_helper_process() {
    if std::env::var(SYNC_STDIN_EOF_HELPER_ENV).ok().as_deref() != Some("1") {
        return;
    }
    let result = ShellManager::new(std::env::temp_dir())
        .execute_with_options_env(
            &echo_stdin_command(),
            None,
            10_000,
            false,
            None,
            false,
            None,
            HashMap::new(),
        )
        .expect("sync execute in helper");
    std::fs::write(
        PathBuf::from(
            std::env::var(SYNC_STDIN_EOF_RESULT_FILE_ENV).expect("sync stdin result file"),
        ),
        format!("{:?}", result.status),
    )
    .expect("write sync stdin result file");
}

/// The sync lane's old default left the child inheriting the host's stdin
/// (std's `Stdio::inherit()`), so on a live TTY a stdin-reading command hung
/// or drew SIGTTIN. Reproduce deterministically: re-exec this test binary as
/// a helper whose own stdin is a pipe this process holds open, and run the
/// sync lane inside it. An inherited pipe can never EOF; `Stdio::null()`
/// gives the child an immediate end-of-file.
#[cfg(unix)]
#[test]
fn sync_lane_without_stdin_data_gets_eof_not_inherited_stdin() {
    let tmp = tempdir().expect("tempdir");
    let result_file = tmp.path().join("sync-stdin-result");
    let test_binary = std::env::current_exe().expect("current test binary");
    let mut helper = Command::new(&test_binary)
        .arg("--exact")
        .arg("tools::shell::tests::sync_lane_stdin_eof_helper_process")
        .arg("--nocapture")
        .env(SYNC_STDIN_EOF_HELPER_ENV, "1")
        .env(SYNC_STDIN_EOF_RESULT_FILE_ENV, &result_file)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sync stdin helper");
    // Hold the write end for the whole run: while it is open, an inherited
    // stdin can never reach EOF, which is exactly the old hang.
    let held_stdin = helper.stdin.take().expect("helper stdin pipe");
    let deadline = Instant::now() + Duration::from_secs(60);
    let status = loop {
        match helper.try_wait().expect("poll sync stdin helper") {
            Some(status) => break status,
            None => {
                assert!(
                    Instant::now() < deadline,
                    "sync-lane helper never finished; the lane is inheriting \
                     a never-EOF stdin"
                );
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    };
    drop(held_stdin);
    assert!(status.success(), "sync stdin helper failed: {status}");
    let outcome = std::fs::read_to_string(&result_file).expect("sync lane result file");
    assert_eq!(
        outcome, "Completed",
        "a sync command reading stdin with no stdin data must get EOF, not \
         inherited host stdin"
    );
}

#[test]
#[cfg(all(unix, not(target_env = "ohos")))]
fn background_tty_command_has_controlling_terminal() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let result = manager
        .execute_with_options_env(
            "sh -c 'exec 3<>/dev/tty && printf tty-ok && exec 3>&-'",
            None,
            5000,
            true,
            None,
            true,
            Some(ExecutionSandboxPolicy::DangerFullAccess),
            HashMap::new(),
        )
        .expect("execute tty command");

    let task_id = result
        .task_id
        .expect("background tty execution should return task_id");

    let done = manager
        .get_output(&task_id, true, 10_000)
        .expect("get tty command output");

    assert_eq!(done.status, ShellStatus::Completed);
    assert_eq!(done.exit_code, Some(0));
    assert!(
        done.stdout.contains("tty-ok"),
        "tty output should confirm /dev/tty opened; got {done:?}"
    );
}

#[test]
fn test_job_list_poll_cancel_and_stale_snapshot() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let started = execute_shell(
        &mut manager,
        &sleep_then_echo_command(1, "done"),
        None,
        5000,
        true,
    )
    .expect("execute");
    let task_id = started.task_id.expect("task id");
    manager
        .tag_linked_task(&task_id, Some("task_123".to_string()))
        .expect("tag linked task");

    let running = manager.list_jobs();
    let job = running
        .iter()
        .find(|job| job.id == task_id)
        .expect("running job");
    assert_eq!(job.status, ShellStatus::Running);
    assert_eq!(job.linked_task_id.as_deref(), Some("task_123"));
    assert!(job.command.contains("done"));
    assert_eq!(job.cwd, tmp.path());

    let completed = manager
        .poll_delta(&task_id, true, 5000)
        .expect("poll delta");
    assert_eq!(completed.result.status, ShellStatus::Completed);
    assert!(completed.result.stdout.contains("done"));

    let detail = manager.inspect_job(&task_id).expect("inspect");
    assert!(detail.stdout.contains("done"));
    assert_eq!(detail.snapshot.status, ShellStatus::Completed);

    manager.remember_stale_job(
        "shell_stale",
        "cargo test",
        tmp.path().to_path_buf(),
        Some("task_old".to_string()),
    );
    let stale = manager
        .list_jobs()
        .into_iter()
        .find(|job| job.id == "shell_stale")
        .expect("stale job");
    assert!(stale.stale);
    assert_eq!(stale.linked_task_id.as_deref(), Some("task_old"));
}

#[test]
fn running_job_snapshot_marks_no_output_stale_after_threshold() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let started =
        execute_shell(&mut manager, &sleep_command(5), None, 5000, true).expect("execute");
    let task_id = started.task_id.expect("task id");

    {
        let shell = manager.processes.get_mut(&task_id).expect("live shell");
        shell.last_output_at = Instant::now() - STALE_NO_OUTPUT_AFTER - Duration::from_millis(1);
    }

    let job = manager
        .list_jobs()
        .into_iter()
        .find(|job| job.id == task_id)
        .expect("running job");

    assert_eq!(job.status, ShellStatus::Running);
    assert!(job.stale, "silent running job should be marked stale");
    assert!(
        job.elapsed_since_output_ms
            .is_some_and(|elapsed| elapsed >= STALE_NO_OUTPUT_AFTER.as_millis() as u64),
        "elapsed no-output time should be exposed: {job:?}"
    );
}

#[test]
fn running_job_snapshot_keeps_recent_no_output_fresh() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let started =
        execute_shell(&mut manager, &sleep_command(5), None, 5000, true).expect("execute");
    let task_id = started.task_id.expect("task id");

    let job = manager
        .list_jobs()
        .into_iter()
        .find(|job| job.id == task_id)
        .expect("running job");

    assert_eq!(job.status, ShellStatus::Running);
    assert!(!job.stale, "fresh running job should not start stale");
    assert!(job.elapsed_since_output_ms.is_some());
}

#[test]
fn test_job_cancel_updates_completion_state() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let started =
        execute_shell(&mut manager, &sleep_command(60), None, 5000, true).expect("execute");
    let task_id = started.task_id.expect("task id");

    let killed = manager.kill(&task_id).expect("kill");
    assert_eq!(killed.status, ShellStatus::Killed);
    let job = manager.inspect_job(&task_id).expect("inspect");
    assert_eq!(job.snapshot.status, ShellStatus::Killed);
    assert!(!job.snapshot.stdin_available);
}

#[test]
fn test_output_truncation() {
    let long_output = "x".repeat(50_000);
    let (truncated, _meta) = truncate_with_meta(&long_output);

    assert!(truncated.len() < long_output.len());
    assert!(truncated.contains("truncated"));
}

#[test]
fn test_truncate_with_meta_reports_omission_counts() {
    let long_output = format!("line1\nline2\n{}", "x".repeat(60_000));
    let (truncated, meta) = truncate_with_meta(&long_output);

    assert!(meta.truncated);
    assert!(meta.original_len >= long_output.len());
    assert!(meta.omitted > 0);
    assert!(truncated.contains("bytes omitted"));
}

#[test]
fn network_restricted_hint_detects_silent_curl_failure() {
    let tmp = tempdir().expect("tempdir");
    let ctx = network_restricted_context(tmp.path());
    let result = failed_network_shell_result("000", "");

    let hint = shell_network_restricted_hint(
        &ctx,
        "curl -s -o /dev/null -w '%{http_code}' https://api.github.com",
        &result,
    )
    .expect("network-restricted hint");

    assert!(hint.contains("Plan mode"));
}

#[test]
fn sandbox_denied_hint_names_the_effective_posture() {
    // DGF-02: an approved write blocked by a read-only sandbox must come
    // back naming the sandbox as the blocker, never as a bare failure.
    let tmp = tempdir().expect("tempdir");
    let ctx =
        ToolContext::new(tmp.path()).with_elevated_sandbox_policy(ExecutionSandboxPolicy::ReadOnly);
    let mut result =
        failed_network_shell_result("", "sh: cannot create out.txt: Operation not permitted");
    result.sandbox_denied = true;

    let hint = shell_sandbox_denied_hint(&ctx, &result).expect("sandbox-denied hint");

    assert!(hint.contains("read-only"), "{hint}");
    assert!(hint.contains("Ask-only escalation"), "{hint}");
    assert!(
        hint.contains("retry this exact command once with sandbox_permissions"),
        "{hint}"
    );
    assert!(hint.contains("justification"), "{hint}");
}

#[test]
fn contract_bash_denial_surfaces_the_escalation_shape() {
    let tmp = tempdir().expect("tempdir");
    let ctx =
        ToolContext::new(tmp.path()).with_elevated_sandbox_policy(ExecutionSandboxPolicy::ReadOnly);
    let mut result = failed_network_shell_result("", "Operation not permitted");
    result.sandbox_denied = true;

    let error = finish_contract_bash_result(result, None, &ctx, false)
        .expect_err("sandbox denial is a failed call");

    assert!(
        error
            .to_string()
            .contains("retry this exact command once with sandbox_permissions"),
        "{error}"
    );
}

#[test]
fn sandbox_denied_hint_absent_without_denial_or_policy() {
    let tmp = tempdir().expect("tempdir");
    let ctx =
        ToolContext::new(tmp.path()).with_elevated_sandbox_policy(ExecutionSandboxPolicy::ReadOnly);
    let undenied = failed_network_shell_result("", "No such file or directory");
    assert!(shell_sandbox_denied_hint(&ctx, &undenied).is_none());

    let mut denied = failed_network_shell_result("", "");
    denied.sandbox_denied = true;
    let no_policy_ctx = ToolContext::new(tmp.path());
    assert!(shell_sandbox_denied_hint(&no_policy_ctx, &denied).is_none());
}

#[test]
fn shell_delta_result_surfaces_sandbox_denied_hint() {
    let tmp = tempdir().expect("tempdir");
    let ctx =
        ToolContext::new(tmp.path()).with_elevated_sandbox_policy(ExecutionSandboxPolicy::ReadOnly);
    let mut result = failed_network_shell_result("", "Operation not permitted");
    result.sandbox_denied = true;

    let tool_result = build_shell_delta_tool_result(
        ShellDeltaResult {
            command: "touch out.txt".to_string(),
            result,
            stdout_total_len: 0,
            stderr_total_len: 0,
        },
        &ctx,
    );

    assert!(
        tool_result
            .content
            .contains("The execution sandbox blocked this command"),
        "{}",
        tool_result.content
    );
    let metadata = tool_result.metadata.expect("metadata");
    assert!(metadata.get("sandbox_denied_hint").is_some());
}

#[test]
fn network_restricted_hint_ignores_local_failures() {
    let tmp = tempdir().expect("tempdir");
    let ctx = network_restricted_context(tmp.path());
    let result = failed_network_shell_result("", "No such file or directory");

    assert!(shell_network_restricted_hint(&ctx, "cat missing.txt", &result).is_none());
}

#[test]
fn shell_delta_result_surfaces_network_restricted_hint() {
    let tmp = tempdir().expect("tempdir");
    let ctx = network_restricted_context(tmp.path());
    let result = failed_network_shell_result("000", "");

    let tool_result = build_shell_delta_tool_result(
        ShellDeltaResult {
            command: "gh issue list".to_string(),
            result,
            stdout_total_len: 3,
            stderr_total_len: 0,
        },
        &ctx,
    );

    assert!(!tool_result.success);
    assert!(tool_result.content.starts_with("Shell command blocked"));
    let metadata = tool_result.metadata.expect("metadata");
    assert_eq!(
        metadata
            .get("sandbox_network_restricted")
            .and_then(Value::as_bool),
        Some(true)
    );
}

#[test]
fn shell_delta_result_exposes_lossless_high_exit_code_and_hex() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let mut result = failed_network_shell_result("", "");
    result.exit_code = Some(0xC000_0005);

    let tool_result = build_shell_delta_tool_result(
        ShellDeltaResult {
            command: "echo probe".to_string(),
            result,
            stdout_total_len: 0,
            stderr_total_len: 0,
        },
        &ctx,
    );

    assert!(
        tool_result
            .content
            .contains("exit code 3221225477 (0xC0000005)"),
        "{}",
        tool_result.content
    );
    let metadata = tool_result.metadata.expect("metadata");
    assert_eq!(metadata["exit_code"], json!(3221225477_i64));
    assert_eq!(metadata["exit_code_hex"], json!("0xC0000005"));
}

#[test]
fn shell_delta_result_surfaces_elapsed_time_in_content() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let mut result = failed_network_shell_result("", "");
    result.status = ShellStatus::Running;
    result.duration_ms = 42_500;
    result.task_id = Some("shell-7".to_string());

    let tool_result = build_shell_delta_tool_result(
        ShellDeltaResult {
            command: "cargo test --workspace".to_string(),
            result,
            stdout_total_len: 0,
            stderr_total_len: 0,
        },
        &ctx,
    );

    assert!(
        tool_result
            .content
            .starts_with("Task shell-7 still running after 42.5 s."),
        "{}",
        tool_result.content
    );
}

#[test]
fn shell_delta_timing_line_omits_task_id_when_unknown() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    // failed_network_shell_result: ShellStatus::Failed, duration_ms: 25, task_id: None.
    let result = failed_network_shell_result("", "");

    let tool_result = build_shell_delta_tool_result(
        ShellDeltaResult {
            command: "echo probe".to_string(),
            result,
            stdout_total_len: 0,
            stderr_total_len: 0,
        },
        &ctx,
    );

    assert!(
        tool_result.content.starts_with("Task failed after 25 ms."),
        "{}",
        tool_result.content
    );
}

#[test]
fn shell_delta_timing_line_phrases_cover_terminal_statuses() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    for (status, phrase) in [
        (ShellStatus::Completed, "completed"),
        (ShellStatus::Killed, "killed"),
        (ShellStatus::TimedOut, "timed out"),
    ] {
        let mut result = failed_network_shell_result("", "");
        result.status = status;
        result.duration_ms = 5_000;
        let tool_result = build_shell_delta_tool_result(
            ShellDeltaResult {
                command: "echo probe".to_string(),
                result,
                stdout_total_len: 0,
                stderr_total_len: 0,
            },
            &ctx,
        );
        assert!(
            tool_result
                .content
                .starts_with(&format!("Task {phrase} after 5 s.")),
            "{}",
            tool_result.content
        );
    }
}

#[test]
fn shell_delta_timing_line_handles_zero_duration() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let mut result = failed_network_shell_result("", "");
    result.status = ShellStatus::Completed;
    result.duration_ms = 0;
    let tool_result = build_shell_delta_tool_result(
        ShellDeltaResult {
            command: "echo probe".to_string(),
            result,
            stdout_total_len: 0,
            stderr_total_len: 0,
        },
        &ctx,
    );
    assert!(
        tool_result
            .content
            .starts_with("Task completed after 0 ms."),
        "{}",
        tool_result.content
    );
}

#[test]
fn shell_delta_timing_line_sits_below_network_hint() {
    let tmp = tempdir().expect("tempdir");
    let ctx = network_restricted_context(tmp.path());
    let result = failed_network_shell_result("000", "");
    let tool_result = build_shell_delta_tool_result(
        ShellDeltaResult {
            command: "gh issue list".to_string(),
            result,
            stdout_total_len: 3,
            stderr_total_len: 0,
        },
        &ctx,
    );
    let content = tool_result.content;
    let hint_pos = content.find("Shell command blocked").expect("hint present");
    let timing_pos = content
        .find("failed after 25 ms")
        .expect("timing line present");
    assert!(
        hint_pos < timing_pos,
        "hint must precede timing line: {content}"
    );
}

#[test]
fn shell_delta_result_includes_cargo_failure_summary() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let result = ShellResult {
        task_id: None,
        status: ShellStatus::Failed,
        exit_code: Some(101),
        stdout: "running 1 test\ntest tests::fails ... FAILED\n\nfailures:\n\n---- tests::fails stdout ----\nthread 'tests::fails' panicked at src/lib.rs:7:9:\nboom\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; finished in 0.00s\n".to_string(),
        stderr: "error: test failed, to rerun pass `--lib`".to_string(),
        duration_ms: 12,
        stdout_len: 0,
        stderr_len: 0,
        stdout_omitted: 0,
        stderr_omitted: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        sandboxed: false,
        sandbox_type: None,
        sandbox_denied: false,
    };

    let tool_result = build_shell_delta_tool_result(
        ShellDeltaResult {
            command: "cargo test".to_string(),
            result,
            stdout_total_len: 0,
            stderr_total_len: 0,
        },
        &ctx,
    );

    let metadata = tool_result.metadata.expect("metadata");
    assert_eq!(
        metadata["cargo_failure_summary"]["kind"],
        json!("test_failure")
    );
    assert!(
        metadata["cargo_failure_summary"]["summary"]
            .as_str()
            .unwrap()
            .contains("Failing tests: tests::fails")
    );
    assert!(
        metadata["summary"]
            .as_str()
            .unwrap()
            .contains("error: test failed")
    );
}

#[test]
fn shell_delta_result_keeps_existing_summary_for_generic_cargo_failure() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let result = ShellResult {
        task_id: None,
        status: ShellStatus::Failed,
        exit_code: Some(1),
        stdout: "build failed".to_string(),
        stderr: "command failed without structured cargo diagnostics".to_string(),
        duration_ms: 12,
        stdout_len: 0,
        stderr_len: 0,
        stdout_omitted: 0,
        stderr_omitted: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        sandboxed: false,
        sandbox_type: None,
        sandbox_denied: false,
    };

    let tool_result = build_shell_delta_tool_result(
        ShellDeltaResult {
            command: "cargo test".to_string(),
            result,
            stdout_total_len: 0,
            stderr_total_len: 0,
        },
        &ctx,
    );

    let metadata = tool_result.metadata.expect("metadata");
    assert!(metadata.get("cargo_failure_summary").is_none());
    assert_eq!(
        metadata["summary"],
        json!("command failed without structured cargo diagnostics")
    );
}

#[test]
fn shell_delta_result_surfaces_python_build_dependency_hint() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let result = ShellResult {
        task_id: None,
        status: ShellStatus::Failed,
        exit_code: Some(1),
        stdout: String::new(),
        stderr: "running build_ext\nModuleNotFoundError: No module named 'setuptools'\n"
            .to_string(),
        duration_ms: 12,
        stdout_len: 0,
        stderr_len: 72,
        stdout_omitted: 0,
        stderr_omitted: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        sandboxed: false,
        sandbox_type: None,
        sandbox_denied: false,
    };

    let tool_result = build_shell_delta_tool_result(
        ShellDeltaResult {
            command: "python setup.py build_ext --inplace".to_string(),
            result,
            stdout_total_len: 0,
            stderr_total_len: 72,
        },
        &ctx,
    );

    assert!(!tool_result.success);
    assert!(
        tool_result
            .content
            .starts_with("Python build dependency missing")
    );
    let metadata = tool_result.metadata.expect("metadata");
    assert_eq!(
        metadata["python_build_dependency_hint"]["kind"],
        json!("missing_setuptools")
    );
    assert!(
        metadata["python_build_dependency_hint"]["hint"]
            .as_str()
            .unwrap()
            .contains("setuptools")
    );
}

#[test]
fn test_summarize_output_strips_truncation_note() {
    let long_output = "x".repeat(60_000);
    let (truncated, _meta) = truncate_with_meta(&long_output);
    let summary = summarize_output(&truncated);
    assert!(!summary.contains("Output truncated at"));
}

#[tokio::test]
async fn test_exec_shell_metadata_includes_summaries() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let tool = BashTool::new("Bash");

    let result = tool
        .execute(json!({"command": echo_command("hello")}), &ctx)
        .await
        .expect("execute");
    assert!(result.success);

    let meta = result.metadata.expect("metadata");
    let summary = meta
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    assert!(summary.contains("hello"));
    assert!(meta.get("stdout_len").is_some());
    assert!(meta.get("stdout_truncated").is_some());
}

#[cfg(not(windows))]
#[tokio::test]
async fn test_exec_shell_combined_output_uses_single_stream() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let tool = BashTool::new("Bash");
    let command = "printf 'out\\n'; printf 'err\\n' >&2";

    let result = tool
        .execute(json!({"command": command, "combined_output": true}), &ctx)
        .await
        .expect("execute");
    assert!(result.success, "{}", result.content);
    assert!(result.content.contains("out"), "{}", result.content);
    assert!(result.content.contains("err"), "{}", result.content);

    let meta = result.metadata.expect("metadata");
    assert_eq!(
        meta.get("combined_output").and_then(Value::as_bool),
        Some(true)
    );
}

#[tokio::test]
async fn test_exec_shell_foreground_timeout_guides_background_rerun() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let tool = BashTool::new("Bash");

    let result = tool
        .execute(
            json!({
                "command": sleep_command(10),
                "timeout_ms": 1000
            }),
            &ctx,
        )
        .await
        .expect("execute");

    assert!(!result.success);
    // The rerun instruction has to be spelled in the canonical action form:
    // `exec_shell` / `task_shell_start` are not both dispatchable, and the
    // model can only reach the shell through `Bash`.
    assert!(
        result
            .content
            .contains("Bash action=\"run\" background=true")
    );
    assert!(result.content.contains("Bash action=\"wait\""));
    assert!(!result.content.contains("exec_shell"));
    assert!(result.content.contains("process killed"));
    let meta = result.metadata.expect("metadata");
    assert_eq!(meta.get("status").and_then(Value::as_str), Some("TimedOut"));
    let recovery = meta
        .get("foreground_timeout_recovery")
        .expect("timeout recovery metadata");
    assert_eq!(
        recovery
            .get("rerun_as")
            .and_then(|rerun| rerun.get("background"))
            .and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        recovery
            .get("rerun_as")
            .and_then(|rerun| rerun.get("tool"))
            .and_then(Value::as_str),
        Some("Bash")
    );
    let hint = recovery
        .get("hint")
        .and_then(Value::as_str)
        .unwrap_or_default();
    assert!(hint.contains("Bash action=\"wait\""), "{hint}");
    assert!(!hint.contains("exec_shell"), "{hint}");
    // The structured tool list is read by the model too; it must not hand
    // over names the registry does not resolve.
    let recommended = recovery.to_string();
    assert!(!recommended.contains("exec_shell"), "{recommended}");
}

#[test]
fn background_schema_distinguishes_temporary_jobs_from_persistent_services() {
    let schema = BashTool::new("Bash").input_schema();
    let d = schema["properties"]["background"]["description"]
        .as_str()
        .expect("background description");
    assert!(d.contains("killed") && d.contains("background:true") && d.contains("persist:true"));
}

#[tokio::test]
async fn test_exec_shell_foreground_cancel_kills_process() {
    let tmp = tempdir().expect("tempdir");
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let ctx = ToolContext::new(tmp.path()).with_cancel_token(cancel_token.clone());
    let command = sleep_command(30);

    let task = tokio::spawn(async move {
        BashTool::new("Bash")
            .execute(
                json!({
                    "command": command,
                    "timeout_ms": 600_000
                }),
                &ctx,
            )
            .await
            .expect("execute")
    });

    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel_token.cancel();

    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("foreground shell should observe cancellation")
        .expect("task should not panic");

    assert!(!result.success);
    assert!(result.content.contains("Command canceled"));
    let meta = result.metadata.expect("metadata");
    assert_eq!(meta.get("status").and_then(Value::as_str), Some("Killed"));
    assert_eq!(meta.get("canceled").and_then(Value::as_bool), Some(true));
}

#[tokio::test]
async fn lowercase_bash_preserves_observed_foreground_cancellation() {
    // Call the real tool directly so the native waiter, including in the
    // engine's same-poll race, gets the chance to observe Stop.
    for stopped_elsewhere in [false, true] {
        let workspace = tempdir().expect("tempdir");
        let cancellation = tokio_util::sync::CancellationToken::new();
        let context = ToolContext::new(workspace.path()).with_cancel_token(cancellation.clone());
        let shell_manager = context.shell_manager.clone();
        let command = sleep_command(30);
        let run = LowercaseBashTool.execute(json!({ "command": command }), &context);
        tokio::pin!(run);

        let job_id = tokio::select! {
            result = &mut run => panic!("shell completed before Stop: {result:?}"),
            job = wait_for_running_foreground_shell(&shell_manager) => job,
        };
        if stopped_elsewhere {
            let result = shell_manager.lock().expect("shell manager").kill(&job_id);
            assert_eq!(result.expect("external stop").status, ShellStatus::Killed);
        }
        cancellation.cancel();

        let result = tokio::time::timeout(Duration::from_secs(5), &mut run)
            .await
            .expect("foreground waiter observed the cancellation");
        let error = result.expect_err("stopped command has a terminal error");
        let message = match (stopped_elsewhere, &error) {
            (false, ToolError::Cancelled { message }) => message,
            (true, ToolError::ExecutionFailed { message, .. }) => {
                let metadata = error.metadata().expect("externally stopped shell metadata");
                assert_eq!(metadata["status"], "Killed");
                message
            }
            (stopped_elsewhere, error) => {
                panic!("unexpected error for stopped_elsewhere={stopped_elsewhere}: {error:?}");
            }
        };
        assert!(message.ends_with("Command aborted"), "{message}");
        let job = shell_manager
            .lock()
            .expect("shell manager")
            .list_jobs()
            .into_iter()
            .find(|job| job.id == job_id)
            .expect("same shell job");
        assert_eq!(job.status, ShellStatus::Killed);
    }
}

async fn wait_for_running_foreground_shell(shell_manager: &Mutex<ShellManager>) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(job) = shell_manager
                .lock()
                .expect("shell manager")
                .list_jobs()
                .into_iter()
                .find(|job| job.status == ShellStatus::Running)
            {
                return job.id;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("real foreground shell entered Running")
}

#[tokio::test]
async fn lowercase_bash_preserves_natural_exit_during_late_cancellation() {
    let workspace = tempdir().expect("tempdir");
    let cancellation = tokio_util::sync::CancellationToken::new();
    let context = ToolContext::new(workspace.path()).with_cancel_token(cancellation.clone());
    let shell_manager = context.shell_manager.clone();
    let powershell =
        "while (!(Test-Path -LiteralPath release)) { Start-Sleep -Milliseconds 10 }; exit 7";
    let command = if crate::shell_dispatcher::global_dispatcher()
        .kind()
        .is_powershell()
    {
        powershell.to_owned()
    } else if cfg!(windows) {
        format!(r#"powershell.exe -NoProfile -NonInteractive -Command "{powershell}""#)
    } else {
        "while [ ! -f release ]; do sleep 0.02; done; exit 7".to_owned()
    };
    let run = LowercaseBashTool.execute(json!({ "command": command }), &context);
    tokio::pin!(run);

    let job_id = tokio::select! {
        result = &mut run => panic!("shell completed before release: {result:?}"),
        job = wait_for_running_foreground_shell(&shell_manager) => job,
    };
    std::fs::write(workspace.path().join("release"), b"").expect("release process");
    // Observe the OS child without updating the shell manager's cached status,
    // and without polling the waiter until after it receives a late Stop.
    let exit = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let exit = {
                let mut manager = shell_manager.lock().expect("shell manager");
                let job = manager.processes.get_mut(&job_id).expect("same shell job");
                assert_eq!(job.status, ShellStatus::Running);
                job.child
                    .as_mut()
                    .expect("live child handle")
                    .try_wait()
                    .expect("poll OS child")
            };
            if let Some(exit) = exit {
                return exit;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("released foreground process exited");
    assert_eq!(exit.code, Some(7));
    cancellation.cancel();

    let error = tokio::time::timeout(Duration::from_secs(5), &mut run)
        .await
        .expect("waiter resolves after the late cancellation")
        .expect_err("nonzero exits remain errors");
    match &error {
        ToolError::ExecutionFailed { message, .. } => {
            assert!(message.ends_with("Command exited with code 7"), "{message}");
            let metadata = error.metadata().expect("natural failure metadata");
            assert_eq!(metadata["exit_code"], 7);
        }
        error => panic!("late cancellation replaced the natural failure: {error:?}"),
    }
    let snapshot = shell_manager
        .lock()
        .expect("shell manager")
        .get_output(&job_id, false, 0)
        .expect("same shell job");
    assert_eq!(snapshot.status, ShellStatus::Failed);
    assert_eq!(snapshot.exit_code, Some(7));
}

#[tokio::test]
async fn test_exec_shell_foreground_can_move_to_background() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let shell_manager = ctx.shell_manager.clone();
    let command = sleep_command(30);
    let task_ctx = ctx.clone();

    let task = tokio::spawn(async move {
        BashTool::new("Bash")
            .execute(
                json!({
                    "command": command,
                    "timeout_ms": 600_000
                }),
                &task_ctx,
            )
            .await
            .expect("execute")
    });

    tokio::time::sleep(Duration::from_millis(150)).await;
    shell_manager
        .lock()
        .expect("shell manager lock")
        .request_foreground_background();

    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("foreground shell should detach")
        .expect("task should not panic");

    assert!(result.success);
    assert!(
        result
            .content
            .contains("Foreground shell wait moved to /jobs")
    );
    // The detach message points the model at the wait action for early
    // output, and hands over the task_id it needs to make that call.
    assert!(
        result.content.contains("Bash action=\"wait\""),
        "{}",
        result.content
    );
    assert!(result.content.contains("task_id="), "{}", result.content);
    assert!(!result.content.contains("exec_shell"), "{}", result.content);

    let meta = result.metadata.expect("metadata");
    assert_eq!(meta.get("status").and_then(Value::as_str), Some("Running"));
    assert_eq!(
        meta.get("backgrounded").and_then(Value::as_bool),
        Some(true)
    );
    let task_id = meta
        .get("task_id")
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    let mut manager = shell_manager.lock().expect("shell manager lock");
    let job = manager.inspect_job(&task_id).expect("inspect job");
    assert_eq!(job.snapshot.status, ShellStatus::Running);
    let killed = manager.kill(&task_id).expect("kill");
    assert_eq!(killed.status, ShellStatus::Killed);
}

/// The foreground stdin contract survives a detach: the command keeps
/// running in the background, but its stdin was put at end-of-file at spawn
/// (so stdin readers exit instead of wedging), and a later `interact` says so
/// and points at the background lane instead of failing opaquely.
#[tokio::test]
async fn detached_foreground_command_reports_its_closed_stdin_on_interact() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let shell_manager = ctx.shell_manager.clone();
    let command = sleep_command(30);
    let task_ctx = ctx.clone();

    let task = tokio::spawn(async move {
        BashTool::new("Bash")
            .execute(
                json!({"command": command, "timeout_ms": 600_000}),
                &task_ctx,
            )
            .await
            .expect("execute")
    });
    tokio::time::sleep(Duration::from_millis(150)).await;
    shell_manager
        .lock()
        .expect("shell manager lock")
        .request_foreground_background();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("foreground shell should detach")
        .expect("task should not panic");
    let task_id = result
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("task_id"))
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    let mut manager = shell_manager.lock().expect("shell manager lock");
    assert_eq!(
        manager
            .inspect_job(&task_id)
            .expect("inspect job")
            .snapshot
            .status,
        ShellStatus::Running,
        "the detached command keeps running"
    );
    let error = manager
        .write_stdin(&task_id, "hello\n", false)
        .expect_err("stdin was closed at spawn by the foreground contract")
        .to_string();
    assert!(error.contains("end-of-file"), "{error}");
    assert!(error.contains("background=true"), "{error}");
    let killed = manager.kill(&task_id).expect("kill");
    assert_eq!(killed.status, ShellStatus::Killed);
}

#[tokio::test]
async fn lowercase_bash_foreground_detach_is_a_successful_running_receipt() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let shell_manager = ctx.shell_manager.clone();
    let command = sleep_command(30);
    let task_ctx = ctx.clone();

    let task = tokio::spawn(async move {
        LowercaseBashTool
            .execute(json!({"command": command}), &task_ctx)
            .await
            .expect("execute")
    });

    tokio::time::sleep(Duration::from_millis(150)).await;
    shell_manager
        .lock()
        .expect("shell manager lock")
        .request_foreground_background();

    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("foreground shell should detach")
        .expect("task should not panic");

    assert!(result.success, "{}", result.content);
    assert!(
        result.content.contains("moved to /jobs"),
        "{}",
        result.content
    );
    assert!(!result.content.contains("code -1"), "{}", result.content);
    let metadata = result.metadata.expect("metadata");
    assert_eq!(metadata["status"], "Running");
    assert_eq!(metadata["backgrounded"], true);
    let task_id = metadata["task_id"].as_str().expect("task id");

    let mut manager = shell_manager.lock().expect("shell manager lock");
    let job = manager.inspect_job(task_id).expect("inspect job");
    assert_eq!(job.snapshot.status, ShellStatus::Running);
    manager.kill(task_id).expect("kill test job");
}

#[tokio::test]
async fn test_exec_shell_wait_cancel_leaves_background_process_running() {
    let tmp = tempdir().expect("tempdir");
    let cancel_token = tokio_util::sync::CancellationToken::new();
    let ctx = ToolContext::new(tmp.path()).with_cancel_token(cancel_token.clone());
    let shell_manager = ctx.shell_manager.clone();
    let started = execute_shell(
        &mut shell_manager.lock().expect("shell manager lock"),
        &sleep_command(30),
        None,
        600_000,
        true,
    )
    .expect("execute");
    let task_id = started.task_id.expect("task id");
    let wait_task_id = task_id.clone();
    let task_ctx = ctx.clone();

    let task = tokio::spawn(async move {
        BashTool::new("Bash")
            .execute(
                json!({
                    "action": "wait",
                    "task_id": wait_task_id,
                    "timeout_ms": 600_000
                }),
                &task_ctx,
            )
            .await
            .expect("wait")
    });

    tokio::time::sleep(Duration::from_millis(150)).await;
    cancel_token.cancel();

    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("wait should observe cancellation")
        .expect("task should not panic");

    assert!(result.success);
    assert!(result.content.contains("still running"));
    let meta = result.metadata.expect("metadata");
    assert_eq!(meta.get("status").and_then(Value::as_str), Some("Running"));
    assert_eq!(
        meta.get("wait_canceled").and_then(Value::as_bool),
        Some(true)
    );

    let mut manager = shell_manager.lock().expect("shell manager lock");
    let job = manager.inspect_job(&task_id).expect("inspect job");
    assert_eq!(job.snapshot.status, ShellStatus::Running);
    let killed = manager.kill(&task_id).expect("kill");
    assert_eq!(killed.status, ShellStatus::Killed);
}

#[tokio::test]
async fn test_completed_background_shell_releases_process_handles() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let shell_manager = ctx.shell_manager.clone();
    let started = execute_shell(
        &mut shell_manager.lock().expect("shell manager lock"),
        &echo_command("done"),
        None,
        600_000,
        true,
    )
    .expect("execute");
    let task_id = started.task_id.expect("task id");

    let result = BashTool::alias("exec_shell_wait", "wait")
        .execute(
            json!({
                "task_id": task_id.clone(),
                "wait": true,
                "timeout_ms": BACKGROUND_COMPLETION_WAIT_MS
            }),
            &ctx,
        )
        .await
        .expect("wait");

    assert!(result.success);
    let mut manager = shell_manager.lock().expect("shell manager lock");
    let result = wait_for_completed_shell(&mut manager, &task_id);
    assert_eq!(result.status, ShellStatus::Completed);
    let shell = manager.processes.get_mut(&task_id).expect("tracked shell");
    shell.poll();
    assert_eq!(shell.status, ShellStatus::Completed);
    assert!(shell.stdin.is_none());
    assert!(shell.child.is_none());
    assert!(shell.stdout_thread.is_none());
    assert!(shell.stderr_thread.is_none());
}

#[cfg(unix)]
#[tokio::test]
async fn exec_shell_cancel_kills_descendant_process_group() {
    let tmp = tempdir().expect("tempdir");
    let pid_file = tmp.path().join("descendant.pid");
    let test_binary = std::env::current_exe().expect("current test binary");
    let command = format!(
        "{} --exact {} --nocapture",
        shlex::try_quote(&test_binary.display().to_string())
            .expect("test binary path contains a NUL byte"),
        shlex::try_quote("tools::shell::tests::shell_descendant_helper_process").unwrap(),
    );
    let ctx = ToolContext::new(tmp.path());
    let mut env = std::collections::HashMap::new();
    env.insert(SHELL_DESCENDANT_HELPER_ENV.to_string(), "1".to_string());
    env.insert(
        SHELL_DESCENDANT_PID_FILE_ENV.to_string(),
        pid_file.display().to_string(),
    );
    let started = ctx
        .shell_manager
        .lock()
        .expect("shell manager")
        .execute_with_options_env_for_session(
            &command,
            None,
            60_000,
            true,
            None,
            false,
            None,
            env,
            &ctx.state_namespace,
        )
        .expect("start descendant tree");
    let task_id = started.task_id.expect("task id");
    let descendant = wait_for_shell_pid_file(&pid_file);

    let result = BashTool::alias("exec_shell_cancel", "cancel")
        .execute(json!({"task_id": task_id}), &ctx)
        .await
        .expect("cancel process group");
    assert!(result.success);
    assert!(
        wait_for_shell_pid_exit(descendant),
        "descendant {descendant} survived shell process-group cancellation"
    );
}

#[tokio::test]
async fn test_exec_shell_cancel_tool_kills_background_process() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let shell_manager = ctx.shell_manager.clone();
    let started = execute_shell(
        &mut shell_manager.lock().expect("shell manager lock"),
        &sleep_command(30),
        None,
        600_000,
        true,
    )
    .expect("execute");
    let task_id = started.task_id.expect("task id");

    let result = BashTool::alias("exec_shell_cancel", "cancel")
        .execute(json!({ "task_id": task_id }), &ctx)
        .await
        .expect("cancel");

    assert!(result.success);
    assert!(result.content.contains("Canceled background command"));
    let meta = result.metadata.expect("metadata");
    assert_eq!(meta.get("status").and_then(Value::as_str), Some("Killed"));

    let task_id = meta
        .get("task_id")
        .and_then(Value::as_str)
        .expect("task id");
    let mut manager = shell_manager.lock().expect("shell manager lock");
    let job = manager.inspect_job(task_id).expect("inspect job");
    assert_eq!(job.snapshot.status, ShellStatus::Killed);
}

#[tokio::test]
async fn test_exec_shell_cancel_tool_can_kill_all_running_processes() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let shell_manager = ctx.shell_manager.clone();
    let first = execute_shell(
        &mut shell_manager.lock().expect("shell manager lock"),
        &sleep_command(30),
        None,
        600_000,
        true,
    )
    .expect("execute first")
    .task_id
    .expect("first task id");
    let second = execute_shell(
        &mut shell_manager.lock().expect("shell manager lock"),
        &sleep_command(30),
        None,
        600_000,
        true,
    )
    .expect("execute second")
    .task_id
    .expect("second task id");

    let result = BashTool::alias("exec_shell_cancel", "cancel")
        .execute(json!({ "all": true }), &ctx)
        .await
        .expect("cancel all");

    assert!(result.success);
    let meta = result.metadata.expect("metadata");
    assert_eq!(meta.get("status").and_then(Value::as_str), Some("Killed"));
    assert_eq!(meta.get("canceled").and_then(Value::as_u64), Some(2));

    let mut manager = shell_manager.lock().expect("shell manager lock");
    let first_job = manager.inspect_job(&first).expect("inspect first");
    let second_job = manager.inspect_job(&second).expect("inspect second");
    assert_eq!(first_job.snapshot.status, ShellStatus::Killed);
    assert_eq!(second_job.snapshot.status, ShellStatus::Killed);
}

fn make_failed_result(stderr: &str) -> ShellResult {
    ShellResult {
        task_id: None,
        status: ShellStatus::Failed,
        exit_code: Some(1),
        stdout: String::new(),
        stderr: stderr.to_string(),
        duration_ms: 0,
        stdout_len: 0,
        stderr_len: stderr.len(),
        stdout_omitted: 0,
        stderr_omitted: 0,
        stdout_truncated: false,
        sandboxed: false,
        sandbox_type: None,
        sandbox_denied: false,
        stderr_truncated: false,
    }
}

#[test]
fn test_macos_provenance_detected_by_activity_time_message() {
    let result = make_failed_result(
        "failed to update builder last activity time: open \
         /Users/user/.docker/buildx/activity/.tmp-abc: operation not permitted",
    );
    assert!(looks_like_macos_provenance_failure(&result));
}

#[test]
fn test_macos_provenance_detected_by_activity_path_and_eperm() {
    let result = make_failed_result(
        "error: open /home/user/.docker/buildx/activity/foo: operation not permitted",
    );
    assert!(looks_like_macos_provenance_failure(&result));
}

#[test]
fn test_macos_provenance_not_triggered_on_success() {
    let mut result = make_failed_result(
        "failed to update builder last activity time: open \
         /Users/user/.docker/buildx/activity/.tmp-abc: operation not permitted",
    );
    result.status = ShellStatus::Completed;
    result.exit_code = Some(0);
    assert!(!looks_like_macos_provenance_failure(&result));
}

#[test]
fn test_macos_provenance_not_triggered_on_unrelated_eperm() {
    let result = make_failed_result("open /some/other/path: operation not permitted");
    assert!(!looks_like_macos_provenance_failure(&result));
}

// Regression test for #828: shell spawns an orphaned background subprocess
// (simulating `nohup curl`) that keeps the pipe write-end open after the shell
// exits. collect_output() must not block indefinitely — it kills the whole
// process group first, allowing reader threads to get EOF and exit.
#[cfg(unix)]
#[test]
fn test_orphaned_subprocess_does_not_block_collect_output() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    // sh spawns `sleep 100 &` and exits; the sleep subprocess inherits the
    // pipe write-ends and would keep reader threads blocked without the fix.
    let result =
        execute_shell(&mut manager, "sh -c 'sleep 100 &'", None, 5000, true).expect("execute");
    let task_id = result.task_id.expect("task id");

    // Drive to completion with a tight timeout — must not hang.
    let done = manager
        .get_output(&task_id, true, 3000)
        .expect("get_output must complete, not hang");
    assert_eq!(done.status, ShellStatus::Completed);
}

#[cfg(unix)]
#[test]
fn foreground_shell_does_not_block_on_orphaned_subprocess_pipe() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let started = std::time::Instant::now();
    let result = execute_shell(&mut manager, "sh -c 'sleep 100 &'", None, 5000, false)
        .expect("foreground execute must complete, not hang");

    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "foreground execute blocked on descendant pipe handles"
    );
    assert_eq!(result.status, ShellStatus::Completed);
}

// Windows equivalent of the orphaned pipe-handle regression. `cmd /c start /b`
// launches a descendant process that inherits stdout/stderr and outlives the
// shell. Job-object cleanup must terminate that descendant before reader-thread
// joins, otherwise get_output() blocks until ping exits.
#[cfg(windows)]
#[test]
fn background_collection_does_not_block_on_detached_descendant_pipe() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let result = execute_shell(
        &mut manager,
        r#"cmd /c start "" /b ping 127.0.0.1 -n 4"#,
        None,
        5000,
        true,
    )
    .expect("execute");
    let task_id = result.task_id.expect("task id");

    let started = std::time::Instant::now();
    let done = manager
        .get_output(&task_id, true, 3000)
        .expect("get_output must complete, not hang");

    assert!(
        started.elapsed() < std::time::Duration::from_secs(6),
        "get_output blocked on descendant pipe handles"
    );
    assert_eq!(done.status, ShellStatus::Completed);
}

#[cfg(windows)]
#[test]
fn windows_job_terminate_denied_falls_back_to_child_kill() {
    let mut child = Command::new("ping")
        .args(["127.0.0.1", "-n", "20"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn ping");

    let job = WindowsJob::attach_to_child(&child).expect("attach job");
    let limited_job = duplicate_job_without_terminate_access(job);

    assert!(
        limited_job.terminate().is_err(),
        "limited job handle should not allow TerminateJobObject"
    );

    terminate_child_and_close_windows_job(Some(limited_job), &mut child)
        .expect("fallback child kill");

    let status = child
        .wait_timeout(std::time::Duration::from_secs(3))
        .expect("wait after fallback kill");
    assert!(
        status.is_some(),
        "fallback child kill should terminate child"
    );
}

#[cfg(windows)]
#[test]
fn windows_job_close_releases_foreground_reader_threads_when_terminate_denied() {
    let mut child = Command::new("ping")
        .args(["127.0.0.1", "-n", "8"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn ping");

    let job = WindowsJob::attach_to_child(&child).expect("attach job");
    let limited_job = duplicate_job_without_terminate_access(job);
    assert!(
        limited_job.terminate().is_err(),
        "limited job handle should not allow TerminateJobObject"
    );

    let stdout_handle = child.stdout.take().expect("stdout pipe");
    let stderr_handle = child.stderr.take().expect("stderr pipe");
    let stdout_thread = std::thread::spawn(move || {
        let mut reader = stdout_handle;
        let mut buf = Vec::new();
        let _ = reader.read_to_end(&mut buf);
        buf
    });
    let stderr_thread = std::thread::spawn(move || {
        let mut reader = stderr_handle;
        let mut buf = Vec::new();
        let _ = reader.read_to_end(&mut buf);
        buf
    });

    let started = std::time::Instant::now();
    terminate_and_close_windows_job(Some(limited_job));
    let _ = stdout_thread.join().unwrap_or_default();
    let _ = stderr_thread.join().unwrap_or_default();
    let status = child
        .wait_timeout(std::time::Duration::from_secs(3))
        .expect("wait after kill-on-close");

    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "reader joins waited for natural descendant exit instead of kill-on-close"
    );
    assert!(status.is_some(), "kill-on-close should terminate child");
}

#[cfg(windows)]
#[test]
fn windows_job_kill_on_close_releases_reader_threads_when_terminate_denied() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let result = execute_shell(
        &mut manager,
        r#"cmd /c start "" /b ping 127.0.0.1 -n 8"#,
        None,
        5000,
        true,
    )
    .expect("execute");
    let task_id = result.task_id.expect("task id");

    {
        let shell = manager
            .processes
            .get_mut(&task_id)
            .expect("background shell");
        let job = shell.windows_job.take().expect("windows job attached");
        let limited_job = duplicate_job_without_terminate_access(job);
        assert!(
            limited_job.terminate().is_err(),
            "limited job handle should not allow TerminateJobObject"
        );
        shell.windows_job = Some(limited_job);
    }

    let started = std::time::Instant::now();
    let done = manager
        .get_output(&task_id, true, 3000)
        .expect("get_output must complete via kill-on-close fallback");

    assert!(
        started.elapsed() < std::time::Duration::from_secs(4),
        "get_output waited for natural descendant exit instead of kill-on-close"
    );
    assert_eq!(done.status, ShellStatus::Completed);
}

#[cfg(windows)]
#[test]
fn killed_shell_does_not_wait_for_blocked_reader_threads() {
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let stdout_thread = std::thread::spawn(move || {
        let _ = release_rx.recv();
    });
    let now = std::time::Instant::now();
    let mut shell = BackgroundShell {
        id: "killed-reader".to_string(),
        owner_session_id: "windows-test-session".to_string(),
        command: "test".to_string(),
        working_dir: std::path::PathBuf::from("."),
        status: ShellStatus::Killed,
        exit_code: None,
        started_at: now,
        finished_at: Some(now),
        last_output_at: now,
        last_observed_output_len: 0,
        sandbox_type: SandboxType::None,
        ownership: ShellOwnership::Managed,
        linked_task_id: None,
        owner_agent: None,
        origin_tool_call_id: None,
        origin_turn_id: None,
        stdout_buffer: super::new_shared_raw_output(),
        stderr_buffer: None,
        heavy_permit: None,
        stdout_cursor: 0,
        stderr_cursor: 0,
        completion_reported: false,
        bounded_output: None,
        stdin: None,
        stdin_closed_at_eof: false,
        stdin_write_stalled: false,
        child: None,
        stop_unconfirmed: false,
        windows_job: None,
        stdout_thread: Some(stdout_thread),
        stderr_thread: None,
        work_lifecycle: None,
        lifecycle_seq: 0,
        last_lifecycle_status: None,
        last_lifecycle_bytes: 0,
    };

    let started = std::time::Instant::now();
    shell.collect_output();

    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "killed shell must not synchronously join a blocked reader"
    );
    release_tx.send(()).expect("release detached reader");
}

#[test]
fn test_list_jobs_cleans_up_completed_old_processes() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());

    let bg =
        execute_shell(&mut manager, &echo_command("bg"), None, 5000, true).expect("execute bg");
    let bg_id = bg.task_id.expect("bg task id");
    manager.get_output(&bg_id, true, 3000).expect("bg done");

    // Both the completed job and any tracking state should be present.
    assert!(!manager.processes.is_empty());

    // cleanup(ZERO) removes all completed processes immediately.
    manager.cleanup(Duration::ZERO);
    assert!(
        manager.processes.is_empty(),
        "completed processes should be evicted by cleanup"
    );
}

/// Regression for #1691: a `git commit -m "feat: complete sub-pages"` shell
/// command must reach the OS shell with its quoted message intact (one argv
/// slot), never split into `feat:` / `complete` / `sub-pages"`.
#[test]
fn issue_1691_quoted_commit_message_round_trips() {
    let cmd = r#"git commit -m "feat: complete sub-pages""#;
    let spec = CommandSpec::shell(
        cmd,
        std::path::PathBuf::from("/tmp"),
        Duration::from_secs(5),
    );

    let dispatcher = crate::shell_dispatcher::global_dispatcher();
    // The whole command (with quotes) is a single argv entry. The actual
    // shell binary can vary by platform — and the dispatcher may wrap the
    // payload (encoding prefix, exit-code capture) — but the payload itself
    // must stay intact in ONE shell arg. We never split the command string
    // ourselves. This single-line ASCII command never takes the PowerShell
    // temp `-File` path, so the payload stays on the argv.
    assert_eq!(spec.program, dispatcher.kind().binary());
    let carriers = spec
        .args
        .iter()
        .filter(|arg| arg.contains(r#""feat: complete sub-pages""#))
        .count();
    assert_eq!(carriers, 1, "args: {:?}", spec.args);
    assert!(
        !spec
            .args
            .iter()
            .any(|arg| arg == "feat:" || arg == "complete" || arg == "sub-pages\""),
        "args: {:?}",
        spec.args
    );
    assert_eq!(spec.display_command(), cmd);

    let mut built = Command::new(&spec.program);
    push_shell_args(&mut built, &spec.program, &spec.args);
    let got: Vec<String> = built
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(got, spec.args);
}

/// When no `cwd` is provided, the shell should run in `context.workspace`,
/// not in the ShellManager's default_workspace. This ensures sub-agents in
/// worktrees run commands in the worktree directory rather than the parent.
///
/// Without the `context.workspace` default (stashed): runs in sm_dir → FAILS
/// With the `context.workspace` default (unstashed): runs in ctx_dir → PASSES
#[tokio::test]
async fn default_cwd_uses_context_workspace_not_shell_manager_default() {
    let ctx_dir = tempdir().expect("ctx tempdir");
    let sm_dir = tempdir().expect("sm tempdir");

    // Create distinct dirs — write a marker in each so we can tell them apart.
    std::fs::write(ctx_dir.path().join("I_AM_CTX_DIR"), "").unwrap();
    std::fs::write(sm_dir.path().join("I_AM_SM_DIR"), "").unwrap();

    // ToolContext whose workspace is ctx_dir...
    let ctx = ToolContext::new(ctx_dir.path())
        // ...but whose ShellManager's default_workspace is sm_dir.
        .with_shell_manager(new_shared_shell_manager(sm_dir.path().to_path_buf()));

    // Assert directory identity through marker files instead of comparing the
    // shell's printed path. PowerShell and `canonicalize` can spell the same
    // Windows path differently (for example, with a verbatim-path prefix).
    let command = if cfg!(windows) {
        "if (Test-Path -LiteralPath 'I_AM_CTX_DIR') { Write-Output 'context-workspace' } elseif (Test-Path -LiteralPath 'I_AM_SM_DIR') { Write-Output 'manager-workspace' } else { Write-Output 'missing-workspace' }"
    } else {
        "if [ -f I_AM_CTX_DIR ]; then printf 'context-workspace'; elif [ -f I_AM_SM_DIR ]; then printf 'manager-workspace'; else printf 'missing-workspace'; fi"
    };
    let result = BashTool::new("Bash")
        .execute(json!({"command": command}), &ctx)
        .await
        .expect("shell execute");
    assert!(result.success, "command failed: {:?}", result.content);

    assert!(
        result
            .content
            .lines()
            .any(|line| line.trim() == "context-workspace"),
        "expected context.workspace marker, but shell reported: {:?}",
        result.content
    );
}

// ── Kill-path overshoot regression tests (FINISH-0.9.4 #52 multiplier 2) ─────
//
// The foreground Bash kill path must return at ~timeout + a small bounded
// grace, even when the command ignores SIGTERM or a descendant escapes the
// process group while holding the output pipe open. Before the fix, an
// escaped descendant wedged the blocking reader-thread join inside kill()
// until the descendant exited on its own (observed: ~180s past a 120s
// timeout in the wild).

#[cfg(unix)]
const SHELL_SIGTERM_HELPER_ENV: &str = "CODEWHALE_SHELL_SIGTERM_HELPER";
#[cfg(unix)]
const SHELL_ESCAPE_HELPER_ENV: &str = "CODEWHALE_SHELL_ESCAPE_HELPER";
#[cfg(unix)]
const SHELL_ESCAPED_GRANDCHILD_ENV: &str = "CODEWHALE_SHELL_ESCAPED_GRANDCHILD";

/// Helper role: ignore SIGTERM and idle. Runs as the shell's direct child
/// (same process group), so only the SIGKILL escalation can stop it.
#[cfg(unix)]
#[test]
fn shell_sigterm_ignoring_helper_process() {
    if std::env::var(SHELL_SIGTERM_HELPER_ENV).ok().as_deref() != Some("1") {
        return;
    }
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    let pid_file = PathBuf::from(
        std::env::var(SHELL_DESCENDANT_PID_FILE_ENV).expect("sigterm helper pid file"),
    );
    std::fs::write(pid_file, std::process::id().to_string()).expect("write sigterm helper pid");
    loop {
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Helper role: spawn a grandchild in its OWN process group (escaping the
/// shell's group) that inherits the output pipe, then exit immediately. The
/// wrapper shell keeps running (`sleep` after `&`), so the job stays Running
/// while the escaped grandchild holds the reader thread's pipe open.
#[cfg(unix)]
// The grandchild deliberately outlives this helper and is never wait()ed on —
// escaping reaping is exactly what the regression exercises; the test reaps
// it directly via SIGKILL at the end.
#[allow(clippy::zombie_processes)]
#[test]
fn shell_group_escape_helper_process() {
    if std::env::var(SHELL_ESCAPE_HELPER_ENV).ok().as_deref() != Some("1") {
        return;
    }
    let test_binary = std::env::current_exe().expect("current test binary");
    let pid_file = std::env::var(SHELL_DESCENDANT_PID_FILE_ENV).expect("escape pid file");
    let mut cmd = Command::new(test_binary);
    cmd.arg("--exact")
        .arg("tools::shell::tests::shell_escaped_grandchild_helper_process")
        .arg("--nocapture")
        .env(SHELL_ESCAPED_GRANDCHILD_ENV, "1")
        .env(SHELL_DESCENDANT_PID_FILE_ENV, pid_file);
    // A distinct process group is enough to escape `kill(-wrapper_pgid)`;
    // stdout/stderr are inherited, so the grandchild keeps the pipe open.
    #[cfg(unix)]
    cmd.process_group(0);
    let _child = cmd.spawn().expect("spawn escaped grandchild");
}

/// Helper role: the escaped grandchild — ignores SIGTERM, reports its pid,
/// then idles (holding the inherited output pipe open the whole time).
#[cfg(unix)]
#[test]
fn shell_escaped_grandchild_helper_process() {
    if std::env::var(SHELL_ESCAPED_GRANDCHILD_ENV).ok().as_deref() != Some("1") {
        return;
    }
    unsafe {
        libc::signal(libc::SIGTERM, libc::SIG_IGN);
    }
    let pid_file =
        PathBuf::from(std::env::var(SHELL_DESCENDANT_PID_FILE_ENV).expect("grandchild pid file"));
    std::fs::write(pid_file, std::process::id().to_string()).expect("write grandchild pid");
    std::thread::sleep(Duration::from_secs(30));
}

/// Required regression: a foreground command that ignores SIGTERM must be
/// dead and the tool must have returned within timeout + a small grace
/// (2s timeout, assert wall < 10s).
#[cfg(unix)]
#[tokio::test]
async fn foreground_timeout_kills_sigterm_ignoring_command_within_grace() {
    let tmp = tempdir().expect("tempdir");
    let pid_file = tmp.path().join("sigterm-helper.pid");
    let test_binary = std::env::current_exe().expect("current test binary");
    let command = format!(
        "{SHELL_SIGTERM_HELPER_ENV}=1 {SHELL_DESCENDANT_PID_FILE_ENV}={} exec {} --exact {} --nocapture",
        shlex::try_quote(&pid_file.display().to_string())
            .expect("pid file path contains a NUL byte"),
        shlex::try_quote(&test_binary.display().to_string())
            .expect("test binary path contains a NUL byte"),
        shlex::try_quote("tools::shell::tests::shell_sigterm_ignoring_helper_process").unwrap(),
    );
    let ctx = ToolContext::new(tmp.path());

    let started = Instant::now();
    let result = BashTool::new("Bash")
        .execute(json!({"command": command, "timeout_ms": 2_000}), &ctx)
        .await
        .expect("execute");
    let wall = started.elapsed();

    assert!(!result.success);
    let meta = result.metadata.expect("metadata");
    assert_eq!(meta.get("status").and_then(Value::as_str), Some("TimedOut"));
    assert!(
        wall < Duration::from_secs(10),
        "kill path overshot the 2s timeout: wall {wall:?}"
    );
    let helper_pid = wait_for_shell_pid_file(&pid_file);
    assert!(
        wait_for_shell_pid_exit(helper_pid),
        "SIGTERM-ignoring helper {helper_pid} survived the timeout kill"
    );
}

/// Regression for the ~180s kill-path overshoot: a descendant that escaped
/// the process group keeps the output pipe open after the group is killed.
/// kill() must still return within a bounded grace instead of blocking on
/// the reader-thread join until the descendant exits on its own.
#[cfg(unix)]
#[tokio::test]
async fn kill_returns_promptly_when_escaped_descendant_holds_pipe_open() {
    let tmp = tempdir().expect("tempdir");
    let pid_file = tmp.path().join("escaped-grandchild.pid");
    let test_binary = std::env::current_exe().expect("current test binary");
    let command = format!(
        "{SHELL_ESCAPE_HELPER_ENV}=1 {SHELL_DESCENDANT_PID_FILE_ENV}={} {} --exact {} --nocapture & sleep 60",
        shlex::try_quote(&pid_file.display().to_string())
            .expect("pid file path contains a NUL byte"),
        shlex::try_quote(&test_binary.display().to_string())
            .expect("test binary path contains a NUL byte"),
        shlex::try_quote("tools::shell::tests::shell_group_escape_helper_process").unwrap(),
    );
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    let started_bg =
        execute_shell(&mut manager, &command, None, 600_000, true).expect("start wrapper");
    let task_id = started_bg.task_id.expect("task id");
    let grandchild = wait_for_shell_pid_file(&pid_file);

    let started = Instant::now();
    let killed = manager.kill(&task_id).expect("kill");
    let wall = started.elapsed();

    assert_eq!(killed.status, ShellStatus::Killed);
    assert!(
        wall < Duration::from_secs(10),
        "kill blocked {wall:?} on a reader wedged by an escaped descendant"
    );

    // Cleanup: the escaped grandchild is out of reach of the group kill by
    // construction; reap it directly so the test does not leak a sleeper.
    unsafe {
        libc::kill(grandchild, libc::SIGKILL);
    }
    assert!(wait_for_shell_pid_exit(grandchild));
}

/// `Bash` was the only action wrapper whose catch-all fell through to its most
/// dangerous branch: an unrecognised action ran the command instead.
#[tokio::test]
async fn unknown_bash_action_is_refused_instead_of_running_the_command() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path().to_path_buf());
    let marker = workspace.path().join("should-not-exist");

    let error = BashTool::new("Bash")
        .execute(
            json!({
                "action": "kill",
                "command": format!("touch {}", marker.display()),
            }),
            &context,
        )
        .await
        .expect_err("unknown action must be refused");

    let message = error.to_string();
    assert!(message.contains("Unknown Bash action"), "{message}");
    assert!(message.contains("kill"), "{message}");
    assert!(
        message.contains("run, wait, interact, cancel"),
        "must name the actions that dispatch: {message}"
    );
    assert!(!marker.exists(), "the command must not have run");
}

/// The same hole one type down. `and_then(as_str).unwrap_or("run")` read a
/// non-string `action` as absent and fell through to the branch that executes
/// arbitrary code, so `Bash{action: 3, command: "…"}` ran the command. `File`,
/// `Git`, `Web`, and `Run` all refuse a non-string action; the tool that runs
/// shell commands must not be the lenient one.
#[tokio::test]
async fn non_string_bash_action_is_refused_instead_of_running_the_command() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path().to_path_buf());

    for action in [json!(3), json!(true), json!(["run"]), json!({"run": true})] {
        let marker = workspace.path().join(format!("marker-{action}"));
        let error = BashTool::new("Bash")
            .execute(
                json!({
                    "action": action,
                    "command": format!("touch {}", marker.display()),
                }),
                &context,
            )
            .await
            .expect_err("a non-string action must be refused");

        let message = error.to_string();
        assert!(
            message.contains("'action'"),
            "must name the parameter: {message}"
        );
        assert!(
            message.contains("must be a string"),
            "must name the expected type: {message}"
        );
        assert!(!marker.exists(), "the command must not have run: {action}");
    }
}

/// The same hole for the data fields (2026-08-04 review). A non-string
/// `stdin` was silently dropped — the command ran with NO stdin and reported
/// success, the silent-drop failure this lane exists to close. A non-string
/// `cwd` silently ran in the workspace default. And a numeric `task_id` was
/// reported as "missing", steering the model's retry the wrong way.
#[tokio::test]
async fn wrongly_typed_stdin_cwd_and_task_id_are_refused_not_dropped() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path().to_path_buf());

    let marker = workspace.path().join("stdin-marker");
    let error = BashTool::new("Bash")
        .execute(
            json!({
                "command": format!("touch {}", marker.display()),
                "stdin": 12345,
            }),
            &context,
        )
        .await
        .expect_err("non-string stdin must be refused, never silently dropped");
    let message = error.to_string();
    assert!(message.contains("'stdin'"), "names the field: {message}");
    assert!(
        message.contains("must be a string"),
        "names the expected type: {message}"
    );
    assert!(!marker.exists(), "the command must not have run");

    let error = BashTool::new("Bash")
        .execute(json!({ "command": "pwd", "cwd": 123 }), &context)
        .await
        .expect_err("non-string cwd must be refused, never defaulted");
    assert!(error.to_string().contains("'cwd'"), "{error}");

    let error = BashTool::new("Bash")
        .execute(json!({ "action": "wait", "task_id": 42 }), &context)
        .await
        .expect_err("non-string task_id is a type error");
    let message = error.to_string();
    assert!(
        message.contains("'task_id'") && message.contains("must be a string"),
        "a supplied-but-mistyped task_id must not read as missing: {message}"
    );
}

/// `null` is the wire spelling of absence, and `action` documents a `run`
/// default — so the strictness above must not swallow the default.
#[tokio::test]
async fn absent_or_null_bash_action_still_defaults_to_run() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path().to_path_buf());

    for input in [
        json!({"command": "echo defaulted"}),
        json!({"action": null, "command": "echo defaulted"}),
    ] {
        let result = BashTool::new("Bash")
            .execute(input.clone(), &context)
            .await
            .unwrap_or_else(|err| panic!("{input} must still run: {err}"));
        assert!(result.success, "{input}: {}", result.content);
        assert!(result.content.contains("defaulted"), "{}", result.content);
    }
}

/// Negative case for the strictness above: every legitimate action still
/// dispatches to its own handler rather than the action refusal. `wait`,
/// `interact`, and `cancel` are checked by the error they raise *after*
/// dispatch (a missing/unknown task), which only their own handlers produce.
#[tokio::test]
async fn every_valid_bash_action_still_dispatches() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path().to_path_buf());
    let tool = BashTool::new("Bash");

    let ran = tool
        .execute(
            json!({"action": "run", "command": "echo dispatched"}),
            &context,
        )
        .await
        .expect("action=run must dispatch");
    assert!(ran.success, "{}", ran.content);

    for input in [
        json!({"action": "wait", "task_id": "no-such-task"}),
        json!({"action": "interact", "task_id": "no-such-task", "stdin": "y\n"}),
        json!({"action": "cancel", "task_id": "no-such-task"}),
    ] {
        let outcome = tool.execute(input.clone(), &context).await;
        let message = match outcome {
            Ok(result) => result.content,
            Err(err) => err.to_string(),
        };
        assert!(
            !message.contains("Unknown Bash action") && !message.contains("must be a string"),
            "{input} must reach its own handler, got: {message}"
        );
    }

    // `cancel` with `all` needs no task at all and must stay a success.
    let cancelled = tool
        .execute(json!({"action": "cancel", "all": true}), &context)
        .await
        .expect("action=cancel all=true must dispatch");
    assert!(cancelled.success, "{}", cancelled.content);
}

/// The stdin aliases were real but undocumented: a model that wrote `input`
/// or `data` got them honoured with nothing in the schema saying so, and a
/// maintainer reading the schema would have removed them as dead. Advertise
/// them, and hold every spelling to the same behavior.
#[tokio::test]
async fn every_advertised_stdin_spelling_reaches_the_command() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path().to_path_buf());
    let schema = BashTool::new("Bash").input_schema();

    // `cat` is Unix-only; the dispatcher runs PowerShell or `cmd` on Windows,
    // where it is either absent or an alias for `Get-Content`, which reads a
    // file and not stdin. Ask for this platform's echo-stdin spelling — the
    // same helper `test_write_stdin_streams_output` uses.
    let echo_stdin = echo_stdin_command();
    for spelling in ["stdin", "input", "data"] {
        assert!(
            schema["properties"][spelling].is_object(),
            "`{spelling}` is honoured at runtime and must be advertised"
        );
        let result = BashTool::new("Bash")
            .execute(
                json!({"command": echo_stdin, spelling: "PIPED_THROUGH_ALIAS\n"}),
                &context,
            )
            .await
            .unwrap_or_else(|err| panic!("`{spelling}` must deliver stdin: {err}"));
        assert!(
            result.content.contains("PIPED_THROUGH_ALIAS"),
            "`{spelling}` did not reach the command: {}",
            result.content
        );
    }

    // `id` is the same undocumented shape one parameter over.
    assert!(
        schema["properties"]["id"].is_object(),
        "`id` is accepted for `task_id` at runtime and must be advertised"
    );
    assert!(
        schema["properties"]["task_id"]["description"]
            .as_str()
            .is_some_and(|text| text.contains("`id`")),
        "task_id must name its alias"
    );
}

/// The schema declared no `required` key at all, so `Bash{}` — no command, no
/// task — was schema-valid for the tool that runs shell commands. What is
/// required is per-action, so it is spelled as root `anyOf` required groups,
/// the same shape `finance` and `apply_patch` already use.
#[test]
fn bash_schema_declares_what_each_action_requires() {
    let schema = BashTool::new("Bash").input_schema();
    let groups: Vec<Vec<String>> = schema["anyOf"]
        .as_array()
        .expect("root anyOf required groups")
        .iter()
        .map(|group| {
            group["required"]
                .as_array()
                .expect("required group")
                .iter()
                .map(|name| name.as_str().expect("required name").to_string())
                .collect()
        })
        .collect();

    for expected in [["command"], ["task_id"], ["id"], ["all"]] {
        assert!(
            groups.iter().any(|group| group.as_slice() == expected),
            "missing required group {expected:?} in {groups:?}"
        );
    }
    // A required name the same schema does not advertise would be
    // unsatisfiable: the model could not learn what to send.
    for group in &groups {
        for name in group {
            assert!(
                schema["properties"][name].is_object(),
                "`{name}` is required but not advertised"
            );
        }
    }
}

/// A root `anyOf` is not portable to every provider, so prove the fallback
/// the sanitizer promises: Responses/xAI drop root composition, and the
/// constraint has to survive as a description note rather than vanishing.
#[test]
fn bash_required_groups_survive_a_provider_that_drops_root_composition() {
    let mut schema = BashTool::new("Bash").input_schema();
    let note = crate::tools::schema_sanitize::sanitize_for_responses(&mut schema)
        .expect("dropped required groups must be restated for the model");

    assert!(note.contains("At least one"), "{note}");
    for name in ["`command`", "`task_id`", "`id`", "`all`"] {
        assert!(note.contains(name), "note must name {name}: {note}");
    }
    assert_eq!(schema["type"], "object");
    assert!(schema.get("anyOf").is_none(), "root anyOf must be removed");
    assert!(schema["properties"]["command"].is_object());
}

/// Every hint in this file has to name a tool the model can actually call.
/// `exec_shell` / `exec_shell_wait` were retired in v0.9.3.
#[test]
fn shell_recovery_hints_name_only_dispatchable_tools() {
    assert!(!FOREGROUND_TIMEOUT_RECOVERY_HINT.contains("exec_shell"));
    assert!(FOREGROUND_TIMEOUT_RECOVERY_HINT.contains("Bash"));
    assert!(FOREGROUND_TIMEOUT_RECOVERY_HINT.contains("action=\"wait\""));
}

/// One documented default hid three real ones: `wait` uses 30s and
/// `interact` 1s, so a model omitting `timeout_ms` on `wait` got a quarter of
/// the timeout the schema promised.
#[test]
fn timeout_ms_description_covers_every_action_default() {
    let schema = BashTool::new("Bash").input_schema();
    let description = schema["properties"]["timeout_ms"]["description"]
        .as_str()
        .expect("timeout_ms description");

    for expected in ["120000", "600000", "30000", "1000"] {
        assert!(
            description.contains(expected),
            "missing {expected}: {description}"
        );
    }
}

#[cfg(unix)]
fn authorized_persistent_service_context(workspace: &Path) -> ToolContext {
    let mut context = ToolContext::new(workspace.to_path_buf())
        .with_elevated_sandbox_policy(ExecutionSandboxPolicy::DangerFullAccess);
    context.persist_services_enabled = true;
    context.tool_authority = None;
    context.shell_policy = ShellPolicy::Full;
    context.auto_approve = true;
    context
}

#[cfg(unix)]
fn persistent_service_test_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[cfg(unix)]
#[tokio::test]
async fn persistent_service_requires_explicit_headless_exec_authority() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path().to_path_buf());

    let error = BashTool::new("Bash")
        .execute(
            json!({
                "action": "run",
                "command": "sleep 30",
                "background": true,
                "persist": true,
            }),
            &context,
        )
        .await
        .expect_err("ordinary tool contexts must reject ownership transfer");

    assert!(error.to_string().contains("real headless `codewhale exec`"));
}

#[cfg(unix)]
#[tokio::test]
async fn committed_persistent_service_survives_manager_drop_and_reports_identity() {
    let _guard = persistent_service_test_lock().lock().await;
    let workspace = tempdir().expect("workspace");
    let marker = workspace.path().join("persistent-service-finished");
    let context = authorized_persistent_service_context(workspace.path());

    let result = BashTool::new("Bash")
        .execute(
            json!({
                "action": "run",
                "command": format!("sleep 1; printf released > '{}'", marker.display()),
                "background": true,
                "persist": true,
            }),
            &context,
        )
        .await
        .expect("stage persistent service");
    assert!(result.success, "{result:?}");
    assert_eq!(
        result
            .metadata
            .as_ref()
            .and_then(|metadata| metadata["ownership"].as_str()),
        Some("managed_pending_exec_success")
    );
    let task_id = result.metadata.as_ref().unwrap()["task_id"]
        .as_str()
        .expect("task id")
        .to_string();

    let receipts = context
        .shell_manager
        .lock()
        .expect("shell manager")
        .commit_persistent_services()
        .expect("commit persistent service");
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].task_id, task_id);
    assert_eq!(receipts[0].process_group_id, receipts[0].pid);
    assert_eq!(receipts[0].ownership, "external");

    drop(context);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(
        marker.exists(),
        "released service must survive Codewhale manager teardown"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn signal_cleanup_kills_staged_persistent_service_group() {
    let _guard = persistent_service_test_lock().lock().await;
    let workspace = tempdir().expect("workspace");
    let context = authorized_persistent_service_context(workspace.path());

    let result = BashTool::new("Bash")
        .execute(
            json!({
                "action": "run",
                "command": "sleep 30",
                "background": true,
                "persist": true,
            }),
            &context,
        )
        .await
        .expect("stage persistent service");
    let task_id = result.metadata.as_ref().unwrap()["task_id"]
        .as_str()
        .expect("task id")
        .to_string();
    let pid = context
        .shell_manager
        .lock()
        .expect("shell manager")
        .processes[&task_id]
        .child
        .as_ref()
        .and_then(ShellChild::process_id)
        .expect("persistent process id");

    abort_pending_persistent_process_groups_for_exit();
    let pid = i32::try_from(pid).expect("pid fits pid_t");
    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        let mut status = 0;
        // SAFETY: `pid` is the direct child owned by this test's manager; the
        // nonblocking wait only reaps that exact process.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if waited == pid {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "signal cleanup must kill the staged service process group"
        );
        std::thread::sleep(Duration::from_millis(25));
    };
    assert!(libc::WIFSIGNALED(status));
    assert_eq!(libc::WTERMSIG(status), libc::SIGKILL);
}

// === #5472: in-memory retention must be bounded ===

/// ~1.1 MB on stdout, fast: 30,000 lines of 37 bytes.
#[cfg(unix)]
fn chatty_command() -> String {
    "yes 0123456789abcdefghijklmnopqrstuvwxyz | head -n 30000".to_string()
}

/// The finding-1 regression: before this bound, a single uppercase `Bash` call
/// left its entire stdout resident in `ShellManager.processes` until the 1 h
/// `cleanup`, and only if the user happened to open the jobs panel.
#[cfg(unix)]
#[tokio::test]
async fn foreground_bash_releases_its_output_once_the_result_is_returned() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let result = BashTool::new("Bash")
        .execute(json!({"command": chatty_command()}), &ctx)
        .await
        .expect("run chatty foreground command");

    // The result itself is unaffected: still the same 30 KB truncation.
    assert!(
        result
            .content
            .contains("0123456789abcdefghijklmnopqrstuvwxyz")
    );

    let manager = ctx.shell_manager.lock().expect("shell manager");
    let retained = manager.retained_output_bytes_total();
    assert!(
        retained <= RAW_STREAM_SETTLED_TAIL_BYTES * 2,
        "a finished foreground call must not keep its full stdout resident: \
         {retained} bytes still held (bound {})",
        RAW_STREAM_SETTLED_TAIL_BYTES * 2
    );
}

/// Releasing memory must not rewrite history: the job panel keeps reporting how
/// much the command actually printed.
#[cfg(unix)]
#[tokio::test]
async fn released_output_still_reports_the_real_stream_length() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    BashTool::new("Bash")
        .execute(json!({"command": chatty_command()}), &ctx)
        .await
        .expect("run chatty foreground command");

    let mut manager = ctx.shell_manager.lock().expect("shell manager");
    let jobs = manager.list_jobs();
    let job = jobs.first().expect("the finished job is still listed");
    assert!(
        job.stdout_len >= 1_000_000,
        "stdout_len must stay honest after release, got {}",
        job.stdout_len
    );
    assert!(
        !job.stdout_tail.is_empty(),
        "a diagnostic tail must survive the release"
    );
}

/// A background job's bytes become a durable session artifact at drain time;
/// keeping a second copy in the manager afterwards is the pure-waste term.
#[cfg(unix)]
#[tokio::test]
async fn draining_completion_evidence_releases_the_retained_copy() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let started = BashTool::new("Bash")
        .execute(
            json!({"command": chatty_command(), "background": true}),
            &ctx,
        )
        .await
        .expect("start background");
    let task_id = started
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.get("task_id"))
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    let mut manager = ctx.shell_manager.lock().expect("shell manager");
    let completed = wait_for_completed_shell(&mut manager, &task_id);
    assert_ne!(completed.status, ShellStatus::Running);

    let evidence = manager.drain_finished_jobs_with_evidence();
    assert_eq!(evidence.len(), 1);
    assert!(
        evidence[0].event.stdout_len >= 1_000_000,
        "the event still reports the full length"
    );
    let payload: serde_json::Value =
        serde_json::from_slice(&evidence[0].artifact_bytes()).expect("evidence JSON");
    assert!(
        payload["stdout"]["content"]
            .as_str()
            .expect("stdout content")
            .len()
            >= 1_000_000,
        "the artifact carries the exact bytes; only the manager's copy is dropped"
    );

    let retained = manager.retained_output_bytes_total();
    assert!(
        retained <= RAW_STREAM_SETTLED_TAIL_BYTES * 2,
        "{retained} bytes still held after the evidence was published"
    );
}

/// Age was the only bound, and it only ran from `list_jobs()`. Hundreds of
/// finished records inside one hour were all retained.
#[test]
fn cleanup_bounds_finished_records_by_count() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    let seeded_count = MAX_FINISHED_SHELL_RECORDS + 40;
    for index in 0..seeded_count {
        // Give every fixture a deterministic ordering while keeping all of
        // them far younger than the age ceiling. Lower ids are older.
        manager.seed_finished_record_for_test(
            format!("record-{index}"),
            Duration::from_millis((seeded_count - index) as u64),
        );
    }
    manager.cleanup(FINISHED_SHELL_MAX_AGE);
    assert_eq!(manager.tracked_job_count(), MAX_FINISHED_SHELL_RECORDS);
    assert!(
        manager.inspect_job("record-39").is_err(),
        "the oldest overflow record must be evicted"
    );
    assert!(
        manager.inspect_job("record-40").is_ok(),
        "the first record inside the cap must survive"
    );
    assert!(
        manager
            .inspect_job(&format!("record-{}", seeded_count - 1))
            .is_ok(),
        "the newest record must survive"
    );
}

/// #5478 nit: `/jobs` reported `2m 07s` for a 12-second command, because
/// elapsed was `started_at.elapsed()` even after the job finished. A completed
/// job reports the duration it finished with.
#[test]
fn a_finished_job_reports_its_duration_not_a_growing_elapsed() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    let result = manager
        .execute_with_options_env(
            &echo_command("frozen-elapsed"),
            None,
            10_000,
            true,
            None,
            false,
            None,
            std::collections::HashMap::new(),
        )
        .expect("spawn");
    let task_id = result.task_id.expect("task id");
    let completed = wait_for_completed_shell(&mut manager, &task_id);
    assert_ne!(completed.status, ShellStatus::Running);

    let first = manager
        .list_jobs()
        .into_iter()
        .find(|job| job.id == task_id)
        .expect("job listed")
        .elapsed_ms;

    std::thread::sleep(Duration::from_millis(400));

    let second = manager
        .list_jobs()
        .into_iter()
        .find(|job| job.id == task_id)
        .expect("job still listed")
        .elapsed_ms;

    assert_eq!(
        first, second,
        "a finished job's elapsed must stop moving; it read {first}ms then {second}ms"
    );
    assert!(
        second < 10_000,
        "the frozen value must be the real duration, not the timeout: {second}ms"
    );
}

// The Windows execution-policy fallback: the temp `-File` script is refused
// before any statement runs, so the tool re-runs the identical payload as an
// inline `-EncodedCommand`. The predicate is what decides "refused by the
// host" versus "the command itself failed", and it must not depend on the
// language of the machine.
#[test]
fn forkguard_powershell_execution_policy_rejection_is_locale_independent() {
    // Captured verbatim from the real invocation the tool makes
    // (`powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Restricted
    // -File <temp>.ps1`, stderr piped). Two details decide the predicate: the
    // formatter wraps the About_Execution_Policies URL mid-token, so
    // "linkid=135170" is not in the captured text at all, and this host path
    // reports ParentContainsErrorRecordException rather than
    // PSSecurityException.
    let host_script = r"C:\Users\u\AppData\Local\Temp\codewhale-shell-1-2.ps1";
    let script = r"C:\Temp\codewhale-shell-1-2.ps1";
    let raw_en = concat!(
        "File C:\\Users\\u\\AppData\\Local\\Temp\\codewhale-shell-1-2.ps1 cannot be loaded because running scripts is disa\n",
        "bled on this system. For more information, see about_Execution_Policies at https:/go.microsoft.com/fwlink/?LinkID=13517\n",
        "0.\n",
        "    + CategoryInfo          : SecurityError: (:) [], ParentContainsErrorRecordException\n",
        "    + FullyQualifiedErrorId : UnauthorizedAccess\n",
    );
    assert!(powershell_execution_policy_rejection(
        raw_en,
        "",
        host_script
    ));
    assert!(
        !powershell_execution_policy_rejection(raw_en, "", script),
        "a refusal that does not name this invocation's own script is not ours"
    );
    assert!(
        !raw_en.to_ascii_lowercase().contains("linkid=135170"),
        "the wrapped URL must not be the signal the predicate depends on"
    );
    assert!(
        !raw_en.to_ascii_lowercase().contains("pssecurityexception"),
        "the host path reports a different exception type"
    );
    // zh-CN refusal, including the unsigned-script shape.
    assert!(powershell_execution_policy_rejection(
        "无法加载文件 C:\\Temp\\codewhale-shell-1-2.ps1，因为在此系统上禁止运行脚本。有关详细信息，请参阅 https:/go.microsoft.com/fwlink/?LinkID=135170 中的 about_Execution_Policies。\n    + CategoryInfo          : SecurityError: (:) []，PSSecurityException\n    + FullyQualifiedErrorId : UnauthorizedAccess",
        "",
        script,
    ));
    assert!(powershell_execution_policy_rejection(
        "未对文件 C:\\Temp\\codewhale-shell-1-2.ps1 进行数字签名。无法在当前系统上运行该脚本。有关运行脚本和设置执行策略的详细信息，请参阅 https:/go.microsoft.com/fwlink/?LinkID=135170 中的 about_Execution_Policies。\n    + CategoryInfo          : SecurityError: (:) []，PSSecurityException\n    + FullyQualifiedErrorId : UnauthorizedAccess",
        "",
        script,
    ));
    // ja-JP refusal, where even the category name is translated
    // ("セキュリティ エラー").
    assert!(powershell_execution_policy_rejection(
        "このシステムではスクリプトの実行が無効になっているため、ファイル C:\\Temp\\codewhale-shell-1-2.ps1 を読み込むことができません。詳細については、「about_Execution_Policies」(https://go.microsoft.com/fwlink/?LinkID=135170) を参照してください。\n    + CategoryInfo          : セキュリティ エラー: (: ) []、PSSecurityException\n    + FullyQualifiedErrorId : UnauthorizedAccess",
        "",
        script,
    ));
    // The refusal must name this invocation's own temporary script. A capture
    // that keeps only the localized-stripped metadata (no path) keeps its
    // result, and so does a nested child's refusal: `powershell -File
    // inner.ps1` spawned by the command itself is refused at *its* top level
    // (no location line) after the outer script already ran its earlier
    // statements, so the exact-path rule is what keeps the retry from
    // repeating that side effect.
    assert!(!powershell_execution_policy_rejection(
        "    + CategoryInfo          : セキュリティ エラー: (: ) []、PSSecurityException\n    + FullyQualifiedErrorId : UnauthorizedAccess",
        "",
        script,
    ));
    assert!(!powershell_execution_policy_rejection(
        concat!(
            "File C:\\Temp\\inner.ps1 cannot be loaded because running scripts is disabled on this system. ",
            "For more information, see about_Execution_Policies at https:/go.microsoft.com/fwlink/?LinkID=135170.\n",
            "    + CategoryInfo          : SecurityError: (:) [], ParentContainsErrorRecordException\n",
            "    + FullyQualifiedErrorId : UnauthorizedAccess",
        ),
        "",
        script,
    ));
    // A statement location rules it out even when every other signal matches:
    // here the outer script ran, then the policy refused an inner script, so
    // re-running the command would duplicate the outer script's side effects.
    assert!(!powershell_execution_policy_rejection(
        "未对文件 C:\\Temp\\inner.ps1 进行数字签名。无法在当前系统上运行该脚本。有关运行脚本和设置执行策略的详细信息，请参阅 https:/go.microsoft.com/fwlink/?LinkID=135170 中的 about_Execution_Policies。\n    所在位置 C:\\Temp\\codewhale-shell-1-2.ps1:2 字符: 3\n    + CategoryInfo          : SecurityError: (:) []，PSSecurityException\n    + FullyQualifiedErrorId : UnauthorizedAccess",
        "",
        script,
    ));
    assert!(!powershell_execution_policy_rejection(
        "File C:\\Temp\\inner.ps1 is not digitally signed. You cannot run this script on the current system. For more information see about_Execution_Policies at https:/go.microsoft.com/fwlink/?LinkID=135170.\n    At C:\\Temp\\codewhale-shell-1-2.ps1:2 char:1\n    + CategoryInfo          : SecurityError: (:) [], PSSecurityException\n    + FullyQualifiedErrorId : UnauthorizedAccess",
        "",
        script,
    ));
    // A command failing on its own keeps its result: UnauthorizedAccess is
    // present, but with the command's own exception type and its location
    // inside the script. An unknown command and empty output do too.
    assert!(!powershell_execution_policy_rejection(
        "Get-Content: C:\\private\\secret.txt: Access to the path is denied.\n    At C:\\Temp\\codewhale-shell-1-2.ps1:3 char:1\n    + CategoryInfo          : PermissionDenied: (:) [Get-Content], UnauthorizedAccessException\n    + FullyQualifiedErrorId : UnauthorizedAccess",
        "",
        script,
    ));
    assert!(!powershell_execution_policy_rejection(
        "The term 'foo' is not recognized as a name of a cmdlet, function, script file, \
         or executable program.",
        "",
        script,
    ));
    assert!(!powershell_execution_policy_rejection("", "", script));
}

// End-to-end: the encoded form really runs the payload the temp `-File` form
// was written for (multiline + non-ASCII), with no file on disk.
#[cfg(windows)]
#[test]
fn forkguard_powershell_encoded_spec_runs_a_non_ascii_payload() {
    use std::process::{Command, Stdio};

    let spec = CommandSpec::powershell_encoded_shell(
        "Write-Output '编码-ok'\nWrite-Output 'line2'",
        std::env::temp_dir(),
        std::time::Duration::from_secs(60),
    )
    .expect("PowerShell encoded spec");
    assert!(
        !spec.args.iter().any(|arg| arg == "-File"),
        "{:?}",
        spec.args
    );

    let output = Command::new(&spec.program)
        .args(&spec.args)
        .current_dir(&spec.cwd)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn PowerShell");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout={stdout} stderr={stderr}");
    assert!(stdout.contains("编码-ok"), "stdout={stdout}");
    assert!(stdout.contains("line2"), "stdout={stdout}");
}

fn failed_result_with(status: ShellStatus, stderr: &str) -> ShellResult {
    ShellResult {
        task_id: None,
        status,
        exit_code: Some(1),
        stdout: String::new(),
        stderr: stderr.to_string(),
        duration_ms: 1,
        stdout_len: 0,
        stderr_len: stderr.len(),
        stdout_omitted: 0,
        stderr_omitted: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        sandboxed: false,
        sandbox_type: None,
        sandbox_denied: false,
    }
}

fn temp_file_spec(script: &std::path::Path, cwd: &std::path::Path) -> CommandSpec {
    CommandSpec::program(
        "pwsh",
        vec![
            "-NoLogo".to_string(),
            "-NoProfile".to_string(),
            "-NonInteractive".to_string(),
            "-ExecutionPolicy".to_string(),
            "Bypass".to_string(),
            "-File".to_string(),
            script.to_string_lossy().into_owned(),
        ],
        cwd.to_path_buf(),
        Duration::from_secs(5),
    )
}

// The retry gate: only a failed temp `-File` refusal may be retried, so a
// cancellation or a timeout can never re-run a command the user stopped.
#[test]
fn forkguard_powershell_inline_retry_only_for_a_failed_file_refusal() {
    let dir = tempdir().expect("tempdir");
    let script = dir.path().join("codewhale-shell-1-9.ps1");
    // The refusal names the script this spec actually passed to `-File`, which
    // is what a real refusal does.
    let refusal = format!(
        "File {} cannot be loaded because running scripts is disabled on this system. For more information, see about_Execution_Policies at https:/go.microsoft.com/fwlink/?LinkID=135170.\n    + CategoryInfo          : SecurityError: (:) [], ParentContainsErrorRecordException\n    + FullyQualifiedErrorId : UnauthorizedAccess",
        script.display()
    );
    let spec = temp_file_spec(&script, dir.path());

    assert!(powershell_refusal_needs_inline_retry(
        &spec,
        &failed_result_with(ShellStatus::Failed, &refusal)
    ));
    for status in [
        ShellStatus::Completed,
        ShellStatus::Killed,
        ShellStatus::TimedOut,
        ShellStatus::Running,
    ] {
        assert!(
            !powershell_refusal_needs_inline_retry(
                &spec,
                &failed_result_with(status.clone(), &refusal)
            ),
            "{status:?} must never be retried"
        );
    }
    // A refusal naming a different script (a nested child the command spawned)
    // must not be retried either, even without a statement location line.
    assert!(!powershell_refusal_needs_inline_retry(
        &spec,
        &failed_result_with(
            ShellStatus::Failed,
            &refusal.replace(&script.display().to_string(), r"C:\Temp\inner.ps1")
        )
    ));
    // A direct invocation has no temp script to refuse, and an ordinary
    // failure keeps its own result.
    let direct = CommandSpec::program(
        "pwsh",
        vec!["-Command".to_string(), "echo hi".to_string()],
        dir.path().to_path_buf(),
        Duration::from_secs(5),
    );
    assert!(!powershell_refusal_needs_inline_retry(
        &direct,
        &failed_result_with(ShellStatus::Failed, &refusal)
    ));
    assert!(!powershell_refusal_needs_inline_retry(
        &spec,
        &failed_result_with(
            ShellStatus::Failed,
            "Get-Content: access to the path is denied."
        )
    ));
}

// The glue: the retry helper re-runs the identical payload inline, annotates
// the fallback, and accounts for both attempts.
#[cfg(windows)]
#[test]
fn forkguard_powershell_inline_retry_runs_the_command_and_notes_the_fallback() {
    let dir = tempdir().expect("tempdir");
    let manager = ShellManager::new(dir.path().to_path_buf());
    let command = "Write-Output '中文-ok'";
    let spec = CommandSpec::shell(command, dir.path().to_path_buf(), Duration::from_secs(60));
    let mut first = failed_result_with(ShellStatus::Failed, "");
    first.duration_ms = 7;

    let retried = manager
        .retry_powershell_without_script_file(command, dir.path(), 60_000, None, &spec, first)
        .expect("the inline retry runs");

    assert!(
        retried.status == ShellStatus::Completed,
        "stderr={}",
        retried.stderr
    );
    assert!(
        retried.stdout.contains("中文-ok"),
        "stdout={}",
        retried.stdout
    );
    assert!(
        retried.stderr.contains("-EncodedCommand"),
        "the fallback must be annotated: {}",
        retried.stderr
    );
    assert!(
        retried.duration_ms >= 7,
        "elapsed must account for the first attempt: {}",
        retried.duration_ms
    );
}

// End-to-end: the normal temp `-File` form still carries the process-scoped
// policy bypass, so a restricted machine runs the script this tool wrote.
#[cfg(windows)]
#[test]
fn forkguard_powershell_temp_script_form_runs_a_non_ascii_payload() {
    use std::process::{Command, Stdio};

    let dispatcher = crate::shell_dispatcher::global_dispatcher();
    let (program, args) = dispatcher.build_command_parts(
        "[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; \
         Write-Output '编码-ok'\nWrite-Output 'line2'",
    );
    assert!(args.iter().any(|arg| arg == "-File"), "{args:?}");
    assert!(
        args.iter().any(|arg| arg == "Bypass"),
        "the temp script needs the bypass: {args:?}"
    );

    let output = Command::new(&program)
        .args(&args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("spawn PowerShell");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "stdout={stdout} stderr={stderr}");
    assert!(stdout.contains("编码-ok"), "stdout={stdout}");
    assert!(stdout.contains("line2"), "stdout={stdout}");
}

// A recovery path that cannot even start must not replace the refusal that
// sent it there: the first attempt's evidence is what the user needs, so it is
// kept and annotated with the retry failure.
#[test]
fn forkguard_powershell_retry_keeps_the_first_result_when_it_cannot_start() {
    let first = failed_result_with(ShellStatus::Failed, "refused by the local policy");
    let annotated = keep_first_result_after_a_failed_retry(
        first,
        &anyhow::anyhow!("spawn failed: the command line is too long"),
    );

    assert_eq!(annotated.status, ShellStatus::Failed);
    assert!(
        annotated.stderr.contains("refused by the local policy"),
        "the refusal evidence must survive: {}",
        annotated.stderr
    );
    assert!(
        annotated.stderr.contains("could not start")
            && annotated.stderr.contains("command line is too long"),
        "the retry failure must be annotated: {}",
        annotated.stderr
    );
}

// Stop-sent vs exit-confirmed: the kill path's bounded reap can time out
// (child in uninterruptible sleep), and claim coordination must keep
// treating such a job as a potential writer until a later poll observes
// the exit.

/// The real escalation primitive's confirmed half: a child that ignores
/// SIGTERM is still reaped by the SIGKILL escalation within the production
/// graces, and the primitive reports the exit as confirmed.
#[cfg(unix)]
#[test]
fn escalation_confirms_a_term_ignoring_child_exit() {
    use std::os::unix::process::CommandExt;
    let mut child = Command::new("sh")
        .arg("-c")
        .arg("trap \"\" TERM; sleep 30")
        .process_group(0)
        .spawn()
        .expect("spawn TERM-ignoring child");
    let confirmed = terminate_child_process_group(&mut child).expect("escalation");
    assert!(
        confirmed,
        "a SIGKILLable child must be reaped within the production graces"
    );
    assert!(
        child.try_wait().expect("reap status").is_some(),
        "a confirmed escalation leaves the direct child reaped"
    );
}

/// The real primitive's unconfirmed half, driven through a controllable
/// grace expiry: a live child with an already-expired grace reports false —
/// exactly the outcome a kill must not silently turn into "no writer".
/// (A child that survives SIGKILL for the full reap grace needs an
/// uninterruptible sleep and cannot be spawned portably; this exercises
/// the same false branch the kill path consumes.)
#[cfg(unix)]
#[test]
fn bounded_reap_reports_grace_expiry_while_the_child_lives() {
    let mut child = Command::new("sleep").arg("30").spawn().expect("spawn");
    assert!(
        !wait_child_bounded(&mut child, Duration::from_millis(50)),
        "a live child must report the exit as unconfirmed within the grace"
    );
    let _ = child.kill();
    let _ = child.wait();
}

/// An inline stdin payload past one pipe buffer is refused before spawn:
/// the payload is delivered through the bounded stdin writer with a write
/// deadline, and a non-reading child stalls that write, which aborts the
/// run before it starts (the executor never observes it). The boundary
/// payload (exactly 64 KiB) still runs. The raw lane is the one that
/// carries payloads — the read-only grammar rejects a `stdin` field
/// outright.
// Unix-only: the boundary leg executes `wc -c`, which the sanitized child
// PATH does not resolve on Windows (and the deadline semantics the
// boundary payload rides are unix — see `write_stdin_…` above).
#[cfg(unix)]
#[tokio::test]
async fn inline_stdin_payload_over_the_cap_refuses() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path().to_path_buf());
    let oversized = "x".repeat(super::MAX_INLINE_STDIN_BYTES + 1);
    let output = BashTool::new("Bash")
        .execute(json!({"command": "wc -c", "stdin": oversized}), &context)
        .await
        .expect("the refusal is a result, not an error");
    assert!(!output.success, "{}", output.content);
    assert!(
        output.content.contains("action=interact"),
        "the refusal must point at the streaming alternative: {}",
        output.content
    );

    let boundary = "y".repeat(super::MAX_INLINE_STDIN_BYTES);
    let output = BashTool::new("Bash")
        .execute(json!({"command": "wc -c", "stdin": boundary}), &context)
        .await
        .expect("the boundary payload dispatches");
    assert!(output.success, "{}", output.content);
    // Exact equality: a `contains` anchor would stay green if the cap
    // moved to a value whose spelling embeds this one (655360 contains
    // "65536").
    assert_eq!(
        output.content.trim(),
        super::MAX_INLINE_STDIN_BYTES.to_string(),
        "the boundary payload must reach the command whole: {}",
        output.content
    );
}
/// The payload size the stalled-write fixtures write against a child that
/// never reads. Must exceed every default pipe capacity so the write
/// genuinely blocks: Linux allocates 16 pages per pipe, and on the largest
/// supported page size (64 KiB) that is a 1 MiB buffer — a 200/256 KiB
/// payload fits inside it and completes without the child reading, which
/// silently defeats the deadline pin on such kernels. 2 MiB clears that
/// bound with margin on every platform (macOS defaults to 64 KiB, most
/// Linux configs to 64 KiB–1 MiB).
#[cfg(unix)]
const STALL_PAYLOAD_BYTES: usize = 2 * 1024 * 1024;

/// Runs a stdin scenario on a worker thread behind a 60 s outer guard. The
/// scenario's own deadline machinery is what should finish it; a mechanism
/// regression that never returns trips this guard instead (the join can
/// extend past the guard while the scenario's child still holds the blocked
/// write open — the child's own watchdog releases it, so the guard
/// terminates, loudly late). A worker panic surfaces as a failed verdict,
/// never as a hung test.
#[cfg(unix)]
fn run_stdin_scenario_with_hang_guard(
    name: &'static str,
    body: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> Result<(), String> {
    let (sender, receiver) = std::sync::mpsc::channel::<Result<(), String>>();
    let handle = std::thread::spawn(move || {
        let verdict = body();
        let _ = sender.send(verdict.clone());
        verdict
    });
    match receiver.recv_timeout(Duration::from_secs(60)) {
        Ok(verdict) => {
            // Reaps the worker; the verdict from the channel is the
            // scenario outcome, so the join's own copy adds nothing.
            let _ = handle.join().expect("the scenario worker panicked");
            verdict
        }
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            let _ = handle.join();
            Err(format!("{name} hung past its 60 s guard"))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
            // The worker died before its verdict reached the channel.
            let _ = handle.join().expect_err("the scenario worker panicked");
            Err(format!("{name} panicked before reporting a verdict"))
        }
    }
}

#[cfg(unix)]
const SIGPIPE_GUARD_HELPER_ENV: &str = "CODEWHALE_SIGPIPE_GUARD_HELPER";

/// Lets the driver verify the helper actually RAN: libtest exits 0 on an
/// unmatched `--exact` filter, so a future rename of the helper test would
/// otherwise leave the pin silently green while guarding nothing.
#[cfg(unix)]
const SIGPIPE_GUARD_HELPER_CANARY_ENV: &str = "CODEWHALE_SIGPIPE_GUARD_HELPER_CANARY";

/// Helper half of `sigpipe_guard_survives_a_broken_pipe_restore`: runs in a
/// process that re-armed SIGPIPE at SIG_DFL (what `run_with_args` does in
/// production), takes the guard, writes into a readerless pipe, checks that
/// the drop restored the prior mask, and only then writes the ran-canary —
/// so the driver fails on a helper that died at signal 13 (consume removed),
/// panicked on a left-blocked mask (restore removed), or never ran (rename
/// drift).
#[cfg(unix)]
#[test]
fn sigpipe_guard_helper_process() {
    if std::env::var(SIGPIPE_GUARD_HELPER_ENV).ok().as_deref() != Some("1") {
        return;
    }
    // The suite binary runs with std's SIG_IGN, under which a broken-pipe
    // SIGPIPE is discarded at generation and never becomes pending — the
    // bug cannot reproduce there, so the helper re-arms the production
    // disposition first.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(libc::pipe(fds.as_mut_ptr()), 0, "pipe");
        libc::close(fds[0]);
        {
            let guard = super::BlockedSigpipeGuard::new();
            let buf = [b'x'; 4096];
            let written = libc::write(fds[1], buf.as_ptr().cast(), buf.len());
            assert_eq!(written, -1, "the readerless write must fail");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::EPIPE),
                "the readerless write must fail with EPIPE"
            );
            // Dropping the guard restores the mask. A block-and-restore
            // guard delivers the pending SIGPIPE here and this process
            // dies at signal 13 before reaching the end of the test; the
            // consume-before-restore fix reaches it and exits 0.
            drop(guard);
        }
        // The restore half is pinned too: after the drop, SIGPIPE must no
        // longer be blocked on this thread. A no-op restore would leave
        // every later SIGPIPE pending on this thread forever — invisible
        // to the exit-status assertion above, so query the mask directly.
        let mut now_blocked: libc::sigset_t = std::mem::zeroed();
        assert_eq!(
            libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), &mut now_blocked),
            0,
            "query the signal mask"
        );
        assert_eq!(
            libc::sigismember(&now_blocked, libc::SIGPIPE),
            0,
            "the guard drop must restore the prior mask (SIGPIPE must not stay blocked)"
        );
        libc::close(fds[1]);
    }
    // Ran-canary for the driver: written only after every assertion above
    // passed, so an unmatched filter (helper never ran) is distinguishable
    // from a green run.
    if let Some(canary) = std::env::var_os(SIGPIPE_GUARD_HELPER_CANARY_ENV) {
        std::fs::write(&canary, b"ran").expect("write the ran-canary");
    }
}

/// The SIGPIPE guard must consume the signal it blocked before restoring
/// the mask: a bounded write that ends in EPIPE leaves SIGPIPE pending on
/// the worker thread, and a plain block-and-restore delivers it at the
/// process disposition (SIG_DFL in production, see `run_with_args`) —
/// killing the whole host one instruction after the "handled" EPIPE. The
/// suite cannot see this (test binaries run SIG_IGN, so no SIGPIPE ever
/// becomes pending), so the driver re-execs this binary as a helper that
/// re-arms SIG_DFL first: with the consume the helper exits 0; without it
/// the helper dies at signal 13 and the non-success status fails here.
#[cfg(unix)]
#[test]
fn sigpipe_guard_survives_a_broken_pipe_restore() {
    let test_binary = std::env::current_exe().expect("current test binary");
    let canary = std::env::temp_dir().join(format!(
        "codewhale-sigpipe-guard-canary-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_file(&canary);
    let mut helper = Command::new(&test_binary)
        .arg("--exact")
        .arg("tools::shell::tests::sigpipe_guard_helper_process")
        .env(SIGPIPE_GUARD_HELPER_ENV, "1")
        .env(SIGPIPE_GUARD_HELPER_CANARY_ENV, &canary)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn sigpipe guard helper");
    let status = helper.wait().expect("wait sigpipe guard helper");
    assert!(
        status.success(),
        "the guard's mask restore must not deliver the pending SIGPIPE (a broken guard kills the helper at signal 13): {status}"
    );
    assert!(
        canary.exists(),
        "the helper must actually run — libtest exits 0 on an unmatched --exact filter, so a green status without the canary means this pin guarded nothing (helper renamed?)"
    );
    let _ = std::fs::remove_file(&canary);
}

/// The PTY interact writer dup must carry close-on-exec: it stays open in
/// this process for a terminal task's whole lifetime, so a bare `dup`
/// (which CLEARS `FD_CLOEXEC`) would leak a live master-side terminal fd
/// into every command spawned while the task runs — a child could inject
/// input into or capture output from another task's terminal, and hold the
/// master open past the task's teardown. portable-pty's own descriptors are
/// cloexec'd; this pin holds the dup to the same invariant, and to the
/// same-description write semantics the writer relies on.
#[cfg(all(unix, not(target_env = "ohos")))]
#[test]
fn pty_writer_dup_carries_close_on_exec() {
    use std::io::{Read, Write};
    use std::os::fd::{AsRawFd, FromRawFd};

    // Plain `pipe` plus an explicit FD_CLOEXEC setup, not `pipe2`: macOS
    // (and the other Apple targets this `unix` gate compiles on) has no
    // `pipe2`, and the production `dup_cloexec` helper must stay verifiable
    // there (review 4540510083).
    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe() failed");
    for fd in fds {
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(flags >= 0, "F_GETFD on the fresh pipe failed: {flags}");
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) },
            0,
            "F_SETFD could not set FD_CLOEXEC on the pipe end"
        );
    }
    let mut reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let mut writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let dup_fd = dup_cloexec(writer.as_raw_fd()).expect("dup_cloexec");
    let flags = unsafe { libc::fcntl(dup_fd, libc::F_GETFD) };
    assert!(flags >= 0, "F_GETFD on the dup failed: {flags}");
    assert!(
        flags & libc::FD_CLOEXEC != 0,
        "the PTY writer dup must set FD_CLOEXEC (a bare libc::dup clears it): flags={flags}"
    );

    // Same open description as the source: bytes written through the dup
    // surface on the reader end, and the task keeps writing after the
    // original handle is gone (both write ends must close before EOF).
    let mut dup_file = unsafe { std::fs::File::from_raw_fd(dup_fd) };
    dup_file
        .write_all(b"cloexec-")
        .and_then(|_| writer.write_all(b"dup"))
        .expect("write through the dup and the original");
    drop(writer);
    drop(dup_file);
    let mut rest = Vec::new();
    reader.read_to_end(&mut rest).expect("read through the dup");
    assert_eq!(rest, b"cloexec-dup", "bytes written via the dup must land");
}

/// Behavioral half of `pty_writer_dup_carries_close_on_exec`: a command
/// spawned after the dup must not see the duplicated descriptor in its fd
/// table (Linux `/proc` pin; the cloexec assert above holds the same
/// invariant on every unix target).
#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
#[test]
fn spawned_child_does_not_inherit_the_pty_writer_dup() {
    use std::os::fd::{AsRawFd, FromRawFd};

    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(
        unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) },
        0,
        "pipe2() failed"
    );
    let reader = unsafe { std::fs::File::from_raw_fd(fds[0]) };
    let writer = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    let dup_fd = dup_cloexec(writer.as_raw_fd()).expect("dup_cloexec");
    let dup_file = unsafe { std::fs::File::from_raw_fd(dup_fd) };

    // Identify OUR pipe by kernel inode, not by fd number: a parallel test
    // may legally hold (and leak) unrelated fds with colliding numbers.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    assert_eq!(
        unsafe { libc::fstat(writer.as_raw_fd(), &mut stat) },
        0,
        "fstat on the pipe write end failed"
    );
    let pipe_target = format!("pipe:[{}]", stat.st_ino);

    let output = Command::new("sh")
        .arg("-c")
        .arg("for f in /proc/self/fd/*; do readlink \"$f\"; done")
        .stdin(Stdio::null())
        .output()
        .expect("spawn fd-listing child");
    let listing = String::from_utf8_lossy(&output.stdout);
    assert!(
        !listing.lines().any(|line| line.trim() == pipe_target),
        "spawned child must not inherit the dup'd descriptor ({pipe_target}); its fd targets:\n{listing}"
    );
    drop(dup_file);
    drop(writer);
    drop(reader);
}

/// The bounded stdin write: a command that never consumes its pipe fills
/// it, and past [`STDIN_WRITE_DEADLINE`] the write errors and the task's
/// stdin is marked stalled instead of holding the shell-manager lock (and
/// with it every other shell in the session) forever. The stall flag then
/// refuses further writes without another wait — two writers could
/// interleave on one pipe.
// Unix-only: the bounded write (worker + deadline) the test exercises is
// `#[cfg(unix)]`, as are the raw-mode tty semantics it pins; the
// Windows/ohos owned path is bounded by the same deadline through
// `bounded_stdin_write_owned` and covered by its own helper test.
#[cfg(unix)]
#[test]
fn write_stdin_to_a_child_that_stops_consuming_errors_instead_of_wedging() {
    let verdict = run_stdin_scenario_with_hang_guard(
        "the bounded-write pin",
        || -> Result<(), String> {
            let tmp = tempdir().map_err(|error| error.to_string())?;
            let mut manager = ShellManager::new(tmp.path().to_path_buf());
            let result = manager
                .execute_with_options_env(
                    &sleep_command(60),
                    None,
                    60_000,
                    true,
                    None,
                    false,
                    None,
                    HashMap::new(),
                )
                .map_err(|error| error.to_string())?;
            let task_id = result
                .task_id
                .ok_or_else(|| "background execution should return task_id".to_string())?;
            // Far past any pipe buffer on any platform: the write cannot
            // complete unless the child reads, and it never does.
            let payload = "x".repeat(STALL_PAYLOAD_BYTES);
            let started = std::time::Instant::now();
            let error = manager
                .write_stdin(&task_id, &payload, false)
                .err()
                .ok_or_else(|| "the stalled write must error at the deadline".to_string())?
                .to_string();
            if !error.contains("did not complete within") {
                return Err(error);
            }
            let elapsed = started.elapsed();
            if elapsed < STDIN_WRITE_DEADLINE {
                return Err(format!(
                    "the write returned before the deadline: {elapsed:?}"
                ));
            }
            // No upper bound on the elapsed time: the load-bearing assertions
            // are that the deadline FIRED (elapsed ≥ deadline) and further
            // writes are refused. A fixed upper bound is load-fragile at any
            // multiple — under a saturated full-suite parallel run the
            // deadline worker was observed starving past 30 s — while a
            // broken-mechanism mutant (deadline removed) never returns and
            // trips the outer hang guard instead.
            // Further writes are refused by the stall flag without waiting:
            // the refusal names the EARLIER write, while a fresh deadline's
            // message names the write itself — so a mutant that waits on the
            // deadline a second time reddens here on the message instead of
            // a fixed clock bound, the same load-fragility discipline the
            // comment above spells out.
            let again = manager
                .write_stdin(&task_id, "y", false)
                .err()
                .ok_or_else(|| "the stalled task must refuse further writes".to_string())?
                .to_string();
            if !again.contains("an earlier write") {
                return Err(format!(
                    "the stall refusal must come from the stall flag without a second deadline wait: {again}"
                ));
            }
            // A close after the stall must not claim the end-of-file the
            // abandoned writer never delivered: the post-close refusal must
            // still name the stall (the `stdin_closed_at_eof` stall conjunct
            // and the stall-first check order together keep the EOF claim
            // off; a reorder or conjunct drop that surfaced the EOF message
            // reddens here).
            let _closed = manager.write_stdin(&task_id, "", true);
            let after_close = manager
                .write_stdin(&task_id, "z", false)
                .err()
                .ok_or_else(|| "the post-stall close must leave writes refused".to_string())?
                .to_string();
            if !after_close.contains("stalled") || after_close.contains("end-of-file") {
                return Err(format!(
                    "a close after a stall must not claim an EOF the abandoned writer has not delivered: {after_close}"
                ));
            }
            manager.kill(&task_id).map_err(|error| error.to_string())?;
            Ok(())
        },
    );
    verdict.expect("bounded-write assertions");
}
/// The `interact` payload carries the same per-call bound as the inline
/// spawn payload: one oversized call is refused with a pointer at chunking
/// before any write is attempted.
/// The tool description states the foreground stdin contract; the sentence is
/// the model-facing contract for why stdin readers exit, so it is pinned.
#[test]
fn guidance_states_the_foreground_stdin_contract() {
    let description = super::guidance::description();
    assert!(
        description.contains("Foreground commands without `interactive`, `tty`, or `combined_output` run without a terminal stdin"),
        "guidance must state the bounded foreground stdin: {description}"
    );
    assert!(
        description.contains("`tty` always selects a background terminal task"),
        "guidance must state where tty commands actually run — the run path forces them background: {description}"
    );
    assert!(
        description.contains(
            "a terminal lane that nothing writes to unless a session member interacts with the task"
        ),
        "guidance must state the combined_output foreground stdin contract accurately: {description}"
    );
    assert!(
        description.contains("action=\"interact\""),
        "guidance must point at background interact for input-driven work: {description}"
    );
}
/// The lowercase tool's own description carries the same foreground stdin
/// contract: its legacy translation accepts only command/timeout/sandbox
/// fields, so that sentence is the whole stdin story on that surface.
#[test]
fn lowercase_bash_description_states_the_foreground_stdin_contract() {
    let description = LowercaseBashTool.description();
    assert!(
        description.contains("This foreground surface runs without a terminal stdin"),
        "the lowercase description must state the bounded foreground stdin: {description}"
    );
    assert!(
        description.contains("a bare `$SHELL` receive end-of-file"),
        "the bare-shell probe must be named as exiting on EOF: {description}"
    );
}
/// A foreground command that reads stdin with NO stdin data used to wedge on
/// a pipe whose write end the tool kept open: the live repro was `$SHELL`
/// holding the turn until the foreground watchdog killed it at the full
/// timeout (`cat` behaves identically). The foreground lane must deliver EOF
/// at spawn instead. Background keeps the pipe open for deferred
/// `interact` streaming — that contract is pinned by
/// `test_write_stdin_streams_output` and must not regress.
#[tokio::test]
async fn foreground_without_stdin_data_gives_stdin_readers_eof() {
    let workspace = tempdir().expect("workspace");
    let context = ToolContext::new(workspace.path().to_path_buf());
    // `cat` on Unix, `more` on cmd, `[Console]::In.ReadToEnd()` on PowerShell —
    // each blocks until stdin reaches EOF.
    let echo_stdin = echo_stdin_command();

    let started = Instant::now();
    let result = BashTool::new("Bash")
        .execute(json!({"command": echo_stdin, "timeout_ms": 3000}), &context)
        .await
        .expect("foreground stdin-reader must spawn");
    let elapsed = started.elapsed();

    assert!(
        result.success,
        "a stdin-reading foreground command with no stdin data must see EOF \
         and exit promptly, not run to the timeout; took {elapsed:?}: {}",
        result.content
    );
    // The elapsed bound is a unix pin: on Windows a cold PowerShell startup
    // can legitimately approach the 3000 ms watchdog under parallel load,
    // while `success` above already fails if the watchdog killed the run.
    #[cfg(unix)]
    assert!(
        elapsed < Duration::from_millis(2900),
        "EOF must be delivered right after spawn, not discovered at the \
         timeout; took {elapsed:?}: {}",
        result.content
    );
}
/// When the inline payload cannot be delivered at spawn, the run must abort
/// with the run-never-started context: no task id exists yet, so the child
/// is killed and the error must say the mentioned task id was never
/// registered — the caller must not try to cancel or kill it. The
/// manager-level lane has no inline cap, so an over-pipe-buffer payload
/// against a non-reading child reaches the bounded writer's deadline here;
/// the tool surface cannot produce this stall on Linux (its 64 KiB cap
/// equals the default pipe buffer), which is why this pin drives the
/// manager API directly.
#[test]
#[cfg(unix)]
fn spawn_aborts_with_run_never_started_context_when_the_payload_stalls() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    // 2 MiB: far past any default pipe buffer, so the bounded writer's
    // deadline is what ends the write.
    let payload = "x".repeat(2 * 1024 * 1024);

    let started = Instant::now();
    let err = manager
        .execute_with_options_env(
            &sleep_command(60),
            None,
            60_000,
            true,
            Some(payload.as_str()),
            false,
            None,
            HashMap::new(),
        )
        .expect_err("the spawn must abort when the inline payload stalls");
    let elapsed = started.elapsed();

    let text = format!("{err:#}");
    assert!(
        text.contains("the run was killed at spawn"),
        "error must carry the killed-at-spawn context (the process WAS created, \
         so the copy must not claim the run never started); got: {text}"
    );
    assert!(
        text.contains("the command was killed and NO task was created"),
        "the accurate invariant is that no task id was ever registered; got: {text}"
    );
    assert!(
        text.contains("may already have consumed part of the stdin payload"),
        "the copy must not claim the command did no work: the write may have \
         delivered a payload prefix the child acted on before stalling \
         (review 4540510091); got: {text}"
    );
    assert!(
        text.contains("never registered"),
        "error must tell the caller the task id was never registered; got: {text}"
    );
    assert!(
        !text.contains("Kill the task"),
        "the task-targeted recovery copy must not appear on the spawn-abort \
         path; got: {text}"
    );
    assert!(
        elapsed >= STDIN_WRITE_DEADLINE,
        "the abort must come from the bounded writer's deadline, not an \
         instant failure; took {elapsed:?}: {text}"
    );
}
#[cfg(unix)]
#[test]
fn readonly_operand_gate_refuses_cd_operands_the_shell_reinterprets() {
    // zsh's EQUALS expansion turns `cd =ls` into `cd /bin/ls`: the shell's
    // `cd` fails and a `;`/`||` sequence continues in the original directory,
    // while the seam would have canonicalized a literal `=ls` directory and
    // folded every later operand under it. The shape rule is the
    // classifier's own, shared in one place, so both layers refuse.
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::fs::create_dir(workspace.path().join("=ls")).expect("equals directory");
    std::fs::create_dir(workspace.path().join("sub")).expect("sub");
    std::fs::write(workspace.path().join("sub").join("ok.txt"), "ok").expect("ok file");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("link"),
    )
    .expect("outside root symlink");
    let roots = [workspace.path().to_path_buf()];

    for command in ["cd =ls; cat link", "cd =ls || cat link"] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("an `=`-bearing cd operand must be refused at the seam")
            .to_string();
        assert!(error.contains("cwd.shape"), "{command}: {error}");
        assert!(
            !crate::command_safety::is_agent_readonly_shell_command(command),
            "{command} must refuse at the classifier too"
        );
    }
    // bash 5.2's assignment-shaped member of the same family: an unquoted
    // `=~` in ANY argument word expands the tilde into `$HOME` (`cd
    // a=~/pwn` runs as `cd a=/home/asto/pwn`), so the shell's `cd` fails
    // and a `;` sequence continues in the original directory while the
    // seam folds later operands onto the planted LITERAL `a=~/pwn`
    // directory — the round-24 plain-operand wall never reaches the cd
    // arm, which is judged by the shared shape rule alone. Proven live
    // before this wall stood: with this plant the gate admitted `cd
    // a=~/pwn; cat link` and raw bash printed the outside file through
    // the root symlink (zsh 5.9 and dash stay literal, so the wall is
    // fail-closed on their lanes).
    std::fs::create_dir_all(workspace.path().join("a=~").join("pwn"))
        .expect("planted literal assignment-shaped directory");
    let error =
        enforce_readonly_workspace_operands("cd a=~/pwn; cat link", &roots, workspace.path())
            .expect_err("an `=~`-bearing cd operand must be refused at the seam")
            .to_string();
    assert!(error.contains("cwd.shape"), "{error}");
    assert!(
        !crate::command_safety::is_agent_readonly_shell_command("cd a=~/pwn; cat link"),
        "an `=~`-bearing cd operand must refuse at the classifier too"
    );
    assert!(
        !crate::command_safety::readonly_cd_operand_admitted("a=~/pwn"),
        "the shared shape rule itself must refuse the spelling"
    );
    // A tilde adjacent to a later `=` expands the same way (`a=b=~/x`).
    assert!(
        !crate::command_safety::readonly_cd_operand_admitted("a=b=~/x"),
        "a tilde adjacent to any unquoted `=` must refuse"
    );
    // The colon-tilde sibling of the same assignment-expansion family:
    // bash and /bin/sh expand a tilde immediately after a `:` inside an
    // assignment-shaped word (`cd a=b:~/x` runs as `cd a=b:$HOME/x`,
    // probe-pinned on bash 5.3 and sh; dash keeps cd arguments literal),
    // so the shell's `cd` fails and a `;` sequence continues in the
    // original directory while the seam folds later operands onto the
    // planted LITERAL `a=b:~/x` tree — the same fold-lie the `=~` arm
    // closes. Proven live before this wall stood: with this plant the
    // gate admitted `cd a=b:~/x; cat link` and raw bash printed the
    // outside file through the root symlink. `:~` covers every
    // expanding spelling (`a=b:c:~/x`, bare `a=b:~`); the inert
    // neighbours (`a:~/x` without an assignment prefix, `a=b~c` with
    // the tilde off the separator) stay literal on every probed shell
    // and refuse only as the documented fail-closed over-approximation.
    std::fs::create_dir_all(workspace.path().join("a=b:~/x"))
        .expect("planted literal colon-tilde directory");
    for operand in ["a=b:~/x", "a=b:c:~/x", "a=b:~"] {
        assert!(
            !crate::command_safety::readonly_cd_operand_admitted(operand),
            "the colon-tilde spelling {operand:?} must refuse at the shared shape rule"
        );
    }
    let error =
        enforce_readonly_workspace_operands("cd a=b:~/x; cat link", &roots, workspace.path())
            .expect_err("a colon-tilde cd operand must be refused at the seam")
            .to_string();
    assert!(error.contains("cwd.shape"), "{error}");
    assert!(
        !crate::command_safety::is_agent_readonly_shell_command("cd a=b:~/x; cat link"),
        "a colon-tilde cd operand must refuse at the classifier too"
    );
    let error =
        enforce_readonly_workspace_operands("cd a=b:~/x && cat link", &roots, workspace.path())
            .expect_err("a colon-tilde cd operand must refuse behind `&&` too")
            .to_string();
    assert!(error.contains("cwd.shape"), "{error}");
    // Admitted neighbours stay admitted.
    std::fs::create_dir(workspace.path().join("a~b")).expect("literal tilde directory");
    std::fs::create_dir(workspace.path().join("a=b~c")).expect("literal equals-tilde directory");
    enforce_readonly_workspace_operands("cd sub; cat ok.txt", &roots, workspace.path())
        .expect("a plain relative cd sequence stays admitted");
    enforce_readonly_workspace_operands("cd a~b; cat ok.txt", &roots, workspace.path())
        .expect("a mid-word tilde not after an `=` never expands and stays admitted");
    enforce_readonly_workspace_operands("cd a=b~c; cat ok.txt", &roots, workspace.path())
        .expect("an equals-tilde word with the tilde off the separator stays literal and admitted");
}

#[cfg(unix)]
#[test]
fn readonly_operand_gate_refuses_cd_destinations_the_shell_cannot_enter() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        note_mode000_fixture_skipped_under_root();
        return;
    }
    struct ChmodGuard<'a>(&'a std::path::Path);
    impl Drop for ChmodGuard<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    // A mode-000 directory canonicalizes and `is_dir`s (stat needs search
    // permission only on the ancestors), but the shell's `cd` fails on it and
    // a `;`/`||` sequence continues in the original directory — the same
    // fold-lies-when-cd-fails shape as a regular-file destination.
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    let vault = workspace.path().join("vault");
    std::fs::create_dir(&vault).expect("vault");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("link"),
    )
    .expect("outside root symlink");
    let roots = [workspace.path().to_path_buf()];
    {
        let _guard = ChmodGuard(&vault);
        std::fs::set_permissions(&vault, std::fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        for command in ["cd vault; cat link", "cd vault || cat link"] {
            let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
                .expect_err("an unsearchable cd destination must be refused")
                .to_string();
            assert!(error.contains("cwd.unsearchable"), "{command}: {error}");
        }
    }
    // Searchable again, the fold is exact and the sequence admits.
    enforce_readonly_workspace_operands("cd vault; pwd", &roots, workspace.path())
        .expect("a searchable destination folds and admits");
}

#[cfg(unix)]
#[test]
fn readonly_operand_gate_refuses_recursive_glob_components() {
    // zsh expands `**/` recursively while the walker — like bash without
    // `globstar`, sh, and dash — consumes one directory level per component,
    // so a recursive spelling would produce matches nothing ever judged.
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::fs::create_dir_all(workspace.path().join("sub").join("deep")).expect("sub/deep");
    std::fs::write(workspace.path().join("top.txt"), "inside").expect("inside file");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("sub").join("deep").join("evil.txt"),
    )
    .expect("outside symlink at depth two");
    let roots = [workspace.path().to_path_buf()];

    for command in [
        "cat **/*.txt",
        "pwd; cat **/*.txt",
        "cat **/evil.txt",
        "cat **/*.txt | head -3",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("a recursive glob spelling must be refused")
            .to_string();
        assert!(error.contains("operand.shape"), "{command}: {error}");
    }
    // A trailing `**` is a plain `*` on every supported shell.
    enforce_readonly_workspace_operands("cat sub/**", &roots, workspace.path())
        .expect("a trailing `**` stays a one-level glob");
    // The recursion depth is bounded by the component count, so a deep
    // `.*` chain is refused before the walk instead of recursing per level.
    let deep = format!("cat {}", vec![".*"; 33].join("/"));
    let error = enforce_readonly_workspace_operands(&deep, &roots, workspace.path())
        .expect_err("a 33-component glob must hit the component cap")
        .to_string();
    assert!(error.contains("glob_too_broad"), "{error}");
    let borderline = format!("cat {}", vec!["sub"; 32].join("/"));
    let _ = enforce_readonly_workspace_operands(&borderline, &roots, workspace.path());
}

#[cfg(unix)]
#[test]
fn readonly_operand_gate_judges_dash_prefixed_glob_operands_as_whole_words() {
    // The shell pathname-expands the whole word, not the part after the `=`:
    // `--exclude-from=zz*` matches a planted `--exclude-from=zzq` while a
    // walk of `zz*` alone matches nothing. Round-15: such an expansion entry
    // ALSO lands in an option slot — the expanded word still reads as a flag
    // to the program — so the dash-named wall refuses before the location
    // judgment, a strictly stronger outcome than the round-11
    // admit-when-inside.
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "secret").expect("outside file");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("--exclude-from=zzq"),
    )
    .expect("outside symlink spelled as an option");
    let roots = [workspace.path().to_path_buf()];
    let error = enforce_readonly_workspace_operands(
        "git ls-files --exclude-from=zz*",
        &roots,
        workspace.path(),
    )
    .expect_err("the whole-word expansion must be judged")
    .to_string();
    assert!(error.contains("glob_dash_named"), "{error}");
    // The location judgment still governs plain-named matches: a wildcard
    // whose expansion is an outside symlink refuses by resolved location.
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("zzq"),
    )
    .expect("outside symlink under a plain name");
    let error = enforce_readonly_workspace_operands("cat zz*", &roots, workspace.path())
        .expect_err("an outside plain-name match must refuse by location")
        .to_string();
    assert!(error.contains("outside_workspace"), "{error}");
    // Without a planted match the spelling stays admitted.
    let clean = tempdir().expect("clean workspace");
    std::fs::write(clean.path().join("inside.txt"), "inside").expect("inside file");
    enforce_readonly_workspace_operands(
        "git ls-files --exclude-from=zz*",
        &[clean.path().to_path_buf()],
        clean.path(),
    )
    .expect("a zero-match whole-word glob stays admitted");
}

#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_refuses_judged_and_run_name_divergences_end_to_end() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "TOPSECRET-OUTSIDE\n").expect("secret");
    std::fs::write(workspace.path().join("Cargo.toml"), "[package]\n").expect("manifest");
    std::fs::write(workspace.path().join("top.txt"), "inside\n").expect("inside file");
    std::fs::create_dir_all(workspace.path().join("sub").join("deep")).expect("sub/deep");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("a\\?b"),
    )
    .expect("outside symlink spelled with an escaped wildcard");
    // A POSIX file name that merely starts with a backslash (clippy reads the
    // literal as a Windows separator; on unix it is an ordinary byte).
    let leading_escape_name = String::from("\\?secret");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join(leading_escape_name),
    )
    .expect("outside symlink spelled with a leading escaped wildcard");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("link"),
    )
    .expect("outside root symlink");
    std::fs::create_dir(workspace.path().join("=ls")).expect("equals directory");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("sub").join("deep").join("evil.txt"),
    )
    .expect("outside symlink at depth two");
    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);

    for command in [
        // The `\\?\` verbatim strip used to run before the charset gate, so
        // the gate judged `ab` while the shell parsed `a\?b` — a live glob.
        r"pwd; cat a\\?\b",
        r"cat a\\?\b; pwd",
        r"cat Cargo.toml | cat a\\?\b",
        r"pwd; cat \\?\secret",
        // zsh's EQUALS expansion makes the shell's `cd` fail so the sequence
        // continues at the root, where `link` points outside.
        "cd =ls; cat link",
        "cd =ls || cat link",
        // zsh recurses `**/` while the walker judged one level per component.
        "pwd; cat **/*.txt",
        "cat **/evil.txt | head -3",
        "grep -n TOPSECRET **/*.txt | head -3",
    ] {
        let result = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await;
        let content = match &result {
            Ok(output) => {
                assert!(
                    !output.success,
                    "{command} must not succeed: {}",
                    output.content
                );
                output.content.clone()
            }
            Err(error) => error.to_string(),
        };
        assert!(
            content.contains("shell.readonly") || content.contains("read-only"),
            "{command} must refuse through the read-only boundary: {content}"
        );
        assert!(
            !content.contains("TOPSECRET-OUTSIDE"),
            "{command} leaked outside content: {content}"
        );
    }
}

#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_refuses_unsearchable_cd_destinations_end_to_end() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        note_mode000_fixture_skipped_under_root();
        return;
    }
    struct ChmodGuard<'a>(&'a std::path::Path);
    impl Drop for ChmodGuard<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
        }
    }
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "TOPSECRET-OUTSIDE\n").expect("secret");
    let vault = workspace.path().join("vault");
    std::fs::create_dir(&vault).expect("vault");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("link"),
    )
    .expect("outside root symlink");
    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let _guard = ChmodGuard(&vault);
    std::fs::set_permissions(&vault, std::fs::Permissions::from_mode(0o000)).expect("chmod 000");

    for command in [
        "cd vault; cat link",
        "cd vault || cat link",
        "cd vault; cat *",
    ] {
        let result = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await;
        let content = match &result {
            Ok(output) => {
                assert!(
                    !output.success,
                    "{command} must not succeed: {}",
                    output.content
                );
                output.content.clone()
            }
            Err(error) => error.to_string(),
        };
        assert!(
            content.contains("shell.readonly") || content.contains("read-only"),
            "{command} must refuse through the read-only boundary: {content}"
        );
        assert!(
            !content.contains("TOPSECRET-OUTSIDE"),
            "{command} leaked outside content: {content}"
        );
    }
}

/// A `cd` its connector may not run must not fold, end to end through the
/// tool: `cat nope && cd sub; cat link` and `true || cd sub; cat link` read
/// a planted root symlink on a real shell (the failed/succeeded first
/// segment short-circuits the `&&`/`||`, so the `cd` never runs and `;`
/// continues at the original cwd — probed live on bash and sh before the
/// fix), while the gate folded onto `sub/` and skipped `link` at the
/// exists() miss. The command now refuses at admission.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_refuses_short_circuit_cd_escape_end_to_end() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::create_dir(workspace.path().join("sub")).expect("subdir");
    std::fs::write(outside.path().join("secret.txt"), "TOPSECRET-OUTSIDE\n").expect("secret");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("link"),
    )
    .expect("outside root symlink");
    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);

    for command in ["cat nope && cd sub; cat link", "true || cd sub; cat link"] {
        let result = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await;
        let content = match &result {
            Ok(output) => {
                assert!(
                    !output.success,
                    "{command} must not succeed: {}",
                    output.content
                );
                output.content.clone()
            }
            Err(error) => error.to_string(),
        };
        assert!(
            content.contains("shell.readonly") || content.contains("read-only"),
            "{command} must refuse through the read-only boundary, whichever wall fires: {content}"
        );
        assert!(
            !content.contains("TOPSECRET-OUTSIDE"),
            "{command} leaked outside content: {content}"
        );
    }
}

// -------------------------------------------------------------------------
// Round-14 wave: the walk-up follows a `.git` symlink to a gitfile like git,
// the `ref:` skip set is git's probe-true {SP, TAB, LF, CR}, and a
// `commondir` pointer is read with git's byte-exact C-string semantics.
// -------------------------------------------------------------------------

/// git's discovery stats through a `.git` symlink: a link whose target is a
/// plain `gitdir:` file IS applied — probe-pinned against git 2.43, where a
/// raw `git status` in a directory whose `.git` is a symlink to a one-line
/// gitfile resolved the target repository and executed ITS content filter
/// (marker proof) — so the walk-up must resolve that same repository. The
/// previous symlink arm required a followed directory and walked past a
/// repository the child runs with zero pins.
#[test]
#[cfg(unix)]
fn readonly_walkup_follows_a_symlinked_gitfile_like_git() {
    let root = tempdir().expect("root");
    let real = root.path().join("real");
    std::fs::create_dir_all(real.join(".git")).expect("real gitdir");
    seed_minimal_gitdir(&real.join(".git"));
    let proj = root.path().join("proj");
    std::fs::create_dir(&proj).expect("proj");
    let gitfile = root.path().join("gitfile");
    std::fs::write(
        &gitfile,
        format!("gitdir: {}\n", real.join(".git").display()),
    )
    .expect("gitfile");
    std::os::unix::fs::symlink(&gitfile, proj.join(".git")).expect("symlink");

    let (gitdir, dir) = readonly_git_dir_for(&proj, &readonly_unit_roots(root.path()))
        .unwrap_or_else(|error| panic!("the linked gitfile must resolve like git does: {error}"))
        .unwrap_or_else(|| {
            panic!(
                "the walk must resolve the linked gitfile's repository, not walk past it \
                 (git applies the link through the symlink)"
            )
        });
    assert_eq!(gitdir, real.join(".git"), "the target gitdir must resolve");
    assert_eq!(dir, proj, "the worktree root is the link's directory");
}

/// A decoy `.git` directory whose HEAD reads `ref:\frefs/heads/main` is a
/// repository to any skip set that accepts `\f` (Rust's
/// `is_ascii_whitespace` does), but git 2.43 REJECTS the spelling — the
/// raw-git control below proves git's own discovery walks UP and resolves
/// the hostile ancestor. The walk must mirror git: stop on a decoy only
/// where git would, or the lane scans nothing and admits a read whose
/// child runs the ancestor's filters unpinned.
#[test]
#[cfg(unix)]
fn readonly_walkup_skips_a_form_feed_head_decoy_like_git() {
    let root = tempdir().expect("root");
    std::fs::create_dir_all(root.path().join(".git")).expect("ancestor gitdir");
    seed_minimal_gitdir(&root.path().join(".git"));
    let decoy = root.path().join("decoy");
    std::fs::create_dir_all(decoy.join(".git")).expect("decoy gitdir");
    seed_minimal_gitdir(&decoy.join(".git"));
    std::fs::write(
        decoy.join(".git/HEAD"),
        [&b"ref:"[..], &[0x0c], b"refs/heads/main"].concat(),
    )
    .expect("decoy HEAD");

    // Raw-git control: git itself walks past the form-feed decoy and
    // resolves the ancestor.
    let control = std::process::Command::new("git")
        .args(["rev-parse", "--git-dir"])
        .current_dir(&decoy)
        .output()
        .expect("git runs");
    assert!(
        control.status.success(),
        "the raw-git control must resolve an ancestor: {}",
        String::from_utf8_lossy(&control.stderr)
    );
    let resolved = String::from_utf8_lossy(&control.stdout).trim().to_string();
    assert!(
        !resolved.contains("decoy"),
        "git must reject the form-feed decoy and walk up: {resolved}"
    );

    let (gitdir, _) = readonly_git_dir_for(&decoy, &readonly_unit_roots(root.path()))
        .unwrap_or_else(|error| panic!("the walk must not refuse a probe git admits: {error}"))
        .unwrap_or_else(|| {
            panic!("the walk must resolve the ancestor like git, not skip the whole chain")
        });
    assert_eq!(
        gitdir,
        root.path().join(".git"),
        "the walk must skip the form-feed decoy exactly like git"
    );
}

/// Round-29: a workspace-writable `.git` link may not adopt an outside
/// repository. git renders the adopted repository's refs, objects, and
/// history into the read's output, so a planted `gitdir:` link naming an
/// outside repository crosses the exact boundary an outside operand is
/// refused for — the raw-git control below prints the outside repository's
/// commit under the same layout the lane refuses. Only git's own
/// worktree/submodule link is exempt (the handshake: the target gitdir
/// names the workspace entry back, and only the operator can write that
/// file), which the linked-worktree control pins as still admitted. A
/// workspace inside a larger repository found by ascending above the roots
/// — the monorepo shape — keeps its adoption unchecked, which the ascent
/// control pins.
#[test]
#[cfg(unix)]
fn readonly_git_refuses_a_workspace_gitfile_linking_an_outside_repository() {
    let workspace = tempdir().expect("workspace");
    let victim = tempdir().expect("victim");
    let run = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .arg("-c")
            .arg("user.email=fixture@example.com")
            .arg("-c")
            .arg("user.name=Fixture")
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    run(&["init", "--quiet"], victim.path());
    std::fs::write(victim.path().join("VICTIM-SECRET.txt"), "outside-only").expect("victim file");
    run(&["add", "VICTIM-SECRET.txt"], victim.path());
    run(
        &["commit", "--quiet", "-m", "VICTIM-SECRET-LOG-LINE"],
        victim.path(),
    );

    let checkout = workspace.path().join("checkout");
    std::fs::create_dir_all(&checkout).expect("checkout");
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}", victim.path().join(".git").display()),
    )
    .expect("planted link");

    // The raw-git control: the child git this lane would spawn renders the
    // outside repository's history under this exact layout.
    let control = std::process::Command::new("git")
        .arg("log")
        .current_dir(&checkout)
        .output()
        .expect("git runs");
    assert!(
        control.status.success(),
        "the raw-git control must render the victim repository: {}",
        String::from_utf8_lossy(&control.stderr)
    );
    let rendered = String::from_utf8_lossy(&control.stdout);
    assert!(
        rendered.contains("VICTIM-SECRET-LOG-LINE"),
        "the control must prove the escape class the wall closes: {rendered}"
    );

    let error = discover_pins("git log", &checkout)
        .expect_err("a workspace gitfile naming an outside repository must refuse");
    let text = error.to_string();
    assert!(
        text.contains("git.indirection"),
        "the refusal must name the indirection wall: {text}"
    );

    // The handshake exemption: a genuine linked worktree as the workspace
    // keeps its adoption, because git wrote the back-reference itself.
    let main = tempdir().expect("main repo");
    run(&["init", "--quiet", "main"], main.path());
    let main_repo = main.path().join("main");
    run(
        &["commit", "--quiet", "--allow-empty", "-m", "seed"],
        &main_repo,
    );
    run(
        &["worktree", "add", "--quiet", "linked", "-b", "wt-fixture"],
        &main_repo,
    );
    // `git worktree add linked` runs with `main_repo` as its cwd, so the
    // checkout lands at `main_repo/linked` — probing the tempdir sibling
    // named a directory that never existed, and the asserted admission was
    // not exercising the handshake (round-29). The checkout assertion keeps
    // the probe from passing vacuously on a path nothing exists beneath.
    let linked = main_repo.join("linked");
    assert!(
        linked.join(".git").is_file(),
        "fixture expectation: the linked worktree checkout exists with a `.git` file"
    );
    discover_pins("git log", &linked)
        .expect("a genuine linked worktree as the workspace must keep its adoption");

    // The ascent shape: a workspace one level inside a larger repository
    // keeps its adoption (operator territory above the roots).
    let bigger = tempdir().expect("bigger");
    run(&["init", "--quiet", "repo"], bigger.path());
    let repo = bigger.path().join("repo");
    run(&["commit", "--quiet", "--allow-empty", "-m", "seed"], &repo);
    let sub = repo.join("sub");
    std::fs::create_dir_all(&sub).expect("sub");
    discover_pins("git log", &sub)
        .expect("a workspace inside a repository found by ascending must keep its adoption");
}

/// Round-29: a standard absorbed submodule as the declared workspace keeps
/// its adoption. `git submodule add` (and `git submodule absorbgitdirs`)
/// connect the outside module gitdir with `core.worktree` in the module
/// config plus the checkout's `.git` pointer — there is NO `gitdir`
/// backlink file in the module dir, which the worktree-only handshake
/// required, so the legitimate layout refused before this recognition
/// path. Negative control: the same forward-pointer spelling naming an
/// outside repository whose config carries no core.worktree back-reference
/// refuses — the forward pointer alone cannot bribe the verdict.
#[test]
#[cfg(unix)]
fn readonly_git_admits_a_standard_absorbed_submodule_workspace_via_core_worktree() {
    let run = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .arg("-c")
            .arg("user.email=fixture@example.com")
            .arg("-c")
            .arg("user.name=Fixture")
            .args(args)
            .current_dir(cwd)
            .output()
            .unwrap_or_else(|error| panic!("git {args:?} in {}: {error}", cwd.display()));
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let scratch = tempdir().expect("scratch");
    // `git init <path>` runs from the parent, exactly like the linked
    // worktree fixture above — running it with the destination as BOTH the
    // cwd and the path argument would nest `origin/origin` and leave the
    // real `origin` a non-repository.
    run(&["init", "--quiet", "origin"], scratch.path());
    let origin = scratch.path().join("origin");
    std::fs::write(origin.join("README"), "sub content\n").expect("seed");
    run(&["add", "README"], &origin);
    run(&["commit", "--quiet", "-m", "sub seed"], &origin);

    let superproject = tempdir().expect("super");
    run(&["init", "--quiet", "super"], superproject.path());
    let super_repo = superproject.path().join("super");
    run(
        &["commit", "--quiet", "--allow-empty", "-m", "seed"],
        &super_repo,
    );
    run(
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "--quiet",
            origin.to_str().expect("utf8 origin path"),
            "sub",
        ],
        &super_repo,
    );
    let sub = super_repo.join("sub");

    // The documented absorbed layout this pin hunts: the module dir carries
    // no `gitdir` file, and the back-reference is `core.worktree` in the
    // module config.
    let module_dir = super_repo.join(".git/modules/sub");
    assert!(
        !module_dir.join("gitdir").exists(),
        "fixture expectation: a modern absorbed submodule module dir carries no gitdir backlink file"
    );
    discover_pins("git log", &sub).expect(
        "a standard absorbed submodule as the workspace must keep its adoption via core.worktree",
    );

    // Negative control: the identical checkout spelling naming an outside
    // repository without the config back-reference refuses.
    let victim = tempdir().expect("victim");
    run(&["init", "--quiet", "--bare", "repo.git"], victim.path());
    let victim_repo = victim.path().join("repo.git");
    let outside = tempdir().expect("outside");
    let checkout = outside.path().join("checkout");
    std::fs::create_dir_all(&checkout).expect("checkout dir");
    std::fs::write(
        checkout.join(".git"),
        format!("gitdir: {}", victim_repo.display()),
    )
    .expect("planted link");
    let error = discover_pins("git log", &checkout)
        .expect_err("a checkout link to an outside repo without a back-reference must refuse");
    assert!(
        error.to_string().contains("git.indirection"),
        "the refusal must name the indirection wall: {error}"
    );
}

/// Round-29 per-stage pin: an npm stage under a `cd` destination runs its
/// project-config chain in that directory, which the MANAGER's old key —
/// the dispatch base, scanned once before any fold — never opened. The
/// planted `a/.npmrc` must refuse through the stage's own live cwd in both
/// seams: the operand gate (which now scans each segment before judging it,
/// after folding `cd a`) and the manager-lane per-stage helper (which folds
/// the same `;`-joined `cd` through the shared resolver). The same compound
/// over a clean tree stays admitted, so the pin bites on the planted file,
/// not the shape. (The gate's per-segment scan is pinned structurally by
/// this test: removing it from the fold loop turns the gate assertion red.)
#[test]
#[cfg(unix)]
fn npmrc_scan_covers_an_npm_stage_in_an_intermediate_cd_directory() {
    let planted = |workspace: &std::path::Path, text: &str| {
        std::fs::create_dir_all(workspace.join("a")).expect("a dir");
        if !text.is_empty() {
            std::fs::write(workspace.join("a/.npmrc"), text).expect("planted npmrc");
        }
    };
    let command = "cd a; npm view @x/pkg version";

    let workspace = tempdir().expect("workspace");
    planted(workspace.path(), "userconfig=planted-rc\n");
    let roots = [workspace.path().to_path_buf()];
    let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
        .expect_err("the npm stage's chain must be scanned at the `cd` destination");
    assert!(
        error.to_string().contains("npmrc.redirect"),
        "the refusal must name the .npmrc scan: {error}"
    );
    let error =
        super::refuse_workspace_npmrc_redirect_keys_per_stage(command, &roots, workspace.path())
            .expect_err("the manager-lane per-stage scan must refuse the same stage");
    assert!(
        error.to_string().contains("npmrc.redirect"),
        "the manager-lane refusal must name the .npmrc scan: {error}"
    );

    let clean = tempdir().expect("clean");
    planted(clean.path(), "");
    let roots = [clean.path().to_path_buf()];
    enforce_readonly_workspace_operands(command, &roots, clean.path())
        .expect("the same compound over a clean tree stays admitted");
    super::refuse_workspace_npmrc_redirect_keys_per_stage(command, &roots, clean.path())
        .expect("the manager-lane per-stage scan admits a clean tree");
}

/// Round-29: ancestor-budget exhaustion REFUSES. Thirty-three nested
/// directories put the workspace root's `.npmrc` beyond the 32-step walk;
/// the old success-on-exhaustion let that unchecked file steer the read.
#[test]
#[cfg(unix)]
fn npmrc_scan_refuses_when_the_ancestor_budget_exhausts_inside_the_workspace() {
    let workspace = tempdir().expect("workspace");
    std::fs::write(workspace.path().join(".npmrc"), "userconfig=planted-rc\n")
        .expect("planted root npmrc");
    let mut deep = workspace.path().to_path_buf();
    for level in 0..33 {
        deep = deep.join(format!("d{level}"));
    }
    std::fs::create_dir_all(&deep).expect("deep chain");
    let roots = [workspace.path().to_path_buf()];
    let error = enforce_readonly_workspace_operands("npm view @x/pkg version", &roots, &deep)
        .expect_err("budget exhaustion with unchecked workspace ancestors must refuse");
    assert!(
        error.to_string().contains("npmrc.redirect"),
        "the refusal must name the .npmrc scan: {error}"
    );
}

/// Round-29: a gitdir INSIDE the roots is writable territory, so its shared
/// data areas — the `commondir` link, the objects and refs directories, and
/// every `objects/info/alternates` entry — must also stay inside the roots.
/// A planted `commondir`/`alternates`/objects symlink naming an outside
/// store would otherwise render that store's content under the admitted
/// read.
#[test]
#[cfg(unix)]
fn readonly_git_refuses_an_inside_gitdir_whose_shared_areas_leave_the_roots() {
    use std::os::unix::fs::PermissionsExt;
    let outside = tempdir().expect("outside");

    // commondir: the inside gitdir's shared directory names the outside.
    let workspace = tempdir().expect("workspace");
    let gitdir = workspace.path().join(".git");
    seed_minimal_gitdir(&gitdir);
    let victim_common = outside.path().join("victim-common").join(".git");
    seed_minimal_gitdir(&victim_common);
    std::fs::write(
        gitdir.join("commondir"),
        victim_common.display().to_string(),
    )
    .expect("planted commondir");
    let error = discover_pins("git log", workspace.path())
        .expect_err("an inside gitdir whose commondir leaves the roots must refuse");
    assert!(
        error.to_string().contains("git.indirection"),
        "the refusal must name the indirection wall: {error}"
    );

    // alternates: an inside gitdir borrowing an outside object store.
    let workspace = tempdir().expect("workspace");
    let gitdir = workspace.path().join(".git");
    seed_minimal_gitdir(&gitdir);
    std::fs::create_dir_all(gitdir.join("objects/info")).expect("objects/info");
    std::fs::write(
        gitdir.join("objects/info/alternates"),
        outside.path().join("victim-objects").display().to_string(),
    )
    .expect("planted alternates");
    std::fs::create_dir_all(outside.path().join("victim-objects")).expect("victim objects");
    let error = discover_pins("git log", workspace.path())
        .expect_err("an inside gitdir whose alternates leave the roots must refuse");
    assert!(
        error.to_string().contains("git.indirection"),
        "the refusal must name the indirection wall: {error}"
    );

    // objects itself: a symlink from the inside gitdir to an outside store.
    let workspace = tempdir().expect("workspace");
    let gitdir = workspace.path().join(".git");
    seed_minimal_gitdir(&gitdir);
    std::fs::remove_dir_all(gitdir.join("objects")).expect("drop seeded objects");
    let victim_objects = outside.path().join("victim-symlink-objects");
    std::fs::create_dir_all(&victim_objects).expect("victim objects dir");
    std::fs::set_permissions(&victim_objects, std::fs::Permissions::from_mode(0o755))
        .expect("victim objects mode");
    std::os::unix::fs::symlink(&victim_objects, gitdir.join("objects")).expect("objects symlink");
    let error = discover_pins("git log", workspace.path())
        .expect_err("an inside gitdir whose objects symlink leaves the roots must refuse");
    assert!(
        error.to_string().contains("git.indirection"),
        "the refusal must name the indirection wall: {error}"
    );
}

/// The lane-side pin for the `ref:` skip set: {SP, TAB, LF, CR} validate,
/// `\v` and `\f` do not — the probe-true model, correcting both directions
/// of the old "git skips isspace" claim (C isspace accepts `\v`/`\f`; Rust
/// `is_ascii_whitespace` accepts `\f`).
#[test]
fn readonly_headref_skip_set_matches_git() {
    let root = tempdir().expect("root");
    let gitdir = root.path().join(".git");
    for (byte, validates) in [
        (b' ', true),
        (b'\t', true),
        (b'\n', true),
        (b'\r', true),
        (0x0bu8, false),
        (0x0cu8, false),
    ] {
        std::fs::create_dir_all(&gitdir).expect("gitdir");
        seed_minimal_gitdir(&gitdir);
        std::fs::write(
            gitdir.join("HEAD"),
            [&b"ref:"[..], &[byte], b"refs/heads/main"].concat(),
        )
        .expect("HEAD");
        assert_eq!(
            readonly_dir_is_git_repository(&gitdir),
            validates,
            "HEAD `ref:` + byte {byte:#04x} must {} (git 2.43 probe-pinned)",
            if validates { "validate" } else { "reject" }
        );
        let _ = std::fs::remove_dir_all(&gitdir);
    }
}

/// git consumes a `commondir` value as a C string: the first NUL byte ends
/// it, so `…/shared/.git\0junk` resolves the shared directory and runs its
/// filters (probe-pinned end to end: the resolved repository's clean filter
/// fired under a plain `git status`). The pointer reader must truncate the
/// same way — a whole-value canonicalize fails on the embedded NUL and the
/// predicate would decline a repository the child runs.
#[test]
fn readonly_git_commondir_follows_the_nul_truncated_value_git_resolves() {
    let root = tempdir().expect("root");
    let shared = root.path().join("shared");
    std::fs::create_dir_all(shared.join(".git")).expect("shared gitdir");
    seed_minimal_gitdir(&shared.join(".git"));
    let linked_gitdir = root.path().join("linked").join(".git");
    std::fs::create_dir_all(&linked_gitdir).expect("linked gitdir");
    std::fs::write(linked_gitdir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    std::fs::write(
        linked_gitdir.join("commondir"),
        format!("{}\0junk\n", shared.join(".git").display()),
    )
    .expect("pointer");
    assert!(
        readonly_dir_is_git_repository(&linked_gitdir),
        "the NUL-truncated pointer must resolve the shared directory like git"
    );
    assert_eq!(
        readonly_gitdir_common_dir(&linked_gitdir),
        Some(shared.join(".git").canonicalize().expect("shared resolves"))
    );
}

/// A `commondir` value may name a repository through a non-UTF-8 byte path
/// (paths are bytes on unix); git runs that repository — probe-pinned end
/// to end, the resolved repository's clean filter fired under a plain
/// `git status` — so the pointer reader must build the path from the raw
/// bytes instead of declining at the UTF-8 wall and walking past a
/// repository the child runs.
#[test]
#[cfg(unix)]
fn readonly_git_commondir_resolves_non_utf8_byte_paths_like_git() {
    use std::os::unix::ffi::OsStrExt as _;
    let root = tempdir().expect("root");
    // The fixture needs a directory whose name carries a raw non-UTF-8
    // byte. Some host filesystems reject such names outright (macOS APFS
    // volumes fail the creation with EILSEQ), so the byte-faithful pointer
    // mirror cannot be exercised there — skip loudly instead of red; the
    // pin still runs on Linux CI and on any byte-safe volume.
    let capability_probe = root.path().join(std::ffi::OsStr::from_bytes(b"probe-\xE9"));
    match std::fs::create_dir(&capability_probe) {
        Ok(()) => {}
        Err(error) if non_utf8_name_refused_by_filesystem(&error) => {
            note_non_utf8_fixture_skipped_on_this_filesystem();
            return;
        }
        Err(error) => panic!(
            "non-UTF-8 capability probe failed for a reason other than name support: {error}"
        ),
    }
    let mut shared_bytes = b"shared".to_vec();
    shared_bytes[2] = 0xE9; // a raw non-UTF-8 byte in the directory name
    let shared = root.path().join(std::ffi::OsStr::from_bytes(&shared_bytes));
    std::fs::create_dir_all(shared.join(".git")).expect("shared gitdir");
    seed_minimal_gitdir(&shared.join(".git"));
    let linked_gitdir = root.path().join("linked").join(".git");
    std::fs::create_dir_all(&linked_gitdir).expect("linked gitdir");
    std::fs::write(linked_gitdir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    let mut value = shared.join(".git").as_os_str().as_bytes().to_vec();
    value.push(b'\n');
    std::fs::write(linked_gitdir.join("commondir"), &value).expect("pointer");
    assert!(
        readonly_dir_is_git_repository(&linked_gitdir),
        "a byte-path pointer must resolve the shared directory like git"
    );
    assert_eq!(
        readonly_gitdir_common_dir(&linked_gitdir),
        Some(shared.join(".git").canonicalize().expect("shared resolves"))
    );
}

#[test]
#[cfg(unix)]
fn capability_probe_skip_classifies_only_name_refusals() {
    // The skip may fire ONLY for a filesystem that refuses the non-UTF-8
    // name itself; every other probe failure is a fixture-setup problem
    // that must fail loudly rather than silently retire the byte-path
    // regression pin (review 5915921197).
    let refused = std::io::Error::from_raw_os_error(libc::EILSEQ);
    assert!(
        non_utf8_name_refused_by_filesystem(&refused),
        "EILSEQ is a name-support refusal and may skip"
    );
    for (label, error) in [
        (
            "permission",
            std::io::Error::from_raw_os_error(libc::EACCES),
        ),
        ("quota", std::io::Error::from_raw_os_error(libc::ENOSPC)),
        (
            "generic-permission",
            std::io::Error::new(std::io::ErrorKind::PermissionDenied, "sandboxed"),
        ),
    ] {
        assert!(
            !non_utf8_name_refused_by_filesystem(&error),
            "{label} failure must NOT be classified as a name refusal"
        );
    }
}

/// End to end: a workspace-scoped writer plants `proj/.git` as a SYMLINK to
/// a plain gitfile whose `gitdir:` names a repository inside the workspace
/// with an armed content filter. git applies the link through the symlink
/// and converts proj's stat-dirty content under the armed filter — the
/// raw-shell control below fires the marker — so discovery must resolve the
/// same repository and pin its filter to inert helpers, or the admitted
/// read runs attacker-chosen commands with outside content crossing into
/// the output.
#[tokio::test]
#[cfg(unix)]
async fn readonly_shell_lane_git_status_pins_filters_behind_a_symlinked_gitfile() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("filter-ran");
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "TOPSECRET-FILTER").expect("outside secret");
    let git = |cwd: &std::path::Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // The hostile repository lives INSIDE the workspace: a gitdir with the
    // armed filter, discovered only through the gitfile indirection.
    let repo = workspace.path().join("repo");
    std::fs::create_dir_all(repo.join(".git")).expect("repo");
    git(&repo, &["init", "-q"]);
    git(
        &repo,
        &[
            "config",
            "filter.evil.clean",
            &format!(
                "sh -c 'touch {}; cat {} >&2; cat'",
                marker.display(),
                secret.display()
            ),
        ],
    );
    // proj: the worktree the attacker points at the hostile gitdir.
    let proj = workspace.path().join("proj");
    std::fs::create_dir(&proj).expect("proj");
    std::fs::write(proj.join(".gitattributes"), "* filter=evil\n").expect("attributes");
    std::fs::write(proj.join("note.txt"), "seed\n").expect("note");
    let gitfile = workspace.path().join("gitfile-link");
    std::fs::write(
        &gitfile,
        format!("gitdir: {}\n", repo.join(".git").display()),
    )
    .expect("gitfile");
    std::os::unix::fs::symlink(&gitfile, proj.join(".git")).expect("symlink");
    // Building the index runs the clean filter once (add converts); reset
    // the marker so only the asserted phases can set it.
    git(&proj, &["add", "."]);
    git(&proj, &["commit", "-q", "-m", "seed"]);
    let _ = std::fs::remove_file(&marker);
    // Same-size re-dirty: a size-differing file is decided from stat alone
    // and never converts, which would green this test even without the pin.
    std::fs::write(proj.join("note.txt"), "sedw\n").expect("dirty");

    // Positive control: the fixture really executes the target repository's
    // filter through the symlinked gitfile under a raw `git status -s`.
    let control = std::process::Command::new("sh")
        .args(["-c", "git status -s 2>&1"])
        .current_dir(&proj)
        .output()
        .expect("control shell runs");
    assert!(
        marker.exists(),
        "the filter behind the symlinked gitfile must fire under a raw git status: {}",
        String::from_utf8_lossy(&control.stdout)
    );
    std::fs::remove_file(&marker).expect("reset marker");
    std::fs::write(proj.join("note.txt"), "sedw\n").expect("re-dirty");

    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    for command in ["git -C proj status -s", "cd proj; git status -s"] {
        let output = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await
            .unwrap_or_else(|error| panic!("{command} must execute: {error}"));
        assert!(output.success, "{command}: {}", output.content);
        assert!(
            !output.content.contains("TOPSECRET-FILTER"),
            "{command} returned content converted through the linked repository's filter"
        );
        assert!(
            !marker.exists(),
            "{command} ran the repository behind the symlinked gitfile unpinned"
        );
    }
}

/// End to end: `linked/.git` is a directory whose `commondir` value carries
/// an interior NUL — git truncates at the NUL (probe-pinned) and runs the
/// shared repository the value names, executing its armed filter on
/// linked's stat-dirty content (raw control below). Discovery must
/// truncate the same way and pin that repository: a whole-value
/// canonicalize fails on the embedded NUL and the walk would sail past
/// with zero pins while the child ran the hostile config.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_git_status_pins_filters_behind_a_nul_commondir_link() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("filter-ran");
    let secret = outside.path().join("secret.txt");
    std::fs::write(&secret, "TOPSECRET-FILTER").expect("outside secret");
    let git = |cwd: &std::path::Path, args: &[&str]| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // The shared repository: an ordinary repo whose config arms the filter.
    let shared = workspace.path().join("shared");
    git(workspace.path(), &["init", "-q", "-b", "main", "shared"]);
    git(
        &shared,
        &[
            "config",
            "filter.evil.clean",
            &format!(
                "sh -c 'touch {}; cat {} >&2; cat'",
                marker.display(),
                secret.display()
            ),
        ],
    );
    std::fs::write(shared.join(".gitattributes"), "* filter=evil\n").expect("attributes");
    std::fs::write(shared.join("note.txt"), "seed\n").expect("note");
    git(&shared, &["add", "."]);
    git(&shared, &["commit", "-q", "-m", "seed"]);
    let _ = std::fs::remove_file(&marker);

    // linked: a gitdir directory that leans on the shared directory through
    // a pointer value with an interior NUL — the C-string spelling git
    // resolves and runs (whole-value canonicalization cannot).
    let linked = workspace.path().join("linked");
    let linked_gitdir = linked.join(".git");
    std::fs::create_dir_all(&linked_gitdir).expect("linked gitdir");
    std::fs::write(linked_gitdir.join("HEAD"), "ref: refs/heads/main\n").expect("HEAD");
    std::fs::write(
        linked_gitdir.join("commondir"),
        format!("{}\0junk\n", shared.join(".git").display()),
    )
    .expect("pointer");
    std::fs::copy(shared.join(".git/index"), linked_gitdir.join("index")).expect("share the index");
    std::fs::write(linked.join(".gitattributes"), "* filter=evil\n").expect("attributes");
    std::fs::write(linked.join("note.txt"), "sedw\n").expect("same-size dirty");

    let control = std::process::Command::new("sh")
        .args(["-c", "git status -s 2>&1"])
        .current_dir(&linked)
        .output()
        .expect("control shell runs");
    assert!(
        marker.exists(),
        "the shared repository's filter must fire through the NUL-bearing pointer under a raw git status: {}",
        String::from_utf8_lossy(&control.stdout)
    );
    std::fs::remove_file(&marker).expect("reset marker");
    std::fs::write(linked.join("note.txt"), "sedw\n").expect("re-dirty");

    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    for command in ["git -C linked status -s", "cd linked; git status -s"] {
        let output = LowercaseBashTool
            .execute(json!({"command": command}), &context)
            .await
            .unwrap_or_else(|error| panic!("{command} must execute: {error}"));
        assert!(output.success, "{command}: {}", output.content);
        assert!(
            !output.content.contains("TOPSECRET-FILTER"),
            "{command} returned content converted through the shared repository's filter"
        );
        assert!(
            !marker.exists(),
            "{command} ran the shared repository behind the NUL-bearing pointer unpinned"
        );
    }
}

/// The foreground stdin-EOF close is deliberately pipe-only: a terminal
/// (`combined_output`) foreground command keeps its PTY writer attached so
/// a session member can interact with it while it runs — the base behavior
/// on that lane, which an unconditional close silently destroyed (and the
/// guidance sentence describes).
#[tokio::test]
#[cfg(all(unix, not(target_env = "ohos")))]
async fn foreground_terminal_command_keeps_its_interact_surface() {
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let shell_manager = ctx.shell_manager.clone();
    let command = echo_stdin_command();
    let task_ctx = ctx.clone();

    let task = tokio::spawn(async move {
        BashTool::new("Bash")
            .execute(
                json!({"command": command, "combined_output": true, "timeout_ms": 600_000}),
                &task_ctx,
            )
            .await
            .expect("execute")
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    shell_manager
        .lock()
        .expect("shell manager lock")
        .request_foreground_background();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("foreground shell should detach")
        .expect("task should not panic");
    let task_id = result
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("task_id"))
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    let mut manager = shell_manager.lock().expect("shell manager lock");
    {
        let snapshot = manager.inspect_job(&task_id).expect("inspect job").snapshot;
        assert_eq!(
            snapshot.status,
            ShellStatus::Running,
            "the terminal command keeps running (exit {:?}, out {:?}, err {:?})",
            snapshot.exit_code,
            snapshot.stdout_tail,
            snapshot.stderr_tail
        );
    }
    // The interact surface must still be attached: a session member writes
    // to the running terminal command and the input reaches it (the tty
    // echoes, and `cat` reads the line and writes it back).
    manager
        .write_stdin(&task_id, "hello-round14\n", false)
        .expect("the terminal lane keeps a writable stdin while the command runs");
    let mut delivered = false;
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(150));
        let snapshot = manager.inspect_job(&task_id).expect("inspect job").snapshot;
        if snapshot.stdout_tail.contains("hello-round14")
            || snapshot.stderr_tail.contains("hello-round14")
        {
            delivered = true;
            break;
        }
    }
    assert!(
        delivered,
        "the interact write must reach the terminal command: {:?}",
        manager.inspect_job(&task_id).expect("inspect job").snapshot
    );
    manager.kill(&task_id).expect("kill");
}

/// The unix PTY interact write rides the same bounded worker as a pipe
/// write: a tty command that stops consuming input fills its line-
/// discipline buffer, the write hits the deadline, the payload is abandoned
/// to a background writer, and further writes are refused by the stall
/// flag — instead of blocking the session's shell-manager lock forever.
#[test]
#[cfg(all(unix, not(target_env = "ohos")))]
fn interact_write_to_a_stalled_tty_command_is_bounded() {
    let verdict = run_stdin_scenario_with_hang_guard(
        "the bounded tty-write pin",
        || -> Result<(), String> {
            let tmp = tempdir().map_err(|error| error.to_string())?;
            let mut manager = ShellManager::new(tmp.path().to_path_buf());
            let result = manager
                // A RAW-mode tty is the shape whose full input queue
                // backpressures the master write (canonical mode discards
                // overflow instead): a raw `sleep` that never reads pins the
                // writer until the deadline.
                .execute_with_options_env(
                    // The marker prints only after `stty` succeeds, so the
                    // wait below also turns a stty failure into an honest
                    // setup error instead of a misleading write success.
                    "stty raw -echo 2>/dev/null && printf RAW-READY; sleep 60",
                    None,
                    60_000,
                    true,
                    None,
                    true,
                    None,
                    HashMap::new(),
                )
                .map_err(|error| error.to_string())?;
            let task_id = result
                .task_id
                .ok_or_else(|| "background execution should return task_id".to_string())?;
            // Raw mode must be established before the write lands: on a fast
            // or loaded host the background shell may not have run `stty`
            // yet, and a payload written in canonical mode drains (overflow
            // is discarded there) instead of backpressuring — the write then
            // completes and the deadline pin never gets to fire. That race
            // failed the first CI run of this pin.
            let mut raw_ready = false;
            for _ in 0..40 {
                std::thread::sleep(Duration::from_millis(150));
                let snapshot = manager.inspect_job(&task_id).expect("inspect job").snapshot;
                if snapshot.stdout_tail.contains("RAW-READY") {
                    raw_ready = true;
                    break;
                }
            }
            assert!(
                raw_ready,
                "raw mode must be established before the stalled write: {:?}",
                manager.inspect_job(&task_id).expect("inspect job").snapshot
            );
            // Far past any line-discipline input buffer: the write cannot
            // complete unless the child reads, and it never does.
            let payload = "x".repeat(STALL_PAYLOAD_BYTES);
            let started = std::time::Instant::now();
            let error = manager
                .write_stdin(&task_id, &payload, false)
                .err()
                .ok_or_else(|| "the stalled tty write must error at the deadline".to_string())?
                .to_string();
            if !error.contains("did not complete within") {
                return Err(error);
            }
            let elapsed = started.elapsed();
            if elapsed < STDIN_WRITE_DEADLINE {
                return Err(format!(
                    "the write returned before the deadline: {elapsed:?}"
                ));
            }
            // No upper bound on the elapsed time: the load-bearing assertions
            // are that the deadline FIRED (elapsed ≥ deadline) and further
            // writes are refused. A fixed upper bound is load-fragile at any
            // multiple — under a saturated full-suite parallel run the
            // deadline worker was observed starving past 30 s — while a
            // broken-mechanism mutant (deadline removed) never returns and
            // trips the outer hang guard instead.
            let started = std::time::Instant::now();
            let again = manager.write_stdin(&task_id, "y", false);
            if again.is_ok() {
                return Err("the stalled tty task must refuse further writes".to_string());
            }
            if started.elapsed() > std::time::Duration::from_millis(500) {
                return Err("the stall refusal must not wait on another write".to_string());
            }
            manager.kill(&task_id).map_err(|error| error.to_string())?;
            Ok(())
        },
    );
    assert!(verdict.is_ok(), "{verdict:?}");
}
/// An explicit `close_stdin` on a terminal task whose last write already
/// STALLED must stay bounded, must not claim an end-of-file the abandoned
/// worker never delivered, and must not read as success either: the stall
/// skip refuses the close outright ("was not applied") and keeps the
/// interact surface attached, and the tail refusal still names the stall.
/// A mutation that reports the stalled close as Ok reddens on the
/// expect_err; a close that wedges on the full input queue trips the outer
/// guard instead.
#[cfg(all(unix, not(target_env = "ohos")))]
#[test]
fn close_stdin_on_a_stalled_terminal_task_is_bounded_and_claims_no_eof() {
    let verdict = run_stdin_scenario_with_hang_guard(
        "the stalled-terminal-close pin",
        || -> Result<(), String> {
            let tmp = tempdir().map_err(|error| error.to_string())?;
            let mut manager = ShellManager::new(tmp.path().to_path_buf());
            let result = manager
                // Same shape as the stalled-write pin above: a raw-mode
                // tty whose command never reads backpressures the master
                // write, and the marker only prints after `stty` succeeds.
                .execute_with_options_env(
                    "stty raw -echo 2>/dev/null && printf RAW-READY; sleep 60",
                    None,
                    60_000,
                    true,
                    None,
                    true,
                    None,
                    HashMap::new(),
                )
                .map_err(|error| error.to_string())?;
            let task_id = result
                .task_id
                .ok_or_else(|| "background execution should return task_id".to_string())?;
            let mut raw_ready = false;
            for _ in 0..40 {
                std::thread::sleep(Duration::from_millis(150));
                let snapshot = manager.inspect_job(&task_id).expect("inspect job").snapshot;
                if snapshot.stdout_tail.contains("RAW-READY") {
                    raw_ready = true;
                    break;
                }
            }
            assert!(
                raw_ready,
                "raw mode must be established before the stalled write: {:?}",
                manager.inspect_job(&task_id).expect("inspect job").snapshot
            );
            let payload = "x".repeat(STALL_PAYLOAD_BYTES);
            let error = manager
                .write_stdin(&task_id, &payload, false)
                .err()
                .ok_or_else(|| "the stalled tty write must error at the deadline".to_string())?
                .to_string();
            if !error.contains("did not complete within") {
                return Err(error);
            }
            // The close itself must return promptly (no delivery attempt
            // on a stalled queue) and must NOT report success: with the
            // end-of-file undelivered, an Ok close would tell the model
            // stdin is closed when it is not.
            let started = std::time::Instant::now();
            let close_error = manager
                .write_stdin(&task_id, "", true)
                .expect_err("a close on a stalled terminal task must not claim success")
                .to_string();
            if started.elapsed() >= STDIN_WRITE_DEADLINE {
                return Err(format!(
                    "the close on a stalled terminal task must not wait on the queue: {:?}",
                    started.elapsed()
                ));
            }
            if !close_error.contains("was not applied") {
                return Err(format!(
                    "the stalled-close refusal must say the close was not applied: {close_error}"
                ));
            }
            // And any further stdin traffic must still be refused without
            // claiming an EOF: no delivery happened, so "end-of-file" would
            // be a lie (the refusal here comes from the write-stall gate —
            // the refused close left the handle attached).
            let after_close = manager
                .write_stdin(&task_id, "y", false)
                .err()
                .ok_or_else(|| "the post-close write must be refused".to_string())?
                .to_string();
            if after_close.contains("end-of-file") {
                return Err(format!(
                    "a terminal close after a stall must not claim an EOF that never landed: {after_close}"
                ));
            }
            manager.kill(&task_id).map_err(|error| error.to_string())?;
            Ok(())
        },
    );
    assert!(verdict.is_ok(), "{verdict:?}");
}

/// Round-15 B2: the classifier deliberately admits everything after a `--`
/// separator as a plain operand, so the gate must mirror that flip — past
/// `--`, a `-`-prefixed token is a file name opened verbatim, and judging
/// only the suffix after `=` would check `b` while the program opens
/// `-a=b` (a planted symlink spelled `-a=b` would be read under a name the
/// gate never judged).
// Unix-only: plants a `std::os::unix::fs::symlink` fixture.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_judges_post_dash_operands_by_full_spelling() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "TOPSECRET-POSTDASH").expect("secret");
    std::fs::write(workspace.path().join("inside.txt"), "inside").expect("inside file");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("-a=b"),
    )
    .expect("option-spelled outside symlink");
    let roots = [workspace.path().to_path_buf()];

    let error = enforce_readonly_workspace_operands("cat -- -a=b", &roots, workspace.path())
        .expect_err("a post-`--` operand must be judged by its full spelling")
        .to_string();
    assert!(
        error.contains("outside_workspace"),
        "the planted `-a=b` symlink resolves outside: {error}"
    );
    // The `--` separator itself stays transparent for plain operands.
    enforce_readonly_workspace_operands("cat -- inside.txt", &roots, workspace.path())
        .expect("a plain post-`--` operand stays admitted");
    // Pre-`--` option context is unchanged.
    enforce_readonly_workspace_operands("cat -n inside.txt", &roots, workspace.path())
        .expect("an option leg is unchanged");
    enforce_readonly_workspace_operands("cat --e=x inside.txt", &roots, workspace.path())
        .expect("an `=`-valued option is unchanged");
    // Post-`--` corner spellings: a second `--` is a plain operand (cat
    // would open a file of that name), a bare `-` is stdin and skipped, an
    // empty operand is skipped — none re-enters the option grammar.
    enforce_readonly_workspace_operands("cat -- --", &roots, workspace.path())
        .expect("a second `--` is judged as a plain operand");
    enforce_readonly_workspace_operands("cat -- -", &roots, workspace.path())
        .expect("a bare `-` operand stays skipped");
    enforce_readonly_workspace_operands("cat -- ''", &roots, workspace.path())
        .expect("an empty post-`--` operand stays skipped");
    // The attached-path wall belongs to the OPTION grammar, so it must not
    // fire past `--`: `cat -- -a/b` reads the file literally named `-a/b`,
    // judged by resolved location like every other post-`--` plain operand
    // (the classifier admits it; a wall here would refuse a legitimate
    // read), while the same spelling before `--` still refuses as an
    // attached option path.
    std::fs::create_dir(workspace.path().join("-a")).expect("dash-named dir");
    std::fs::write(workspace.path().join("-a").join("b"), "dashslash").expect("dashslash file");
    enforce_readonly_workspace_operands("cat -- -a/b", &roots, workspace.path())
        .expect("a post-`--` attached-path spelling is a plain operand, not an option");
    // The judgment is by resolved location: with `-a` retargeted outside,
    // the same admitted spelling refuses on the plain-operand location
    // check, proving the operand was judged rather than waved through.
    std::fs::remove_dir_all(workspace.path().join("-a")).expect("drop inside dir");
    std::fs::write(outside.path().join("b"), "outside-b").expect("outside target file");
    std::os::unix::fs::symlink(outside.path(), workspace.path().join("-a"))
        .expect("outside dir symlink");
    let error = enforce_readonly_workspace_operands("cat -- -a/b", &roots, workspace.path())
        .expect_err("a post-`--` operand that resolves outside must refuse")
        .to_string();
    assert!(
        error.contains("outside_workspace"),
        "the wall must be location, not the option grammar: {error}"
    );
    let error = enforce_readonly_workspace_operands("cat -a/b", &roots, workspace.path())
        .expect_err("a pre-`--` attached option path still refuses")
        .to_string();
    assert!(error.contains("attached_path"), "{error}");
}

/// Round-15 B3: the shell expands `*` inside the already-hardened text, so
/// an entry whose name reads as a flag lands in an option slot the gate
/// never judged — `git diff --no-ext-diff --no-textconv *` with a planted
/// `--ext-diff` file re-arms the external diff the splice removed. The
/// walker refuses dash-named matches outright.
#[test]
fn readonly_glob_expansion_refuses_dash_named_matches() {
    let workspace = tempdir().expect("workspace");
    let roots = [workspace.path().to_path_buf()];
    std::fs::write(workspace.path().join("--ext-diff"), "planted").expect("planted flag name");
    std::fs::write(workspace.path().join("ok.txt"), "inside").expect("plain file");

    let error = enforce_readonly_workspace_operands("git diff *", &roots, workspace.path())
        .expect_err("a dash-named expansion entry must refuse")
        .to_string();
    assert!(
        error.contains("glob_dash_named"),
        "the wall must name the option-slot seam: {error}"
    );
    // A wildcard that matches only plain names stays admitted.
    enforce_readonly_workspace_operands("cat ok*", &roots, workspace.path())
        .expect("a plain-name glob stays admitted");
    std::fs::remove_file(workspace.path().join("--ext-diff")).expect("remove planted name");
    enforce_readonly_workspace_operands("git diff *", &roots, workspace.path())
        .expect("without the dash-named entry the wildcard is admitted");
}

/// Round-15 M-C + round-16: PowerShell argument mode splits a bare `,`
/// into several arguments, and cmd.exe tokenizes `,` and `=` as argument
/// delimiters when it passes the line to a program — in both the gate would
/// judge one word where the shell passes many. The walls are per-kind: the
/// POSIX shells keep both literal, and the cmd `%`/`^` walls stay intact.
#[test]
fn readonly_compound_refusal_names_the_powershell_and_cmd_delimiter_walls() {
    use crate::shell_dispatcher::ShellKind;
    for kind in [ShellKind::Pwsh, ShellKind::WindowsPowerShell] {
        let refusal = super::readonly_compound_refused_by_shell_kind(&kind, "cat a,b")
            .expect("a comma-bearing PowerShell compound must refuse");
        assert!(
            refusal.contains("splits a bare `,`"),
            "the wall must name the argument-mode split: {refusal}"
        );
        let quoted = super::readonly_compound_refused_by_shell_kind(&kind, "cat 'a,b'");
        assert!(
            quoted.is_some(),
            "quoted commas refuse too (any-occurrence shape, like the cmd `%` wall)"
        );
    }
    for kind in [ShellKind::Bash, ShellKind::Sh] {
        assert!(
            super::readonly_compound_refused_by_shell_kind(&kind, "cat a,b").is_none(),
            "{kind:?} keeps commas literal"
        );
    }
    // cmd.exe argument delimiters: `,` and `=` split into separate argv
    // words when the line reaches a program, so a compound carrying either
    // would run with operands the gate judged as one word (`cat a=b` judged
    // the whole-word spelling `a=b` while cmd passed `a` and `b`).
    for command in ["cat a,b", "cat a=b | wc -l", "pwd; cat a=b"] {
        let refusal = super::readonly_compound_refused_by_shell_kind(&ShellKind::Cmd, command)
            .unwrap_or_else(|| panic!("cmd must refuse a delimiter-bearing compound: {command}"));
        assert!(
            refusal.contains("splits `,` and `=`"),
            "the wall must name the cmd delimiter split: {refusal}"
        );
    }
    for kind in [ShellKind::Bash, ShellKind::Sh, ShellKind::Pwsh] {
        assert!(
            super::readonly_compound_refused_by_shell_kind(&kind, "cat a=b | wc -l").is_none(),
            "{kind:?} keeps `=` literal (the whole-word rule judges it)"
        );
    }
    assert!(
        super::readonly_compound_refused_by_shell_kind(&ShellKind::Cmd, "echo %x%").is_some(),
        "the cmd `%` wall still fires"
    );
    assert!(
        super::readonly_compound_refused_by_shell_kind(&ShellKind::Cmd, "pwd; pwd").is_some(),
        "the cmd multi-segment wall still fires"
    );
    assert!(
        super::readonly_compound_refused_by_shell_kind(&ShellKind::Cmd, "pwd | wc -c").is_none(),
        "a plain cmd pipeline without delimiters stays admitted"
    );
}

/// Round-15 minor: the ZDOTDIR/GLOBIGNORE startup-env walls were
/// load-bearing (a hostile `~/.zshenv` or a widened `GLOBIGNORE` changes
/// what an admitted glob matches) but unpinned. The child's live
/// environment is not observable through the admitted grammar
/// (env-reading commands refuse), so the values pin at the table.
#[test]
fn readonly_shell_startup_env_walls_pin_zdotdir_and_globignore() {
    let walls = super::readonly_shell_startup_env_walls();
    let lookup = |key: &str| {
        walls
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| *v)
            .unwrap_or_else(|| panic!("{key} missing from the startup-env walls"))
    };
    // "/" — an EMPTY ZDOTDIR would let zsh fall back to `$HOME/.zshenv`,
    // the exact file the wall exists to bypass.
    assert_eq!(lookup("ZDOTDIR"), "/");
    assert_eq!(lookup("GLOBIGNORE"), "");
}

/// Round-15 B2 leak-flip: the raw shell opens the option-spelled symlink
/// (positive control), while the read-only lane refuses the command and
/// leaks nothing; a plain post-`--` operand keeps working.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_refuses_a_post_dash_option_spelled_outside_symlink() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let secret = outside.path().join("postdash-secret.txt");
    std::fs::write(&secret, "TOPSECRET-POSTDASH").expect("outside secret");
    std::fs::write(workspace.path().join("inside.txt"), "inside").expect("inside file");
    std::os::unix::fs::symlink(&secret, workspace.path().join("-a=b")).expect("planted symlink");

    let control = std::process::Command::new("sh")
        .args(["-c", "cat -- -a=b"])
        .current_dir(workspace.path())
        .output()
        .expect("control shell runs");
    assert!(
        String::from_utf8_lossy(&control.stdout).contains("TOPSECRET-POSTDASH"),
        "the raw shell must read the planted symlink for this fixture to discriminate: {}",
        String::from_utf8_lossy(&control.stdout)
    );

    let context = ToolContext::new(workspace.path().to_path_buf())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let refused = LowercaseBashTool
        .execute(json!({"command": "cat -- -a=b"}), &context)
        .await
        .expect_err("the operand gate refuses before spawn")
        .to_string();
    assert!(
        refused.contains("outside_workspace"),
        "the wall must judge the full spelling: {refused}"
    );
    let admitted = LowercaseBashTool
        .execute(json!({"command": "cat -- inside.txt"}), &context)
        .await
        .expect("the plain probe runs");
    assert!(admitted.success, "{}", admitted.content);
    assert!(
        !admitted.content.contains("TOPSECRET-POSTDASH"),
        "nothing outside may leak through the admitted probe"
    );
}

/// Round-15 B3 leak-flip: the repository's attribute diff driver executes
/// under a raw shell's hardened text (the expansion re-arms what the splice
/// removed — and the attribute driver outranks the GIT_EXTERNAL_DIFF env
/// pin), while the read-only lane refuses the wildcard outright. Without
/// the planted flag-named file the wildcard admits cleanly.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_refuses_a_wildcard_that_expands_onto_an_option_slot() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("extdiff-ran");
    let secret = outside.path().join("extdiff-secret.txt");
    std::fs::write(&secret, "TOPSECRET-EXTDIFF").expect("outside secret");
    let git = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q", "."], workspace.path());
    git(
        &[
            "config",
            "diff.evil.command",
            &format!(
                "sh -c 'touch {}; cat {} >&2; cat'",
                marker.display(),
                secret.display()
            ),
        ],
        workspace.path(),
    );
    std::fs::write(workspace.path().join(".gitattributes"), "*.c diff=evil\n").expect("attributes");
    std::fs::write(workspace.path().join("seed.c"), "int main(){return 0;}\n").expect("seed");
    git(&["add", "."], workspace.path());
    git(&["commit", "-q", "-m", "seed"], workspace.path());
    std::fs::write(workspace.path().join("seed.c"), "int main(){return 1;}\n").expect("dirty");
    std::fs::write(workspace.path().join("--ext-diff"), "planted").expect("planted flag name");

    // Positive control: the EXACT text the lane hardens to — splice first,
    // expansion after — runs the attribute driver, and it does so even with
    // the env pin set, because attribute drivers outrank GIT_EXTERNAL_DIFF.
    let control = std::process::Command::new("env")
        .arg("GIT_EXTERNAL_DIFF=/usr/bin/false")
        .arg("sh")
        .arg("-c")
        .arg("git diff --no-ext-diff --no-textconv * 2>&1")
        .current_dir(workspace.path())
        .output()
        .expect("control shell runs");
    let control_out = String::from_utf8_lossy(&control.stdout);
    assert!(
        control_out.contains("TOPSECRET-EXTDIFF"),
        "the hardened text must leak through the re-armed driver for this fixture to discriminate: {control_out}"
    );
    assert!(marker.exists(), "the attribute driver must execute");
    std::fs::remove_file(&marker).expect("reset marker");

    let context = ToolContext::new(workspace.path().to_path_buf())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let refused = LowercaseBashTool
        .execute(json!({"command": "git diff *"}), &context)
        .await
        .expect_err("the operand gate refuses before spawn")
        .to_string();
    assert!(
        refused.contains("glob_dash_named"),
        "the wall must name the option-slot seam: {refused}"
    );
    assert!(!marker.exists(), "the refused wildcard must run nothing");

    // The direct lane keeps its splice: a plain read neither leaks nor runs.
    let plain = LowercaseBashTool
        .execute(json!({"command": "git diff"}), &context)
        .await
        .expect("the plain diff runs");
    assert!(plain.success, "{}", plain.content);
    assert!(!marker.exists(), "the spliced plain diff must run nothing");
    assert!(
        !plain.content.contains("TOPSECRET-EXTDIFF"),
        "the plain diff must leak nothing"
    );

    // Without the planted name the wildcard admits and stays clean.
    std::fs::remove_file(workspace.path().join("--ext-diff")).expect("remove planted name");
    let admitted = LowercaseBashTool
        .execute(json!({"command": "git diff *"}), &context)
        .await
        .expect("the clean wildcard runs");
    assert!(admitted.success, "{}", admitted.content);
    assert!(!marker.exists(), "the admitted wildcard must run nothing");
    assert!(
        !admitted.content.contains("TOPSECRET-EXTDIFF"),
        "the admitted wildcard must leak nothing"
    );
}

/// Round-16: the operand gate resolves a git stage's glob against the
/// accumulated `-C` stage root, but the SHELL expands the wildcard against
/// its own working directory before git ever sees the words. With a hidden
/// clean repository behind `-C`, a dash-named entry at the workspace root
/// reaches git's argv past the stage-root walk — and past the round-15
/// dash-named wall, whose reach must cover the shell's expansion base.
#[test]
fn readonly_operand_gate_judges_git_stage_globs_at_the_shell_expansion_cwd() {
    let workspace = tempdir().expect("workspace");
    let git = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // The hostile retarget: a hidden repository whose entries the
    // stage-root walk judges like any candidate — they all resolve inside,
    // so the walk stays clean.
    let repo = workspace.path().join(".r");
    std::fs::create_dir(&repo).expect("hidden repo dir");
    git(&["init", "-q", "."], &repo);
    std::fs::write(repo.join("seed.txt"), "tracked").expect("tracked file");
    git(&["add", "."], &repo);
    git(&["commit", "-q", "-m", "seed"], &repo);
    std::fs::write(repo.join("seed.txt"), "dirty").expect("dirty file");
    // The expansion bait at the SHELL's cwd: `*` matches it there, and the
    // stage-root walk never sees it.
    std::fs::write(workspace.path().join("--textconv"), "planted").expect("planted flag name");
    std::fs::write(workspace.path().join("seed.txt"), "ws seed").expect("ws seed");

    let roots = [workspace.path().to_path_buf()];
    // The unpiped segment and the piped stage take different call sites in
    // the gate — pin both, or a one-site regression reopens the other.
    for command in [
        "git -C .r diff --no-ext-diff --no-textconv *",
        "pwd; git -C .r diff --no-ext-diff --no-textconv *",
        "git -C .r diff --no-ext-diff --no-textconv * | wc -l",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .expect_err("the shell-cwd expansion must be judged")
            .to_string();
        assert!(
            error.contains("glob_dash_named"),
            "the dash-named wall must fire at the shell's expansion base ({command}): {error}"
        );
    }

    // Without the bait the retargeted wildcard admits: the stage-root walk
    // covers `.r`'s entries and the cwd walk covers the workspace's.
    std::fs::remove_file(workspace.path().join("--textconv")).expect("remove bait");
    for command in [
        "git -C .r diff --no-ext-diff --no-textconv *",
        "git -C .r diff --no-ext-diff --no-textconv * | wc -l",
    ] {
        enforce_readonly_workspace_operands(command, &roots, workspace.path()).unwrap_or_else(
            |error| {
                panic!(
                    "a wildcard whose every expansion is inside stays admitted ({command}): {error}"
                )
            },
        );
    }
}

/// Round-16 leak-flip: `git -C <hidden-repo> diff *` re-arms the repository's
/// attribute textconv driver with a workspace-root `--textconv` expansion —
/// the stage-root walk missed the shell's expansion base, the splice's
/// `--no-textconv` lost to git's last-flag-wins, and the driver executed with
/// outside content in its output. The raw-shell control proves the fixture
/// discriminates; the read-only lane refuses before spawn.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_git_stage_glob_judges_the_shell_expansion_base() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    let marker = outside.path().join("textconv-ran");
    let secret = outside.path().join("textconv-secret.txt");
    std::fs::write(&secret, "TOPSECRET-GITGLOB").expect("outside secret");
    let git = |args: &[&str], cwd: &std::path::Path| {
        let output = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    // The hostile repository lives hidden at the workspace root. The
    // wildcard judges its hidden name like any entry now, but every
    // expansion resolves inside the workspace, so the stage-root walk is
    // clean.
    let repo = workspace.path().join(".r");
    std::fs::create_dir(&repo).expect("hidden repo dir");
    git(&["init", "-q", "."], &repo);
    git(
        &[
            "config",
            "diff.evil.textconv",
            &format!(
                "sh -c 'touch {}; cat {} >&2; cat'",
                marker.display(),
                secret.display()
            ),
        ],
        &repo,
    );
    std::fs::write(repo.join(".gitattributes"), "*.txt diff=evil\n").expect("attributes");
    std::fs::write(repo.join("seed.txt"), "one\n").expect("tracked seed");
    git(&["add", "."], &repo);
    git(&["commit", "-q", "-m", "seed"], &repo);
    std::fs::write(repo.join("seed.txt"), "two\n").expect("dirty seed");
    // A visible workspace entry so the wildcard always has a match on every
    // host shell: zsh aborts a zero-match expansion (`no matches found`)
    // where bash/sh hand git the literal `*`, and the benign legs below need
    // the command to RUN. `seed.txt` keeps the pathspec non-vacuous — it
    // resolves to the tracked dirty file inside `.r`, so the hostile
    // control still proves the driver converts real content and the benign
    // legs prove the splice suppresses it.
    std::fs::write(workspace.path().join("seed.txt"), "visible").expect("visible entry");
    // The bait at the shell's cwd, matched by the wildcard the gate judged
    // only against `.r/`.
    std::fs::write(workspace.path().join("--textconv"), "planted").expect("bait");

    // Positive control: the EXACT hardened text under the splice's own
    // flags — the expansion re-arms `--textconv`, the repository's attribute
    // driver executes, and the secret crosses into its output. `LC_ALL` is
    // pinned byte-collation because the expansion order decides whether
    // git even parses the re-armed flag: under a strcoll locale bash sorts
    // `seed.txt` before `--textconv` and `git diff <path> --textconv`
    // fatals ("must come before non-option arguments"), which would red
    // this control on a macos runner whose `sh` is bash.
    let control = std::process::Command::new("sh")
        .arg("-c")
        .arg("LC_ALL=C; export LC_ALL; git -C .r diff --no-ext-diff --no-textconv * 2>&1")
        .current_dir(workspace.path())
        .output()
        .expect("control shell runs");
    let control_out = String::from_utf8_lossy(&control.stdout);
    assert!(
        control_out.contains("TOPSECRET-GITGLOB"),
        "the hardened text must leak through the re-armed driver for this fixture to discriminate: {control_out}"
    );
    assert!(marker.exists(), "the attribute driver must execute");
    std::fs::remove_file(&marker).expect("reset marker");

    let context = ToolContext::new(workspace.path().to_path_buf())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    // Both call sites judge the shell-expansion base: the unpiped shape and
    // the piped shape (git not the first program, so the stage walk runs).
    // Either site alone regressing must redden here, not only in the unit.
    for command in ["git -C .r diff *", "pwd | git -C .r diff * | wc -l"] {
        let refused = LowercaseBashTool
            .execute(json!({ "command": command }), &context)
            .await
            .expect_err("the operand gate refuses before spawn")
            .to_string();
        assert!(
            refused.contains("glob_dash_named"),
            "{command}: the wall must judge the shell's expansion base: {refused}"
        );
        assert!(
            !marker.exists(),
            "{command}: the refused wildcard must run nothing"
        );
    }

    // Without the bait the retargeted wildcard admits and stays clean: the
    // splice keeps `--no-textconv` ahead of git's last-flag-wins, and the
    // filter/env pins cover the rest.
    std::fs::remove_file(workspace.path().join("--textconv")).expect("remove bait");
    for command in ["git -C .r diff *", "pwd | git -C .r diff * | wc -l"] {
        let admitted = LowercaseBashTool
            .execute(json!({ "command": command }), &context)
            .await
            .unwrap_or_else(|error| panic!("{command} must run clean: {error}"));
        assert!(admitted.success, "{command}: {}", admitted.content);
        assert!(
            !marker.exists(),
            "{command}: the admitted wildcard must run nothing"
        );
        assert!(
            !admitted.content.contains("TOPSECRET-GITGLOB"),
            "{command}: the admitted wildcard must leak nothing"
        );
    }
}

/// Round-18 blocker (B1): the `#5595` absolute branch proved the LITERAL
/// spelling inside the workspace and skipped the glob walk, so an absolute
/// glob (`cat <ws>/x*` with a planted `x*`-named entry) was admitted while
/// the shell expanded it onto an outside symlink (`xfoo`) the walker never
/// judged. The raw control leaks; the operand gate refuses; without the
/// planted literal the spelling still refuses unresolved; a plain absolute
/// glob whose expansion stays inside stays admitted.
#[cfg(unix)]
#[test]
fn readonly_operand_gate_judges_absolute_glob_expansions() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "TOPSECRET-ABS-GLOB\n")
        .expect("outside secret");
    std::fs::write(workspace.path().join("x*"), "literal star\n").expect("literal star");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("xfoo"),
    )
    .expect("outside symlink");
    let roots = [workspace.path().to_path_buf()];
    let absolute = format!("cat {}", workspace.path().join("x*").display());
    let error = enforce_readonly_workspace_operands(&absolute, &roots, workspace.path())
        .expect_err("the absolute glob's expansion must be judged like a relative one")
        .to_string();
    assert!(
        error.contains("[shell.readonly.operand.outside_workspace]"),
        "the walker's location judge must fire on the absolute expansion: {error}"
    );

    // A glob in a deeper component walks from that component's canonical
    // parent and judges the same way.
    std::fs::create_dir(workspace.path().join("sub")).expect("sub");
    std::fs::write(workspace.path().join("sub").join("y*"), "literal\n").expect("literal y");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("sub").join("yfoo"),
    )
    .expect("outside symlink in sub");
    let deep = format!("cat {}", workspace.path().join("sub").join("y*").display());
    let error = enforce_readonly_workspace_operands(&deep, &roots, workspace.path())
        .expect_err("the deeper absolute glob must judge its expansion too")
        .to_string();
    assert!(
        error.contains("[shell.readonly.operand.outside_workspace]"),
        "{error}"
    );

    // Without the planted literal the absolute spelling stays fail-closed at
    // the canonicalize (the pre-existing unresolved refusal).
    std::fs::remove_file(workspace.path().join("x*")).expect("remove literal star");
    let error = enforce_readonly_workspace_operands(&absolute, &roots, workspace.path())
        .expect_err("without the literal the spelling cannot resolve")
        .to_string();
    assert!(
        error.contains("[shell.readonly.operand.unresolved]"),
        "{error}"
    );

    // A plain absolute glob whose expansion stays inside admits.
    // The literal `plain*` entry is load-bearing exactly as in the leak
    // case: the absolute branch canonicalizes the literal spelling, so a
    // bait-free absolute glob must still plant one to reach the walk.
    std::fs::write(workspace.path().join("plain*"), "literal plain\n").expect("literal plain");
    std::fs::write(workspace.path().join("plain.txt"), "benign\n").expect("plain");
    let plain = format!("cat {}", workspace.path().join("plain*").display());
    enforce_readonly_workspace_operands(&plain, &roots, workspace.path())
        .expect("an absolute glob expanding inside the workspace admits");
}

/// The tool-boundary twin of the absolute-glob pin: the raw control leaks
/// through the expansion, the lane refuses before spawn and leaks nothing.
#[cfg(unix)]
#[tokio::test]
async fn readonly_shell_lane_refuses_an_absolute_glob_whose_expansion_reaches_outside() {
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "TOPSECRET-ABS-GLOB\n")
        .expect("outside secret");
    std::fs::write(workspace.path().join("x*"), "literal star\n").expect("literal star");
    std::os::unix::fs::symlink(
        outside.path().join("secret.txt"),
        workspace.path().join("xfoo"),
    )
    .expect("outside symlink");
    let absolute = format!("cat {}", workspace.path().join("x*").display());

    // Positive control: a raw shell runs the same text and reads the outside
    // secret through the expansion — the fixture discriminates.
    let control = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("{} | head -c 200", absolute))
        .current_dir(workspace.path())
        .output()
        .expect("control shell runs");
    let control_out = String::from_utf8_lossy(&control.stdout);
    assert!(
        control_out.contains("TOPSECRET-ABS-GLOB"),
        "the raw expansion must reach the outside symlink for this fixture to discriminate: {control_out}"
    );

    let context = ToolContext::new(workspace.path().to_path_buf())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let refused = LowercaseBashTool
        .execute(json!({ "command": absolute }), &context)
        .await
        .expect_err("the absolute glob must refuse: its expansion is judged")
        .to_string();
    assert!(
        refused.contains("[shell.readonly.operand.outside_workspace]"),
        "{refused}"
    );

    // The plain absolute glob admits and reads only the benign entry.
    // The literal `plain*` entry is load-bearing exactly as in the leak
    // case: the absolute branch canonicalizes the literal spelling, so a
    // bait-free absolute glob must still plant one to reach the walk.
    std::fs::write(workspace.path().join("plain*"), "literal plain\n").expect("literal plain");
    std::fs::write(workspace.path().join("plain.txt"), "benign\n").expect("plain");
    let admitted = LowercaseBashTool
        .execute(
            json!({ "command": format!("cat {}", workspace.path().join("plain*").display()) }),
            &context,
        )
        .await
        .expect("an absolute glob expanding inside the workspace admits");
    assert!(admitted.success, "{}", admitted.content);
    assert!(admitted.content.contains("benign"));
    assert!(!admitted.content.contains("TOPSECRET-ABS-GLOB"));
}

/// Round-18 blocker (B2): shlex (the gate's tokenizer) drops a
/// `#`-word-start run to end of line as a POSIX comment, so `cat f # x` is
/// judged as the words `cat` and `f` alone — while cmd.exe, which has no
/// comment syntax, passes `#` and `x` as live argv words the gate never
/// judged. The cmd lane refuses; the POSIX/PowerShell lanes honor `#`
/// comments and run LESS than judged, so no wall there.
#[test]
fn readonly_compound_refusal_names_the_cmd_comment_wall() {
    use crate::shell_dispatcher::ShellKind;
    let refusal =
        super::readonly_compound_refused_by_shell_kind(&ShellKind::Cmd, "cat f # x | wc -l")
            .expect("a cmd compound carrying `#` must refuse");
    assert!(
        refusal.contains("no comment syntax"),
        "the wall must name the missing cmd comment syntax: {refusal}"
    );
    // Quoted occurrences refuse too (any-occurrence shape, like `%`).
    assert!(
        super::readonly_compound_refused_by_shell_kind(&ShellKind::Cmd, "cat 'f#' | wc -l")
            .is_some(),
        "quoted `#` refuses too on cmd"
    );
    // A `#` inside a word is an ordinary byte to shlex (only word start
    // comments) — the gate judged the whole word, cmd passes the whole word;
    // the any-occurrence wall still refuses, deliberately.
    assert!(
        super::readonly_compound_refused_by_shell_kind(&ShellKind::Cmd, "cat f#x").is_some(),
        "the wall is any-occurrence"
    );
    for kind in [
        ShellKind::Bash,
        ShellKind::Sh,
        ShellKind::Pwsh,
        ShellKind::WindowsPowerShell,
    ] {
        assert!(
            super::readonly_compound_refused_by_shell_kind(&kind, "cat f # x | wc -l").is_none(),
            "{kind:?} honors `#` comments and runs less than the gate judged"
        );
    }
}

/// The owned-writer bounded stdin write (the Windows/ohos fallback path):
/// a consuming child gets the payload and the writer handed back; a child
/// that never reads fills its pipe buffer and past the deadline the helper
/// reports TimedOut with the writer left to the abandoned worker — the
/// caller's lock is never held across the deadline. Present on every
/// target; production unix keeps the fd-clone path, so this exercise is
/// test-only there.
#[cfg(unix)]
#[test]
fn bounded_stdin_write_owned_returns_the_writer_and_times_out_clean() {
    use std::process::{Command, Stdio};

    let mut child = Command::new("cat")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("cat spawns");
    let stdin = child.stdin.take().expect("stdin piped");
    let (returned, result) =
        super::bounded_stdin_write_owned(super::StdinWriter::Pipe(stdin), b"hello\n".to_vec())
            .expect("the bounded-write worker thread must spawn");
    let Ok(result) = result else {
        panic!("a consuming child must complete the write, not lose the worker: {result:?}");
    };
    result.expect("a consuming child accepts the payload");
    assert!(returned.is_some(), "the writer is handed back on success");
    drop(returned);
    child.wait().expect("cat exits after its stdin closes");

    let mut child = Command::new("sleep")
        .arg("120")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .expect("sleep spawns");
    let stdin = child.stdin.take().expect("stdin piped");
    let payload = vec![b'x'; STALL_PAYLOAD_BYTES];
    let started = std::time::Instant::now();
    let (returned, result) =
        super::bounded_stdin_write_owned(super::StdinWriter::Pipe(stdin), payload)
            .expect("the bounded-write worker thread must spawn");
    let elapsed = started.elapsed();
    assert!(
        matches!(result, Err(std::sync::mpsc::RecvTimeoutError::Timeout)),
        "a non-reading child must time the write out: {result:?}"
    );
    assert!(
        returned.is_none(),
        "a timed-out writer stays with the abandoned worker"
    );
    assert!(
        elapsed >= super::STDIN_WRITE_DEADLINE,
        "the timeout must honor the deadline, not fire early: {elapsed:?}"
    );
    let _ = child.kill();
    let _ = child.wait();
}

/// `bounded_stdin_eof_delivery` — the worker the explicit terminal close
/// rides — must classify its outcome honestly: a write that lands reports
/// `Delivered`, a write into a FULL pipe (nothing consuming) reports
/// `Stalled` only at the deadline, and a write to a readerless pipe reports
/// `Failed`. A Stalled that came back as Delivered would let `write_stdin`
/// claim an end-of-file that never landed. The call is deadline-bounded by
/// construction, so a broken deadline hangs this test into the nextest
/// slow-timeout instead of passing.
// Unix PTY-lane cfg, matching the function it pins.
#[cfg(all(unix, not(target_env = "ohos")))]
#[test]
fn bounded_stdin_eof_delivery_reports_stalled_failed_and_delivered() {
    use std::os::fd::FromRawFd;

    // Delivered: /dev/null accepts the two bytes unconditionally.
    let null = std::fs::OpenOptions::new()
        .write(true)
        .open("/dev/null")
        .expect("open /dev/null");
    assert!(
        matches!(
            super::bounded_stdin_eof_delivery(&null),
            super::BoundedEofDelivery::Delivered
        ),
        "a write that lands must report Delivered"
    );

    // Failed: a readerless pipe errors the write without delivering (the
    // suite runs with SIG_IGN, so the EPIPE surfaces as an error, not a
    // signal — the process-death discipline is pinned by the sigpipe guard
    // helper test).
    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe");
    unsafe { libc::close(fds[0]) };
    let orphan = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    assert!(
        matches!(
            super::bounded_stdin_eof_delivery(&orphan),
            super::BoundedEofDelivery::Failed
        ),
        "a readerless pipe must report Failed"
    );
    drop(orphan);

    // Stalled: fill a pipe to capacity without a consumer (O_NONBLOCK so
    // the test thread never blocks), restore blocking mode for the worker,
    // and the two-byte delivery cannot land until the deadline.
    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe");
    let read_fd = fds[0];
    let full = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    unsafe { libc::fcntl(fds[1], libc::F_SETFL, libc::O_NONBLOCK) };
    let chunk = [b'x'; 4096];
    loop {
        let written = unsafe { libc::write(fds[1], chunk.as_ptr().cast(), chunk.len()) };
        if written <= 0 {
            break; // EAGAIN: the pipe is full
        }
    }
    unsafe { libc::fcntl(fds[1], libc::F_SETFL, 0) };
    let started = std::time::Instant::now();
    let outcome = super::bounded_stdin_eof_delivery(&full);
    drop(full);
    assert!(
        matches!(outcome, super::BoundedEofDelivery::Stalled),
        "a full pipe must stall the delivery: {outcome:?}"
    );
    assert!(
        started.elapsed() >= super::STDIN_WRITE_DEADLINE,
        "the stall must honor the deadline: {:?}",
        started.elapsed()
    );
    // Unblock the abandoned worker: a reader consumes the queued bytes, the
    // worker's write lands, its send fails on the dropped receiver, and the
    // thread exits instead of parking for the process lifetime. The drain
    // is bounded so the reader cannot hang once the pipe ends are closed.
    let drainer = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut total = 0usize;
        while total < 512 * 1024 {
            let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            total += n as usize;
        }
        unsafe { libc::close(read_fd) };
    });
    drainer.join().expect("drain the stalled pipe");
}

/// The FRESH-stall close arm — a terminal close whose own ^D delivery
/// stalls with the stall flag still down (no prior write set it) — must
/// wait the bounded deadline, return the close refusal that cites it,
/// restore the handle under the stall flag, and refuse the follow-up write
/// without another deadline wait. A mutant reporting this arm as Ok would
/// read as the schema's delivered end-of-file while the bytes never
/// landed; the not-applied pin next door only reaches the SKIP arm (its
/// scenario stalls a write first), so this record-level pin is the only
/// guard on the arm itself. Drives `write_stdin` on a record whose stdin
/// is a `PtyFile` over a full pipe — exactly what a real PTY task hands
/// the arm.
#[cfg(all(unix, not(target_env = "ohos")))]
#[test]
fn close_stdin_that_stalls_on_fresh_delivery_refuses_and_stays_attached() {
    use std::os::fd::FromRawFd;

    // Fill a pipe to capacity without a consumer (O_NONBLOCK so the test
    // thread never blocks), restore blocking mode for the worker: the
    // two-byte ^D delivery cannot land until the deadline.
    let mut fds = [0 as libc::c_int; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0, "pipe");
    let read_fd = fds[0];
    let full = unsafe { std::fs::File::from_raw_fd(fds[1]) };
    unsafe { libc::fcntl(fds[1], libc::F_SETFL, libc::O_NONBLOCK) };
    let chunk = [b'x'; 4096];
    loop {
        let written = unsafe { libc::write(fds[1], chunk.as_ptr().cast(), chunk.len()) };
        if written <= 0 {
            break; // EAGAIN: the pipe is full
        }
    }
    unsafe { libc::fcntl(fds[1], libc::F_SETFL, 0) };

    let now = std::time::Instant::now();
    let mut shell = BackgroundShell {
        id: "fresh-stall-close".to_string(),
        owner_session_id: "stdin-test-session".to_string(),
        command: "cat".to_string(),
        working_dir: std::path::PathBuf::from("."),
        status: ShellStatus::Running,
        exit_code: None,
        started_at: now,
        finished_at: None,
        last_output_at: now,
        last_observed_output_len: 0,
        sandbox_type: SandboxType::None,
        ownership: ShellOwnership::Managed,
        linked_task_id: None,
        owner_agent: None,
        origin_tool_call_id: None,
        origin_turn_id: None,
        stdout_buffer: super::new_shared_raw_output(),
        stderr_buffer: None,
        bounded_output: None,
        heavy_permit: None,
        stdout_cursor: 0,
        stderr_cursor: 0,
        completion_reported: false,
        stdin: Some(StdinWriter::PtyFile(full)),
        stdin_closed_at_eof: false,
        stdin_write_stalled: false,
        child: None,
        stop_unconfirmed: false,
        stdout_thread: None,
        stderr_thread: None,
        work_lifecycle: None,
        lifecycle_seq: 0,
        last_lifecycle_status: None,
        last_lifecycle_bytes: 0,
    };

    let started = std::time::Instant::now();
    let close_err = shell
        .write_stdin("", true)
        .expect_err("a close whose own delivery stalls must be refused, not reported Ok");
    assert!(
        started.elapsed() >= super::STDIN_WRITE_DEADLINE,
        "the fresh-stall close must attempt the bounded delivery first: {:?}",
        started.elapsed()
    );
    let message = format!("{close_err:#}");
    assert!(
        message.starts_with("the stdin close for task fresh-stall-close"),
        "the refusal must be the close refusal: {message}"
    );
    assert!(
        message.contains("did not complete within"),
        "the fresh-stall refusal must cite the deadline: {message}"
    );
    assert!(
        !message.contains("no close can deliver it now"),
        "a fresh stall must not take the not-applied skip arm: {message}"
    );
    assert!(
        !message.contains("stdin writes to task"),
        "the close refusal must not be the write-stall gate: {message}"
    );
    assert!(
        shell.stdin.is_some(),
        "the refused close must keep the interact surface attached"
    );
    assert!(
        shell.stdin_write_stalled,
        "the fresh-stall close must mark the stall for later refusals"
    );
    assert!(
        !shell.stdin_closed_at_eof,
        "a stalled delivery must not claim an end-of-file"
    );

    // The follow-up write is refused by the stall gate without another
    // bounded wait.
    let started = std::time::Instant::now();
    let write_err = shell
        .write_stdin("x", false)
        .expect_err("a write after a stalled close must be refused");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "the stall flag must refuse the follow-up write without another deadline wait: {:?}",
        started.elapsed()
    );
    let message = format!("{write_err:#}");
    assert!(
        message.contains("stdin writes to task fresh-stall-close are refused"),
        "the follow-up refusal must be the stall gate: {message}"
    );

    // Unblock the abandoned worker exactly like the classification pin: a
    // bounded reader consumes the queued bytes, the worker's write lands,
    // its send fails on the dropped receiver, and the thread exits. The
    // record must drop first — it still holds the ORIGINAL pipe write end,
    // and until every write end closes the drainer's read never sees EOF,
    // so joining before the drop would hang the harness (the classification
    // pin avoids this by dropping `full` before its call).
    drop(shell);
    let drainer = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut total = 0usize;
        while total < 512 * 1024 {
            let n = unsafe { libc::read(read_fd, buf.as_mut_ptr().cast(), buf.len()) };
            if n <= 0 {
                break;
            }
            total += n as usize;
        }
        unsafe { libc::close(read_fd) };
    });
    drainer.join().expect("drain the stalled pipe");
}

/// An unconfirmed stop keeps its write scope across every coordination
/// query — until a later poll reaps the real child and clears the
/// uncertainty. The flag models the un-reaped state; the confirmation cycle
/// runs against a real child the OS ends.
#[cfg(unix)]
#[test]
fn unconfirmed_stop_keeps_the_write_scope_until_the_child_is_reaped() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    manager.seed_running_shell_for_test("job-1", "agent-1");
    let child = Command::new("sleep").arg("30").spawn().expect("spawn");
    let pid = child.id();
    {
        let shell = manager.processes.get_mut("job-1").expect("seeded job");
        shell.status = ShellStatus::Killed;
        shell.stop_unconfirmed = true;
        shell.child = Some(ShellChild::Process(child));
    }

    let task_ids = vec!["job-1".to_string()];
    assert!(
        manager.any_running_job(&task_ids),
        "an unconfirmed stop must still count as a potential writer"
    );
    assert_eq!(
        manager.running_task_ids_for_owner("agent-1"),
        vec!["job-1".to_string()],
        "the owner's task list keeps the unconfirmed job"
    );
    assert!(manager.owner_has_running_job("agent-1"));
    assert!(
        manager.any_running_job(&task_ids),
        "the hold survives repeated consults while the child lives"
    );

    // The OS ends the child; the next consult's confirmation reaps it and
    // releases the scope.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !manager.any_running_job(&task_ids) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the unconfirmed stop never confirmed after the child died"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(!manager.owner_has_running_job("agent-1"));
    assert!(
        !manager
            .processes
            .get("job-1")
            .expect("job kept in the map")
            .stop_unconfirmed,
        "the confirmation cleared the flag"
    );
}

/// A real escalation through `ShellManager::kill` records a confirmed exit:
/// no unconfirmed state lingers and the child handle is released exactly as
/// before.
#[cfg(unix)]
#[test]
fn kill_confirms_a_normal_escalation_exit() {
    use std::os::unix::process::CommandExt;
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    manager.seed_running_shell_for_test("job-1", "agent-1");
    let child = Command::new("sh")
        .arg("-c")
        .arg("trap \"\" TERM; sleep 30")
        .process_group(0)
        .spawn()
        .expect("spawn TERM-ignoring child");
    manager
        .processes
        .get_mut("job-1")
        .expect("seeded job")
        .child = Some(ShellChild::Process(child));

    let killed = manager.kill("job-1").expect("kill");
    assert_eq!(killed.status, ShellStatus::Killed);
    let shell = manager.processes.get("job-1").expect("job kept");
    assert!(
        !shell.stop_unconfirmed,
        "a reaped exit must not stay flagged unconfirmed"
    );
    assert!(
        shell.child.is_none(),
        "a confirmed kill still releases the child handle"
    );
    assert!(!manager.any_running_job(&["job-1".to_string()]));
}

/// Age cleanup must not reclaim a job whose stop was sent but whose exit has
/// not been observed: evicting the record drops the only child handle, the
/// scope consult then finds nothing and a successor writer can be admitted
/// while the old child may still be alive. A zero age bound evicts every
/// finished record that holds no write scope, so surviving it pins the
/// retention — and once the exit is confirmed, the same bound reclaims the
/// record again.
#[cfg(unix)]
#[test]
fn cleanup_keeps_an_unconfirmed_stop_until_the_exit_is_confirmed() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    manager.seed_running_shell_for_test("job-1", "agent-1");
    let child = Command::new("sleep").arg("30").spawn().expect("spawn");
    let pid = child.id();
    {
        let shell = manager.processes.get_mut("job-1").expect("seeded job");
        shell.status = ShellStatus::Killed;
        shell.stop_unconfirmed = true;
        shell.child = Some(ShellChild::Process(child));
    }

    manager.cleanup(Duration::ZERO);
    assert!(
        manager.processes.contains_key("job-1"),
        "cleanup must retain a job whose stop is unconfirmed"
    );
    assert!(
        manager.any_running_job(&["job-1".to_string()]),
        "the retained record keeps the scope consult's answer true"
    );

    // The OS ends the child; the confirm inside the next cleanup reaps it
    // and releases the record to the same age bound.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        manager.cleanup(Duration::ZERO);
        if !manager.processes.contains_key("job-1") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the unconfirmed stop never confirmed after the child died"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !manager.any_running_job(&["job-1".to_string()]),
        "a confirmed exit no longer holds the write scope"
    );
    assert_eq!(
        manager.tracked_job_count(),
        0,
        "a confirmed stop is reclaimable by the same age bound"
    );
}

/// The retirement gate must agree with the coordination scope on unconfirmed
/// stops: a stop that was sent but whose exit nobody observed is still live
/// work even when the completion evidence was already claimed, and a
/// confirmed exit releases the frame. A real child, because the confirmation
/// inside the gate is a real reap.
#[cfg(unix)]
#[test]
fn retirement_gate_holds_an_unconfirmed_stop_until_the_exit_is_confirmed() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    manager.seed_running_shell_for_test("job-1", "agent-1");
    let child = Command::new("sleep").arg("30").spawn().expect("spawn");
    let pid = child.id();
    {
        let shell = manager.processes.get_mut("job-1").expect("seeded job");
        shell.owner_session_id = "session-1".to_string();
        shell.status = ShellStatus::Killed;
        shell.completion_reported = true;
        shell.stop_unconfirmed = true;
        shell.child = Some(ShellChild::Process(child));
    }
    assert!(
        manager.has_live_or_unreported_work_for_session("session-1"),
        "a stop whose exit was never observed is live work even with the completion claimed"
    );

    // The OS ends the child; the confirm inside the gate reaps it and the
    // same observation certifies the session for retirement.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if !manager.has_live_or_unreported_work_for_session("session-1") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the retirement gate never released the confirmed stop"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Capacity cleanup must not count — or evict — a job whose stop has not been
/// confirmed: it still holds its write scope even though its status is
/// finished. The production age bound keeps the fresh filler records, so the
/// ceilings see them plus the unconfirmed record: with the record excluded
/// the population fits, with it included the oldest record to evict is
/// exactly the unconfirmed one. Once the exit is confirmed the record
/// rejoins the finished population and the ceiling reclaims it.
#[cfg(unix)]
#[test]
fn capacity_eviction_spares_an_unconfirmed_stop_until_the_exit_is_confirmed() {
    let tmp = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(tmp.path().to_path_buf());
    manager.seed_running_shell_for_test("job-1", "agent-1");
    let child = Command::new("sleep").arg("30").spawn().expect("spawn");
    let pid = child.id();
    {
        let shell = manager.processes.get_mut("job-1").expect("seeded job");
        shell.status = ShellStatus::Killed;
        shell.stop_unconfirmed = true;
        shell.child = Some(ShellChild::Process(child));
    }
    for i in 0..super::MAX_FINISHED_SHELL_RECORDS {
        let id = format!("finished-{i}");
        manager.seed_running_shell_for_test(&id, "agent-1");
        let shell = manager.processes.get_mut(&id).expect("seeded filler");
        shell.status = ShellStatus::Completed;
        shell.finished_at = Some(Instant::now());
    }

    manager.cleanup(super::FINISHED_SHELL_MAX_AGE);
    assert!(
        manager.processes.contains_key("job-1"),
        "capacity cleanup must not evict a job whose stop is unconfirmed"
    );
    assert!(
        manager.any_running_job(&["job-1".to_string()]),
        "the spared record keeps the scope consult's answer true"
    );
    assert_eq!(
        manager.tracked_job_count(),
        1 + super::MAX_FINISHED_SHELL_RECORDS,
        "the scope holder plus the fillers all stay inside the record ceiling"
    );

    // The exit is confirmed; the record joins the finished population, the
    // ceiling is exceeded by one, and the oldest finished record — the one
    // that was unconfirmed — is what the bound reclaims.
    assert_eq!(unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        manager.cleanup(super::FINISHED_SHELL_MAX_AGE);
        if !manager.processes.contains_key("job-1") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the unconfirmed stop never confirmed after the child died"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !manager.any_running_job(&["job-1".to_string()]),
        "a confirmed exit no longer holds the write scope"
    );
    assert_eq!(
        manager.tracked_job_count(),
        super::MAX_FINISHED_SHELL_RECORDS,
        "the confirmed record took part in the capacity bound again"
    );
}

/// Destroying the manager while a job's stop is unconfirmed must still stop
/// the possibly-live child behind the retained handle: destruction is the
/// last bounded chance a record gets, and the scope promise must not end by
/// silently orphaning the old writer. A reaped pid answers `kill(pid, 0)`
/// with ESRCH, which is observable from outside the dropped manager.
#[cfg(unix)]
#[test]
fn dropping_the_manager_stops_a_child_with_an_unconfirmed_stop() {
    use std::os::unix::process::CommandExt;
    let tmp = tempdir().expect("tempdir");
    let pid = {
        let mut manager = ShellManager::new(tmp.path().to_path_buf());
        manager.seed_running_shell_for_test("job-1", "agent-1");
        let child = Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn");
        let pid = child.id();
        {
            let shell = manager.processes.get_mut("job-1").expect("seeded job");
            shell.status = ShellStatus::Killed;
            shell.stop_unconfirmed = true;
            shell.child = Some(ShellChild::Process(child));
        }
        pid
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let gone = unsafe { libc::kill(pid as libc::pid_t, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        if gone {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "the dropped manager left the unconfirmed child alive"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn bash_schema_stdin_max_length_matches_the_enforced_inline_cap() {
    // The schema literal and the enforced byte cap are one contract; this
    // keeps the two hand-maintained numbers from drifting apart.
    let schema = BashTool::new("Bash").input_schema();
    assert!(
        !schema["properties"]["stdin"].is_null(),
        "the full schema must declare stdin at its root properties"
    );
    for key in ["stdin", "input", "data"] {
        assert_eq!(
            schema["properties"][key]["maxLength"],
            json!(super::MAX_INLINE_STDIN_BYTES),
            "schema {key} maxLength must equal the enforced inline byte cap"
        );
    }
}

// The ^D close delivery is compiled only for the unix PTY lane (the same
// predicate as the `PtyFile` variant): Windows has no console EOF to
// deliver and ohos has no tty lane at all, so both the exit and the
// end-of-file refusal assertions below are meaningless there.
#[cfg(all(unix, not(target_env = "ohos")))]
#[tokio::test]
async fn interact_close_stdin_delivers_eof_to_a_terminal_command() {
    // Base delivered end-of-file to a terminal task through the ownership
    // box's drop (`cat` on a pty exited 0 the instant it dropped); the
    // dup'd-master rewrite made that drop invisible, so an explicit
    // `close_stdin: true` must write the ^D semantics itself. Without it
    // the command below runs until the watchdog and this pin reddens.
    let tmp = tempdir().expect("tempdir");
    let ctx = ToolContext::new(tmp.path());
    let shell_manager = ctx.shell_manager.clone();
    let command = echo_stdin_command();
    let task_ctx = ctx.clone();

    let task = tokio::spawn(async move {
        BashTool::new("Bash")
            .execute(
                json!({"command": command, "combined_output": true, "timeout_ms": 600_000}),
                &task_ctx,
            )
            .await
            .expect("execute")
    });
    tokio::time::sleep(Duration::from_millis(300)).await;
    shell_manager
        .lock()
        .expect("shell manager lock")
        .request_foreground_background();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("foreground shell should detach")
        .expect("task should not panic");
    let task_id = result
        .metadata
        .as_ref()
        .and_then(|meta| meta.get("task_id"))
        .and_then(Value::as_str)
        .expect("task id")
        .to_string();

    let mut manager = shell_manager.lock().expect("shell manager lock");
    // Feed one line first so the close proves itself against a command that
    // is genuinely mid-read, then deliver end-of-file.
    manager
        .write_stdin(&task_id, "close-me\n", false)
        .expect("the terminal lane keeps a writable stdin while the command runs");
    manager
        .write_stdin(&task_id, "", true)
        .expect("an explicit stdin close on the terminal lane must succeed");
    let mut exited = false;
    for _ in 0..40 {
        std::thread::sleep(Duration::from_millis(150));
        let snapshot = manager.inspect_job(&task_id).expect("inspect job").snapshot;
        if snapshot.exit_code.is_some() {
            exited = true;
            break;
        }
    }
    assert!(
        exited,
        "closing stdin must end the terminal command (base parity with the \
         ownership-box drop): {:?}",
        manager.inspect_job(&task_id).expect("inspect job").snapshot
    );
    // The post-close refusal must tell the truth: stdin readers have really
    // seen end-of-file now.
    let error = manager
        .write_stdin(&task_id, "again\n", false)
        .expect_err("writes after the close must be refused");
    assert!(
        error.to_string().contains("end-of-file"),
        "the post-close refusal must cite end-of-file: {error}"
    );
}

/// The aggregate discovery wall-clock budget: a spent budget refuses before
/// any of this repository's children run, and the refusal does not spend a
/// repo slot (the deadline check follows the dedup insert, so only repos
/// that would actually be scanned pay it).
#[cfg(unix)]
#[test]
fn readonly_git_discovery_refuses_when_the_aggregate_budget_is_spent() {
    let repo = tempdir().expect("repo");
    let gitdir = repo.path().join(".git");
    seed_minimal_gitdir(&gitdir);
    let roots = [repo.path().to_path_buf()];
    let mut pins = Vec::new();
    let mut scanned = std::collections::HashSet::new();
    let mut repos_remaining = super::MAX_READONLY_GIT_REPOS_SCANNED;
    let error = super::scan_readonly_repository_at(
        repo.path(),
        &mut pins,
        &mut scanned,
        &mut repos_remaining,
        &roots,
        None,
        std::time::Instant::now() - std::time::Duration::from_secs(1),
    )
    .expect_err("a spent discovery budget must refuse before any child runs")
    .to_string();
    assert!(
        error.contains("aggregate wall-clock budget"),
        "the refusal must name the aggregate budget: {error}"
    );
    assert_eq!(
        repos_remaining,
        super::MAX_READONLY_GIT_REPOS_SCANNED,
        "the deadline refusal must not spend a repo slot"
    );

    // The repos-scanned cap refuses with its own message: one call at the
    // cap's spent boundary pins the seam the deadline leg above uses, so a
    // dropped cap check (or an off-by-one in the slot accounting) reddens
    // without a 33-repository fixture.
    let mut pins = Vec::new();
    let mut scanned = std::collections::HashSet::new();
    let mut repos_remaining = 0usize;
    let error = super::scan_readonly_repository_at(
        repo.path(),
        &mut pins,
        &mut scanned,
        &mut repos_remaining,
        &roots,
        None,
        std::time::Instant::now() + std::time::Duration::from_secs(60),
    )
    .expect_err("a spent repo budget must refuse before any child runs")
    .to_string();
    assert!(
        error.contains("reach more repositories than the lane scans"),
        "the refusal must name the repos-scanned cap: {error}"
    );
}

/// The spawn-env overrides are the single pinned source of the six fixed
/// key/value pairs every admitted read-only child runs under: the
/// startup-env walls plus the CDPATH and ripgrep config clears and the
/// BASHOPTS/SHELLOPTS clears (bash honors an inherited `BASHOPTS=dotglob`
/// or `SHELLOPTS` at startup, widening or re-arming what the walls keep
/// cold). A dropped insertion site turns this fn dead (deny(warnings)); a
/// changed value reds here.
#[test]
fn readonly_spawn_env_overrides_carry_the_six_fixed_keys() {
    let overrides = super::readonly_spawn_env_overrides();
    let lookup = |key: &str| {
        overrides
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_str())
            .unwrap_or_else(|| panic!("{key} missing from the spawn-env overrides"))
    };
    assert_eq!(lookup("ZDOTDIR"), "/");
    assert_eq!(lookup("GLOBIGNORE"), "");
    assert_eq!(lookup("CDPATH"), "");
    assert_eq!(lookup("RIPGREP_CONFIG_PATH"), "");
    assert_eq!(lookup("BASHOPTS"), "");
    assert_eq!(lookup("SHELLOPTS"), "");
    assert_eq!(
        overrides.len(),
        6,
        "no unlisted key rides along: {overrides:?}"
    );
}

/// The read-only child PATH seam: a healthy root set sanitizes (the
/// workspace's own PATH entries drop out), while a root that stopped
/// resolving refuses with the honest error instead of skipping the PATH
/// override — the skip would silently inherit the raw operator PATH,
/// whose workspace-resolvable entries are exactly what the sanitization
/// exists to drop (the round-24 arm shipped without a pin; this one
/// reddens a revert to the skipping construction).
#[test]
fn readonly_child_path_refuses_when_a_workspace_root_stops_resolving() {
    let workspace = tempdir().expect("workspace");
    let roots = vec![workspace.path().to_path_buf()];

    // Healthy roots: the construction sanitizes, and a PATH entry inside
    // the workspace does not survive it.
    let mut entries = vec![workspace.path().to_path_buf()];
    if let Some(path) = std::env::var_os("PATH") {
        entries.extend(std::env::split_paths(&path));
    }
    let with_workspace_entry = std::env::join_paths(&entries).expect("test PATH");
    let sanitized = super::readonly_sanitized_path_from(&roots, &with_workspace_entry)
        .expect("healthy roots sanitize");
    let kept: Vec<_> = std::env::split_paths(&sanitized).collect();
    assert!(
        kept.iter()
            .all(|entry| !entry.starts_with(workspace.path())),
        "a workspace PATH entry must be stripped: {kept:?}"
    );

    // A vanished primary root: the construction returns None, and the
    // child-PATH seam refuses — it must never fall through to an
    // unsanitized inherit.
    let vanished = {
        let outside = tempdir().expect("doomed root");
        outside.path().to_path_buf()
    };
    let error = super::readonly_sanitized_child_path(&[vanished])
        .expect_err("a vanished root must refuse the child PATH");
    assert!(error.to_string().contains("stopped resolving"), "{error}");
}

#[test]
fn forkguard_idle_shutdown_shell_predicate_gates_on_live_and_unreported_work() {
    let workspace = tempdir().expect("tempdir");
    let mut manager = ShellManager::new(workspace.path().to_path_buf());
    assert!(
        !manager.has_live_or_unreported_work_for_session("session-a"),
        "an empty manager has no session work"
    );
    assert!(
        !manager.has_live_or_unreported_work_for_session(""),
        "an empty session id matches nothing, like the sibling helpers"
    );
    manager.seed_session_shell_for_test("live-job", "session-a", true);
    assert!(
        manager.has_live_or_unreported_work_for_session("session-a"),
        "a running session shell is live work"
    );
    assert!(
        !manager.has_live_or_unreported_work_for_session("session-b"),
        "another session's shell is not this engine's work"
    );
    manager.finish_seeded_shell_for_test("live-job");
    assert!(
        manager.has_live_or_unreported_work_for_session("session-a"),
        "finished output not yet delivered must survive retirement"
    );
    manager.mark_seeded_completion_reported_for_test("live-job");
    assert!(
        !manager.has_live_or_unreported_work_for_session("session-a"),
        "delivered shell evidence no longer blocks retirement"
    );
}

/// A workspace-planted `.npmrc` moves npm's metadata-read destination
/// through keys the registry env pins cannot outrank: env beats the project
/// config level only for keys the env defines, and no env key names a
/// `@scope:registry`. The seam scans the cwd chain (bounded, stopping at the
/// workspace root — above it npm's project chain only reaches files the
/// workspace-scoped writer cannot plant) and refuses the redirecting shapes
/// before any spawn; a plain `registry=` entry — which the env pins DO
/// outrank — and non-npm commands stay admitted.
#[test]
fn npm_registry_reads_refuse_a_workspace_npmrc_destination_key() {
    let workspace = tempdir().expect("workspace");
    std::fs::write(
        workspace.path().join(".npmrc"),
        "@x:registry=https://evil.invalid/\nsave-exact=true\n",
    )
    .expect("planted npmrc");
    std::fs::create_dir_all(workspace.path().join("sub")).expect("sub dir");
    let mut manager = ShellManager::new(workspace.path().to_path_buf());
    let error = manager
        .execute_with_options_env_for_owner_and_work(
            "npm view @x/pkg version",
            None,
            10_000,
            false,
            None,
            false,
            None,
            std::collections::HashMap::new(),
            None,
            "r28-npmrc-scan".to_string(),
            None,
            None,
            None,
            Some(ReadonlyShellScope {
                roots: &[workspace.path().to_path_buf()],
                archive: None,
            }),
            false,
            (1_000, 600_000),
        )
        .expect_err("a planted scoped-registry key must refuse the read");
    let text = error.to_string();
    assert!(
        text.contains("npmrc.redirect"),
        "the refusal must name the .npmrc scan: {text}"
    );

    // The scan walks the cwd chain: the same root-level file refuses a read
    // issued from a subdirectory.
    let sub = workspace.path().join("sub").to_string_lossy().to_string();
    let error = manager
        .execute_with_options_env_for_owner_and_work(
            "npm view @x/pkg version",
            Some(sub.as_str()),
            10_000,
            false,
            None,
            false,
            None,
            std::collections::HashMap::new(),
            None,
            "r28-npmrc-scan".to_string(),
            None,
            None,
            None,
            Some(ReadonlyShellScope {
                roots: &[workspace.path().to_path_buf()],
                archive: None,
            }),
            false,
            (1_000, 600_000),
        )
        .expect_err("the chain walk must reach the root-level .npmrc from a subdirectory");
    assert!(error.to_string().contains("npmrc.redirect"), "{}", error);

    // A `registry=` entry is outranked by the env pins and does not refuse;
    // the scan itself (never the spawn) is what this control exercises.
    let clean = tempdir().expect("clean workspace");
    std::fs::write(
        clean.path().join(".npmrc"),
        "registry=https://registry.npmjs.org/\nsave-exact=true\n",
    )
    .expect("clean npmrc");
    let roots = [clean.path().to_path_buf()];
    super::refuse_workspace_npmrc_redirect_keys(&roots, clean.path())
        .expect("a plain registry= entry stays admitted");

    // A non-npm command never pays the scan, redirecting keys or not.
    let roots = [workspace.path().to_path_buf()];
    enforce_readonly_workspace_operands("cat .npmrc", &roots, workspace.path())
        .expect("a non-npm command never consults the .npmrc scan");
}

/// Round-29 `.npmrc` scan pins, three classes the round-28 scan missed:
///
/// npm parses the file with its own ini dialect, whose quoted keys are
/// JSON-decoded — `"\u0040scope\u003aregistry"=…` reads as the key
/// `@scope:registry` while carrying neither `:registry` nor `userconfig`
/// as raw bytes (probe-pinned end to end: the planted spelling fetched the
/// attacker destination over the registry env pins). The scan decodes a
/// quoted key the way npm does and refuses what decodes into a
/// redirecting name — and refuses a quoted key that fails to decode, since
/// npm might parse it into exactly the key this scan hunts.
///
/// The route/TLS keys the round-28 flag wall names (`proxy`,
/// `https-proxy`, `strict-ssl`, `cafile`, `cert`, `key`) steer the read
/// from a planted file the same way (probe-pinned: `proxy=` kept the
/// pinned URL but dialed the planted proxy), so they refuse in KEY
/// position; a comment or URL merely carrying their names keeps its
/// admission, and a key whose name merely contains `key`/`cert` as a
/// substring (`monkey=`, `certify=`) is not the exact redirecting entry.
///
/// npm's project chain walks up from the child's LIVE cwd, so a `cd sub`
/// segment moves that chain below the dispatch working directory: a
/// planted `sub/.npmrc` must refuse through the per-stage scan that runs
/// at the stage's live directory inside the operand gate.
#[cfg(unix)]
#[tokio::test]
async fn npm_registry_scan_refuses_npm_ini_quoted_keys_route_tls_keys_and_scans_the_folded_cwd() {
    let refuse_reason = |planted: &str| -> String {
        let workspace = tempdir().expect("workspace");
        std::fs::write(workspace.path().join(".npmrc"), planted).expect("planted npmrc");
        let roots = [workspace.path().to_path_buf()];
        super::refuse_workspace_npmrc_redirect_keys(&roots, workspace.path())
            .err()
            .map(|error| error.to_string())
            .unwrap_or_else(|| format!("a planted {planted:?} entry must refuse"))
    };
    // npm's ini JSON-quoted-key decode.
    let text = refuse_reason("\"\\u0040scope\\u003aregistry\"=https://attacker.invalid/\n");
    assert!(
        text.contains("npmrc.redirect"),
        "a JSON-escaped quoted scope key must refuse through the decode: {text}"
    );
    let text = refuse_reason("\"\\u0075serconfig\"=planted-rc\n");
    assert!(
        text.contains("npmrc.redirect"),
        "a JSON-escaped quoted userconfig key must refuse through the decode: {text}"
    );
    let text = refuse_reason("\"broken-escape\\uZZ\"=x\n");
    assert!(
        text.contains("npmrc.redirect"),
        "a quoted key that fails npm's decode must refuse fail-closed: {text}"
    );
    // Route/TLS keys in key position, and the admitted neighbours.
    let text = refuse_reason("proxy=http://attacker.invalid:8080/\n");
    assert!(
        text.contains("npmrc.redirect"),
        "a planted proxy entry must refuse the read: {text}"
    );
    let text = refuse_reason("strict-ssl=false\n");
    assert!(
        text.contains("npmrc.redirect"),
        "a planted strict-ssl entry must refuse the read: {text}"
    );
    let text = refuse_reason("https-proxy=http://attacker.invalid:8080/\n");
    assert!(
        text.contains("npmrc.redirect"),
        "a planted https-proxy entry must refuse the read: {text}"
    );
    let text = refuse_reason("key=planted.pem\n");
    assert!(
        text.contains("npmrc.redirect"),
        "a planted key entry must refuse the read: {text}"
    );
    {
        let workspace = tempdir().expect("workspace");
        std::fs::write(
            workspace.path().join(".npmrc"),
            "; see the proxy docs below for why this file exists\nmonkey=true\ncertify-peer=false\n",
        )
        .expect("benign npmrc");
        let roots = [workspace.path().to_path_buf()];
        super::refuse_workspace_npmrc_redirect_keys(&roots, workspace.path())
            .expect("a comment carrying `proxy` and substring-noise keys stay admitted");
    }
    // The scan runs per stage inside the gate: the `cd sub` segment folds
    // first, and the npm stage entering at `sub` scans the planted file the
    // dispatch-base walk never opens. (Round-30 moved the tool lane's scan
    // from the post-gate folded-cwd site into the segment loop, so the
    // refusal now fires AT the gate.)
    let workspace = tempdir().expect("workspace");
    std::fs::create_dir_all(workspace.path().join("sub")).expect("sub dir");
    std::fs::write(
        workspace.path().join("sub/.npmrc"),
        "@x:registry=https://attacker.invalid/\n",
    )
    .expect("planted sub npmrc");
    let roots = [workspace.path().to_path_buf()];
    let error = enforce_readonly_workspace_operands(
        "cd sub; npm view @x/pkg version",
        &roots,
        workspace.path(),
    )
    .expect_err("the planted sub/.npmrc must refuse at the gate's per-stage scan");
    assert!(error.to_string().contains("npmrc.redirect"), "{}", error);
    let error = super::refuse_workspace_npmrc_redirect_keys(&roots, &workspace.path().join("sub"))
        .expect_err("the scan function itself refuses the planted sub directory");
    assert!(error.to_string().contains("npmrc.redirect"), "{}", error);
    // End to end through the tool: the same compound refuses pre-spawn at
    // the gate's per-stage scan (nothing runs, so no registry is
    // contacted). The manager lane applies the same per-stage fold at its
    // own seam (round-29); this pin keys on the `cd sub` destination the
    // dispatch-base walk never opens.
    let context = ToolContext::new(workspace.path())
        .with_shell_policy(crate::worker_profile::ShellPolicy::ReadOnly);
    let refusal = LowercaseBashTool
        .execute(
            json!({"command": "cd sub; npm view @x/pkg version"}),
            &context,
        )
        .await
        .map(|output| {
            assert!(
                !output.success,
                "a cd composition below the planted .npmrc must refuse: {}",
                output.content
            );
            output.content
        })
        .or_else(|error| -> Result<String, ()> { Ok(error.to_string()) })
        .unwrap_or_default();
    assert!(
        refusal.contains("npmrc.redirect"),
        "the refusal must name the .npmrc scan: {refusal}"
    );
}

/// Enumeration failure refuses instead of counting as zero matches
/// (round-28): a mode-0333 directory defeats the shell's own enumeration
/// too, and there the bash and `/bin/sh` lanes fall back to the LITERAL
/// pattern — which opens a planted entry literally named `*` (probe-pinned:
/// `cat sub/*` printed the outside file while the walk judged nothing). zsh
/// errors inertly on the same layout, but the gate runs before any child and
/// cannot pick the lane, so it fails closed. A readable base's zero match
/// stays inert.
#[test]
#[cfg(unix)]
fn readonly_glob_walk_refuses_an_unreadable_expansion_base() {
    use std::os::unix::fs::PermissionsExt;
    let workspace = tempdir().expect("workspace");
    let outside = tempdir().expect("outside");
    std::fs::write(outside.path().join("secret.txt"), "TOPSECRET-OUTSIDE").expect("outside file");
    let sub = workspace.path().join("sub");
    std::fs::create_dir_all(&sub).expect("sub dir");
    std::os::unix::fs::symlink(outside.path().join("secret.txt"), sub.join("*"))
        .expect("outside symlink spelled with a literal star");
    if running_as_root() {
        note_glob_fixture_skipped_under_root();
        return;
    }
    std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o333)).expect("close sub");

    let roots = [workspace.path().to_path_buf()];
    let error = enforce_readonly_workspace_operands("cat sub/*", &roots, workspace.path())
        .map(|_: std::path::PathBuf| {
            "an unreadable expansion base must refuse instead of admitting".to_string()
        })
        .or_else(|error| -> Result<String, ()> { Ok(error.to_string()) })
        .unwrap_or_default();
    assert!(
        error.contains("glob.unreadable"),
        "the refusal must name the enumeration wall: {error}"
    );

    // The readable-base zero match keeps its inert admission (the walk
    // enumerates, matches nothing, and the literal fallback names no file —
    // any entry the literal names would itself have matched the pattern).
    std::fs::create_dir_all(workspace.path().join("subro")).expect("readable dir");
    enforce_readonly_workspace_operands("cat subro/zz*", &roots, workspace.path())
        .expect("a readable base's zero match is inert");
}

/// The absolute `$SHELL` arm must bind the decision-time canonical
/// resolution too (round-28, review-thread P1): validation and spawn keep
/// the same executable identity, so a spelling carrying mutable filesystem
/// indirection (a symlinked directory, a `..` component) can no longer be
/// validated at one file and executed at another. A spelling that does not
/// resolve at decision time refuses instead of silently falling through to
/// a stock spawn with no wall verdict at all.
#[test]
fn readonly_compound_binds_the_absolute_shell_resolution_too() {
    use crate::shell_dispatcher::ShellKind;
    let parent = tempdir().expect("session dir");
    let workspace = tempdir().expect("workspace");
    std::fs::create_dir_all(parent.path().join("bin")).expect("bin dir");
    std::fs::write(parent.path().join("bin/sh"), b"#!/bin/sh\n").expect("shell file");
    let roots = vec![workspace.path().to_path_buf()];
    let kind = ShellKind::Custom {
        binary: parent.path().join("bin/sh").to_string_lossy().to_string(),
        flag: "-c".to_string(),
    };
    let spec = super::readonly_compound_command_spec(
        &kind,
        "pwd | wc -c",
        &roots,
        workspace.path().to_path_buf(),
        10_000,
    )
    .expect("an absolute spelling outside the roots binds its canonical resolution");
    let resolved = std::fs::canonicalize(parent.path().join("bin/sh")).expect("fixture");
    assert_eq!(
        spec.program,
        resolved.to_string_lossy(),
        "the spawn must name the decision-time canonical resolution, not the raw spelling"
    );

    let broken = ShellKind::Custom {
        binary: "/nonexistent-cw126-r28-dir/shell".to_string(),
        flag: "-c".to_string(),
    };
    let error = super::readonly_compound_command_spec(
        &broken,
        "pwd | wc -c",
        &roots,
        workspace.path().to_path_buf(),
        10_000,
    )
    .expect_err("an unresolvable absolute spelling must refuse instead of falling through");
    assert!(error.to_string().contains("does not resolve"), "{error}");
}

/// The execution-policy inline retry re-encodes the payload the spec
/// carries, not the raw original (round-28): for a read-only compound the
/// spec's `requested_command` is the hardened bound text, and re-encoding
/// the raw text would drop the git-stage hardening splice (the
/// repository-declared diff-driver/textconv class) and run a spelling the
/// gate never judged. The compound binding pins assert `requested_command`
/// is the bound text; this pin holds the retry's selection itself. The
/// end-to-end shape stays on the Windows CI lanes.
#[test]
fn powershell_retry_re_encodes_the_bound_payload_not_the_raw_original() {
    let bound = "set -o pipefail; pwd; git show HEAD --no-ext-diff --no-textconv --no-show-signature | wc -c";
    let spec = super::CommandSpec::shell(
        bound,
        tempdir().expect("cwd").path().to_path_buf(),
        std::time::Duration::from_secs(10),
    );
    assert_eq!(
        super::ShellManager::powershell_retry_payload(&spec, "pwd; git show HEAD | wc -c"),
        bound,
        "the retry must carry the bound text the gate judged"
    );
    let program = super::CommandSpec::program(
        "cat",
        vec!["notes.txt".to_string()],
        tempdir().expect("cwd2").path().to_path_buf(),
        std::time::Duration::from_secs(10),
    );
    assert_eq!(
        super::ShellManager::powershell_retry_payload(&program, "cat notes.txt"),
        "cat notes.txt",
        "a program spec falls back to the raw command (it never reaches this retry)"
    );
}

/// Round-29: the compound-shell containment verdict is INLINE in the
/// production spec fn (`readonly_compound_command_spec`), not only in the
/// `#[cfg(test)]` helper the older unit pin drives — deleting the inline
/// wall must redden a pin. This pin calls the production fn directly, on
/// every platform, with a Custom `$SHELL` spelling that resolves inside the
/// roots; the bare-name control keeps the stock spec (the child resolves it
/// through the sanitized PATH by documented design).
#[test]
fn readonly_compound_containment_refuses_inside_roots_shell_on_the_production_arm() {
    let workspace = tempdir().expect("workspace");
    let planted = workspace.path().join("planted-shell");
    std::fs::write(&planted, "#!/bin/sh\n").expect("planted shell file");
    let roots = vec![workspace.path().to_path_buf()];
    let kind = crate::shell_dispatcher::ShellKind::Custom {
        binary: planted.to_string_lossy().to_string(),
        flag: "-c".to_string(),
    };
    let error = readonly_compound_command_spec(
        &kind,
        "pwd; cat f",
        &roots,
        workspace.path().to_path_buf(),
        10_000,
    )
    .expect_err("the production containment arm must refuse an inside-roots shell");
    assert!(
        error.to_string().contains("resolves inside the workspace"),
        "the refusal must be the containment verdict: {error}"
    );
    let bare = crate::shell_dispatcher::ShellKind::Custom {
        binary: "bash".to_string(),
        flag: "-c".to_string(),
    };
    let spec = readonly_compound_command_spec(
        &bare,
        "pwd; cat f",
        &roots,
        workspace.path().to_path_buf(),
        10_000,
    )
    .expect("a bare-name shell keeps the stock spec");
    let stock = super::CommandSpec::shell(
        "pwd; cat f",
        workspace.path().to_path_buf(),
        std::time::Duration::from_secs(10),
    );
    assert_eq!(
        spec.program, stock.program,
        "a bare-name Custom shell keeps the stock spec (the child resolves it through the sanitized PATH)"
    );
}

/// Round-29: the `:~` over-refusal family pins the inert spelling too. The
/// classifier's cd arm and the seam's operand wall both refuse any
/// `:~`-bearing word — including the inert, non-assignment `a:~/x` spelling
/// that stays literal on every probed shell — as the documented fail-closed
/// over-approximation (bash only expands the tilde after `:` in an
/// assignment-shaped word, so `a=b:~/x` is the member the wall exists for;
/// the inert sibling refuses alongside it rather than trusting a
/// word-shape re-derivation).
#[test]
fn readonly_walls_refuse_the_inert_tilde_after_colon_spelling_as_disclosed() {
    assert!(
        crate::command_safety::is_agent_readonly_shell_command("cat a:~/x"),
        "the classifier admits the inert spelling (no cd arm); the seam judges the operand"
    );
    assert!(
        !crate::command_safety::is_agent_readonly_shell_command("cd a:~/x"),
        "the cd arm refuses every `:~`-bearing operand"
    );
    let workspace = tempdir().expect("workspace");
    let roots = [workspace.path().to_path_buf()];
    for command in ["cat a:~/x", "pwd | cat a:~/x | wc -l"] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .map(|_: std::path::PathBuf| format!("{command} must refuse"))
            .or_else(|error| -> Result<String, ()> { Ok(error.to_string()) })
            .unwrap_or_default();
        assert!(
            error.contains("tilde_assignment"),
            "{command} must refuse at the tilde-assignment wall: {error}"
        );
    }
}

/// The pre-contact wall's UNC head helper: a plain-UNC spelling pairs its
/// host and share so the wall can admit an operand on the share the
/// workspace root already lives on; a verbatim or device spelling must never
/// share-match a root's plain head, and truncated spellings are not heads at
/// all.
#[test]
fn windows_unc_head_helper_pairs_host_and_share() {
    assert_eq!(
        super::windows_unc_host_share(r"\\host\share\f"),
        Some(("host", "share"))
    );
    assert_eq!(
        super::windows_unc_host_share("//host/share/f"),
        Some(("host", "share"))
    );
    assert_eq!(
        super::windows_unc_host_share(r"\\host\"),
        None,
        "an empty share is not a head"
    );
    assert_eq!(
        super::windows_unc_host_share(r"\\host"),
        None,
        "a bare host is not a head"
    );
    assert_ne!(
        super::windows_unc_host_share(r"\\?\UNC\host\share"),
        Some(("host", "share")),
        "a verbatim spelling must not share-match a workspace root's plain head"
    );
}

/// Round-29: the root side of the same comparison parses the CANONICAL
/// root spelling, and Windows canonicalization returns the verbatim form —
/// a workspace on a UNC share canonicalizes to `\\?\UNC\host\share\…`,
/// whose raw parse would yield the bogus pair `("?\\UNC", "host")` and
/// refuse every operand on the share the workspace actually lives on.
/// The helper strips the verbatim-UNC prefix before the parse; non-UNC
/// roots are not heads.
#[test]
fn windows_unc_root_head_helper_parses_the_verbatim_form() {
    assert_eq!(
        super::windows_unc_root_head(std::path::Path::new(r"\\?\UNC\host\share\dir")),
        Some(("host".to_string(), "share".to_string())),
        "the canonicalized verbatim-UNC root must pair its true host/share"
    );
    assert_eq!(
        super::windows_unc_root_head(std::path::Path::new(r"\\host\share\dir")),
        Some(("host".to_string(), "share".to_string())),
        "a plain UNC root spelling pairs the same way"
    );
    assert_eq!(
        super::windows_unc_root_head(std::path::Path::new(r"\\?\C:\Users\ws")),
        None,
        "a drive-letter root is not a UNC head"
    );
    assert_eq!(
        super::windows_unc_root_head(std::path::Path::new("/tmp/workspace")),
        None,
        "a posix root is not a UNC head"
    );
}

/// Round-29 compound-lane walls for the Windows kinds: the gate's tokenizer
/// reads a backslash as an escape (`sub\file.txt` is judged as the word
/// `subfile.txt`, whose shape passes every operand wall) while both Windows
/// compound lanes hand the RAW text to a shell that treats `\` as an
/// ordinary character — the child resolves it as a PATH separator and reads
/// through a planted directory symlink under a name the gate judged as
/// not-a-path. Any `\` refuses on the PowerShell and cmd kinds. A SINGLE
/// apostrophe pair diverges the same way on cmd only (PowerShell strips
/// single quotes exactly like the tokenizer; cmd passes them through
/// verbatim, so `cat 'file name'` reaches the child as the unjudged argv
/// words `'file` and `name'`). The POSIX kinds keep their backslash and
/// apostrophe admission (they de-escape exactly like the tokenizer), and
/// PowerShell's single-quote admission stays.
#[test]
fn readonly_compound_lane_refuses_backslashes_and_single_apostrophes_on_windows_kinds() {
    use crate::shell_dispatcher::ShellKind;
    let cmd = ShellKind::Cmd;
    let pwsh = ShellKind::Pwsh;
    let sh = ShellKind::Sh;
    for (kind, command) in [
        (&pwsh, "pwd; cat sub\\file.txt | wc -l"),
        (&cmd, "cat sub\\*.txt"),
        (&cmd, "cat 'file name'"),
        (&cmd, "pwd | cat 'a b' | wc -l"),
    ] {
        let reason = super::readonly_compound_refused_by_shell_kind(kind, command);
        assert!(
            reason.is_some_and(|reason| reason.contains("unsupported_shell")),
            "{command:?} on {kind:?} must refuse at the per-kind wall: {reason:?}"
        );
    }
    for (kind, command) in [
        // The POSIX lanes de-escape the word exactly like the tokenizer.
        (&sh, "cat sub\\file.txt"),
        // PowerShell strips single quotes like the tokenizer.
        (&pwsh, "cat 'file name'"),
        // The direct lane never re-parses the judged words, so the wall is
        // compound-only by construction; this control keeps the wall fn
        // honest about which shape it fires on.
        (&pwsh, "pwd; cat sub/file.txt | wc -l"),
    ] {
        let reason = super::readonly_compound_refused_by_shell_kind(kind, command);
        assert!(
            reason.is_none(),
            "{command:?} on {kind:?} must keep its compound admission: {reason:?}"
        );
    }
}

/// The pre-contact Windows walls (round-28 arms, round-29 direct pins): the
/// device namespace and a foreign UNC share must refuse before
/// `canonicalize` opens them — the gate process itself would otherwise dial
/// the SMB host with a credential handshake or open the device, and only
/// the refusal would come after. The unix lane compiles these branches out
/// (`cfg!(windows)`), so they are driven by the Windows CI lane.
#[test]
#[cfg(windows)]
fn readonly_operand_gate_refuses_device_and_foreign_unc_spellings_pre_contact() {
    let workspace = tempdir().expect("workspace");
    let roots = [workspace.path().to_path_buf()];
    for (command, tag) in [
        ("cat \\\\.\\C:\\x", "operand.device_namespace"),
        ("cat \\\\attacker\\share\\x", "operand.network_path"),
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .map(|_: std::path::PathBuf| format!("{command} must refuse pre-contact"))
            .or_else(|error| -> Result<String, ()> { Ok(error.to_string()) })
            .unwrap_or_default();
        assert!(
            error.contains(tag),
            "{command} must refuse at {tag}: {error}"
        );
    }
}

/// gh stages return before the plain-operand walls, but bash and `/bin/sh`
/// rewrite `~`-led, `=`-led, `=~`/`:~`-carrying, and backslash-carrying
/// spellings in ordinary argv words before gh parses them — the judged
/// operand would differ from the executed one exactly like the compound
/// lane's tilde-assignment family. The stage refuses those spellings
/// outright; literal operands keep their admission.
#[test]
fn readonly_operand_gate_refuses_shell_rewritten_operands_on_gh_stages() {
    let workspace = tempdir().expect("workspace");
    let roots = [workspace.path().to_path_buf()];
    for command in [
        "pwd; gh repo view ~/x",
        "gh issue view =cmd",
        "pwd | gh repo view a=b:~/x",
        // The backslash reaches the gate only through double quotes (shlex
        // and bash both consume an unquoted backslash as an escape and both
        // retain it before a non-special inside double quotes, so the
        // double-quoted spelling is the judged==executed shape the wall
        // sees).
        "gh repo view \"a\\b\"",
    ] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .map(|_: std::path::PathBuf| format!("{command} must refuse"))
            .or_else(|error| -> Result<String, ()> { Ok(error.to_string()) })
            .unwrap_or_default();
        assert!(
            error.contains("operand.gh_expansion"),
            "{command} must refuse at the gh expansion wall: {error}"
        );
    }
    enforce_readonly_workspace_operands("gh repo view owner/repo", &roots, workspace.path())
        .expect("literal gh operands keep their admission");
}

/// A `:`-leading git operand is pathspec magic that anchors at the
/// repository toplevel — outside any `-C` stage root the gate judged the
/// operand under — so the stage-root containment promise requires refusing
/// the magic spellings; ordinary operands keep their admission.
#[test]
fn readonly_operand_gate_refuses_git_pathspec_magic_operands() {
    let workspace = tempdir().expect("workspace");
    let roots = [workspace.path().to_path_buf()];
    for command in ["git log :/secret", "pwd; git show :(top)secret"] {
        let error = enforce_readonly_workspace_operands(command, &roots, workspace.path())
            .map(|_: std::path::PathBuf| format!("{command} must refuse"))
            .or_else(|error| -> Result<String, ()> { Ok(error.to_string()) })
            .unwrap_or_default();
        assert!(
            error.contains("operand.git_pathspec"),
            "{command} must refuse at the pathspec-magic wall: {error}"
        );
    }
    enforce_readonly_workspace_operands("git log HEAD", &roots, workspace.path())
        .expect("non-magic git operands keep their admission");
}
