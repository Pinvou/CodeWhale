//! Stateful, PTY-backed terminal sessions.
//!
//! Live PTY processes remain deliberately process-local, while a non-secret
//! durable summary records identity, last-known cwd, lifecycle state, and
//! replacement history. A later process reports the shell as stale/lost and
//! starts a new identity; it never claims to reattach from a reused PID.

#[cfg(unix)]
use std::collections::{HashMap, VecDeque};
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::sync::{
    Arc, Mutex, MutexGuard, OnceLock,
    atomic::{AtomicBool, Ordering},
};
#[cfg(unix)]
use std::time::{Duration, Instant};

use async_trait::async_trait;
#[cfg(unix)]
use serde::{Deserialize, Serialize};
use serde_json::json;
#[cfg(unix)]
use sha2::{Digest, Sha256};
#[cfg(unix)]
use uuid::Uuid;

#[cfg(unix)]
use super::shell::ShellManager;
use super::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec,
};
#[cfg(unix)]
use super::spec::{optional_u64, required_str};
#[cfg(unix)]
use crate::sandbox::{CommandSpec, ExecEnv, SandboxPolicy, SandboxType};

#[cfg(unix)]
const BUFFER_LIMIT: usize = 512 * 1024;
#[cfg(unix)]
const OUTPUT_LIMIT: usize = 32 * 1024;
#[cfg(unix)]
const DEFAULT_TIMEOUT_SECS: u64 = 120;
#[cfg(unix)]
const MAX_TIMEOUT_SECS: u64 = 600;
#[cfg(unix)]
const CANCEL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(unix)]
const CANCEL_SENTINEL_RETRY_INTERVAL: Duration = Duration::from_millis(50);
#[cfg(unix)]
const SHUTDOWN_GRACE: Duration = Duration::from_secs(1);

#[cfg(unix)]
struct TerminalSession {
    writer: Mutex<Box<dyn Write + Send>>,
    output: Arc<Mutex<OutputBuffer>>,
    read_cursor: u64,
    command: Option<CommandState>,
    durable: DurableTerminalRecord,
    durable_path: PathBuf,
}

#[cfg(unix)]
impl TerminalSession {
    fn persist(&self) -> Result<(), String> {
        persist_durable(&self.durable_path, &self.durable)
    }
}

#[cfg(unix)]
struct LiveTerminal {
    state: Mutex<TerminalSession>,
    process: Mutex<TerminalProcess>,
    closed: AtomicBool,
    sandbox_command: Vec<String>,
    sandbox_type: SandboxType,
}

#[cfg(unix)]
impl LiveTerminal {
    fn lock(&self) -> Result<MutexGuard<'_, TerminalSession>, &'static str> {
        if self.closed.load(Ordering::Acquire) {
            return Err("terminal session is closed");
        }
        let state = self
            .state
            .lock()
            .map_err(|_| "terminal session lock poisoned")?;
        if self.closed.load(Ordering::Acquire) {
            return Err("terminal session is closed");
        }
        Ok(state)
    }

    fn stop(&self, deadline: Instant) -> Result<(), String> {
        self.closed.store(true, Ordering::Release);
        self.process
            .lock()
            .map_err(|_| "terminal process lock poisoned".to_string())?
            .stop(deadline)
    }
}

// Reset can interrupt a shell even while another tool is writing to the PTY.
#[cfg(unix)]
struct TerminalProcess {
    child: Option<Box<dyn portable_pty::Child + Send>>,
    master: Box<dyn portable_pty::MasterPty + Send>,
    reader: Option<std::thread::JoinHandle<()>>,
    signalled: bool,
}

#[cfg(unix)]
impl TerminalProcess {
    fn stop(&mut self, deadline: Instant) -> Result<(), String> {
        if let Some(child) = self.child.as_ref() {
            let leader = child
                .process_id()
                .and_then(|pid| i32::try_from(pid).ok())
                .filter(|pid| *pid > 0)
                .ok_or("terminal child has no process group")?;
            if !self.signalled {
                if let Some(foreground) = self.master.process_group_leader()
                    // A foreground group must belong to this PTY's session.
                    && foreground > 0 && foreground != leader
                    && unsafe { libc::getsid(foreground) } == leader
                {
                    signal_terminal_group(foreground)?;
                }
                // portable-pty starts the shell as its own POSIX session
                // leader. Stop it before it can launch any more jobs.
                signal_terminal_group(leader)?;
                self.signalled = true;
            }
            // The direct child has not been reaped, so the session identity
            // cannot be recycled while we finish its separate job groups.
            stop_terminal_session_jobs(leader, deadline)?;
        }
        loop {
            if let Some(child) = self.child.as_mut()
                && child
                    .try_wait()
                    .map_err(|e| format!("failed to reap terminal shell: {e}"))?
                    .is_some()
            {
                self.child.take();
            }
            if self.child.is_none()
                && self
                    .reader
                    .as_ref()
                    .is_none_or(std::thread::JoinHandle::is_finished)
            {
                if let Some(reader) = self.reader.take() {
                    let _ = reader.join();
                }
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err("terminal process or PTY reader did not stop in time".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(unix)]
fn stop_terminal_session_jobs(leader: libc::pid_t, deadline: Instant) -> Result<(), String> {
    use crate::fleet::host::{unix_pid_is_running, unix_process_ids};

    loop {
        let pids = unix_process_ids()
            .map_err(|error| format!("could not inspect terminal session jobs: {error}"))?;
        let mut found_running_job = false;
        for pid in pids {
            if pid <= 0
                || pid == leader
                || unsafe { libc::getsid(pid) } != leader
                || !unix_pid_is_running(pid)
            {
                continue;
            }
            // Revalidate membership after the liveness probe. A process
            // started by a different owner is never part of this PTY scope.
            if unsafe { libc::getsid(pid) } != leader {
                continue;
            }
            if unsafe { libc::kill(pid, libc::SIGKILL) } != 0 {
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() != Some(libc::ESRCH) {
                    return Err(format!("failed to stop an owned terminal job: {error}"));
                }
            }
            found_running_job = true;
        }
        if !found_running_job {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("terminal session jobs did not stop in time".into());
        }
        // Recheck for children a job started before its signal took effect.
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(unix)]
impl Drop for TerminalProcess {
    fn drop(&mut self) {
        let _ = self.stop(Instant::now() + Duration::from_millis(100));
    }
}

#[cfg(unix)]
fn signal_terminal_group(group: libc::pid_t) -> Result<(), String> {
    // SAFETY: both callers check a positive group belonging to the owned child.
    if unsafe { libc::kill(-group, libc::SIGKILL) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(format!(
                "failed to terminate terminal process group: {error}"
            ));
        }
    }
    Ok(())
}

#[cfg(unix)]
#[derive(Clone, Debug, Serialize, Deserialize)]
struct DurableTerminalRecord {
    schema_version: u32,
    session_id: String,
    runtime_nonce: String,
    process_id: u32,
    workspace: PathBuf,
    name: String,
    shell: String,
    last_known_cwd: PathBuf,
    environment_summary: EnvironmentSummary,
    state: DurableTerminalState,
    updated_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    previous: Option<Box<DurableTerminalRecord>>,
}

#[cfg(unix)]
#[derive(Clone, Debug, Serialize, Deserialize)]
struct EnvironmentSummary {
    term: Option<String>,
    virtual_env_active: bool,
    conda_env_active: bool,
    nix_shell_active: bool,
    note: String,
}

#[cfg(unix)]
#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum DurableTerminalState {
    Running,
    Idle,
    Canceled,
    Failed,
    StaleLost,
    Reset,
}

#[cfg(unix)]
struct CommandState {
    marker: String,
}

#[cfg(unix)]
#[derive(Default)]
struct OutputBuffer {
    bytes: VecDeque<u8>,
    total: u64,
}

#[cfg(unix)]
impl OutputBuffer {
    fn append(&mut self, data: &[u8]) {
        self.total = self.total.saturating_add(data.len() as u64);
        self.bytes.extend(data);
        while self.bytes.len() > BUFFER_LIMIT {
            let _ = self.bytes.pop_front();
        }
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes.iter().copied().collect::<Vec<_>>()).into_owned()
    }
}

#[cfg(unix)]
type SharedSession = Arc<LiveTerminal>;

#[cfg(unix)]
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct SessionKey {
    workspace: PathBuf,
    name: String,
}

#[cfg(unix)]
pub(crate) struct TerminalScope {
    owner: String,
    authorize: Arc<dyn Fn() -> bool + Send + Sync>,
    closed: AtomicBool,
    sessions: Mutex<HashMap<SessionKey, SharedSession>>,
}

#[cfg(unix)]
impl TerminalScope {
    pub(crate) fn new(owner: &str, authorize: Arc<dyn Fn() -> bool + Send + Sync>) -> Self {
        Self {
            owner: owner.to_owned(),
            authorize,
            closed: AtomicBool::new(false),
            sessions: Mutex::new(HashMap::new()),
        }
    }

    fn is_live(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && (self.authorize)()
    }

    pub(crate) fn close(&self) -> Result<(), String> {
        self.closed.store(true, Ordering::Release);
        let mut registry = self
            .sessions
            .lock()
            .map_err(|_| "terminal registry lock poisoned")?;
        let deadline = Instant::now() + SHUTDOWN_GRACE;
        let mut failure = None;
        registry.retain(|_, terminal| match terminal.stop(deadline) {
            Ok(()) => false,
            Err(error) => {
                failure.get_or_insert(error);
                true
            }
        });
        failure.map_or(Ok(()), Err)
    }
}

#[cfg(unix)]
static SESSIONS: OnceLock<Mutex<HashMap<SessionKey, SharedSession>>> = OnceLock::new();

#[cfg(unix)]
static RUNTIME_NONCE: OnceLock<String> = OnceLock::new();

#[cfg(unix)]
fn runtime_nonce() -> &'static str {
    RUNTIME_NONCE.get_or_init(|| Uuid::new_v4().to_string())
}

#[cfg(unix)]
fn sessions() -> &'static Mutex<HashMap<SessionKey, SharedSession>> {
    SESSIONS.get_or_init(Mutex::default)
}

#[cfg(unix)]
fn session_key(name: &str, workspace: &Path) -> SessionKey {
    SessionKey {
        workspace: workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf()),
        name: name.to_string(),
    }
}

#[cfg(unix)]
fn durable_path(name: &str, workspace: &Path, owner: Option<&str>) -> Result<PathBuf, String> {
    let workspace = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let mut hasher = Sha256::new();
    hasher.update(workspace.to_string_lossy().as_bytes());
    hasher.update(b"\0");
    hasher.update(name.as_bytes());
    if let Some(owner) = owner {
        hasher.update(b"\0host\0");
        hasher.update(owner.as_bytes());
    }
    let digest = hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    #[cfg(test)]
    let state_dir = workspace.join(".codewhale-test-terminal-sessions");
    #[cfg(not(test))]
    let state_dir = codewhale_config::ensure_state_dir(codewhale_config::TERMINAL_SESSIONS_DIR)
        .map_err(|error| format!("failed to resolve terminal session state directory: {error}"))?;
    std::fs::create_dir_all(&state_dir)
        .map_err(|error| format!("failed to create terminal session state directory: {error}"))?;
    Ok(state_dir.join(format!("{}.json", &digest[..32])))
}

#[cfg(unix)]
fn load_durable(path: &Path) -> Option<DurableTerminalRecord> {
    let bytes = std::fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(unix)]
fn persist_durable(path: &Path, record: &DurableTerminalRecord) -> Result<(), String> {
    let payload = serde_json::to_vec_pretty(record)
        .map_err(|error| format!("failed to encode terminal session state: {error}"))?;
    crate::utils::write_atomic(path, &payload)
        .map_err(|error| format!("failed to persist terminal session state: {error}"))
}

#[cfg(unix)]
fn pty_lacks_required_sandbox(
    policy: &crate::sandbox::SandboxPolicy,
    applied: crate::sandbox::SandboxType,
) -> bool {
    policy.should_sandbox() && matches!(applied, crate::sandbox::SandboxType::None)
}

#[cfg(unix)]
fn pty_sandbox_policy(context: &ToolContext) -> crate::sandbox::SandboxPolicy {
    context.elevated_sandbox_policy.clone().unwrap_or_default()
}

#[cfg(unix)]
fn prepare_pty_shell(
    manager: &ShellManager,
    shell: &str,
    workspace: &Path,
    policy: SandboxPolicy,
) -> Result<ExecEnv, String> {
    let spec = CommandSpec {
        program: shell.to_string(),
        args: vec!["-i".to_string()],
        cwd: workspace.to_path_buf(),
        env: std::collections::HashMap::new(),
        timeout: Duration::from_secs(24 * 60 * 60),
        sandbox_policy: policy.clone(),
        justification: Some("persistent PTY shell".to_string()),
        requested_command: None,
    };
    let prepared = manager.prepare_persistent_terminal(&spec);
    if pty_lacks_required_sandbox(&policy, prepared.sandbox_type) {
        return Err(
            "terminal PTY tools cannot run unsandboxed under a narrowed filesystem posture; use Full Access / ExternalSandbox or enable seatbelt/bwrap"
                .to_string(),
        );
    }
    if prepared.command.is_empty() {
        return Err("sandbox prepare returned an empty PTY command".to_string());
    }
    Ok(prepared)
}

#[cfg(unix)]
struct TerminalAccess {
    scope: Option<Arc<TerminalScope>>,
    key: SessionKey,
    shell: String,
    launch: ExecEnv,
    durable_path: PathBuf,
}

#[cfg(unix)]
impl TerminalAccess {
    fn new(name: &str, context: &ToolContext) -> Result<Self, String> {
        let key = session_key(name, &context.workspace);
        let manager = context
            .shell_manager
            .lock()
            .map_err(|_| "shell manager lock poisoned".to_string())?;
        let scope = manager.terminal_scope();
        if scope
            .as_ref()
            .is_some_and(|scope| scope.owner != context.state_namespace)
        {
            return Err("terminal scope belongs to a different session".into());
        }
        if scope.as_ref().is_some_and(|scope| !scope.is_live()) {
            return Err("terminal scope is closed".into());
        }
        // Bubblewrap can only mask an existing directory. Resolve the
        // actual state store before constructing the sandbox command.
        let durable_path = durable_path(
            &key.name,
            &key.workspace,
            scope.as_ref().map(|scope| scope.owner.as_str()),
        )?;
        let shell = if cfg!(test) {
            "/bin/sh".to_string()
        } else {
            std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string())
        };
        let launch = prepare_pty_shell(
            &manager,
            &shell,
            &key.workspace,
            pty_sandbox_policy(context),
        )?;
        Ok(Self {
            scope,
            key,
            shell,
            launch,
            durable_path,
        })
    }

    fn open_registry(&self) -> Result<MutexGuard<'_, HashMap<SessionKey, SharedSession>>, String> {
        let registry = match &self.scope {
            Some(scope) => &scope.sessions,
            None => sessions(),
        }
        .lock()
        .map_err(|_| "terminal session registry lock poisoned".to_string())?;
        if self.scope.as_ref().is_some_and(|scope| !scope.is_live()) {
            return Err("terminal scope is closed".into());
        }
        Ok(registry)
    }

    fn check_access(&self, session: &LiveTerminal) -> Result<(), String> {
        if self.launch.policy.should_sandbox()
            && (session.sandbox_type != self.launch.sandbox_type
                || session.sandbox_command != self.launch.command)
        {
            return Err("existing PTY session has a different sandbox policy; reset it or start a new session name".into());
        }
        Ok(())
    }

    fn get_or_create(&self) -> Result<SharedSession, String> {
        let mut registry = self.open_registry()?;
        if let Some(session) = registry.get(&self.key) {
            self.check_access(session)?;
            return Ok(Arc::clone(session));
        }
        let session = create_session(self)?;
        registry.insert(self.key.clone(), Arc::clone(&session));
        Ok(session)
    }

    fn find(&self) -> Result<SharedSession, String> {
        let registry = self.open_registry()?;
        let session = self.find_in(&registry)?;
        self.check_access(&session)?;
        Ok(session)
    }

    fn find_in(
        &self,
        registry: &HashMap<SessionKey, SharedSession>,
    ) -> Result<SharedSession, String> {
        if let Some(session) = registry.get(&self.key) {
            return Ok(Arc::clone(session));
        }
        let SessionKey { workspace, name } = &self.key;
        if let Some(mut record) = load_durable(&self.durable_path) {
            record.state = DurableTerminalState::StaleLost;
            record.updated_at = chrono::Utc::now().to_rfc3339();
            let _ = persist_durable(&self.durable_path, &record);
            return Err(format!(
                "terminal session '{name}' is stale/lost after restart (last cwd: {}); run terminal/run with this name to start a replacement while preserving the historical summary",
                record.last_known_cwd.display()
            ));
        }
        Err(format!(
            "terminal session '{name}' does not exist in workspace {}",
            workspace.display()
        ))
    }

    fn reset(&self) -> Result<(), String> {
        let mut registry = self.open_registry()?;
        let old = self.find_in(&registry)?;
        old.stop(Instant::now() + SHUTDOWN_GRACE)?;
        registry.remove(&self.key);
        if let Ok(mut state) = old.state.try_lock() {
            state.durable.state = DurableTerminalState::Reset;
            state.durable.updated_at = chrono::Utc::now().to_rfc3339();
            let _ = state.persist();
        }
        let fresh = create_session(self)?;
        registry.insert(self.key.clone(), fresh);
        Ok(())
    }
}

#[cfg(unix)]
fn create_session(access: &TerminalAccess) -> Result<SharedSession, String> {
    let SessionKey { name, workspace } = &access.key;
    let durable_path = access.durable_path.clone();
    let previous = load_durable(&durable_path).map(|mut record| {
        // A persisted shell is historical evidence only. A random per-process
        // nonce makes PID reuse irrelevant and deliberately forbids reattach.
        record.state = DurableTerminalState::StaleLost;
        record.updated_at = chrono::Utc::now().to_rfc3339();
        Box::new(record)
    });
    let pty = portable_pty::native_pty_system();
    let pair = pty
        .openpty(portable_pty::PtySize {
            rows: 24,
            cols: 120,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("failed to open PTY: {e}"))?;

    let prepared = &access.launch;
    let mut command = portable_pty::CommandBuilder::new(&prepared.command[0]);
    for arg in &prepared.command[1..] {
        command.arg(arg);
    }
    command.cwd(&prepared.cwd);
    for (key, value) in &prepared.env {
        command.env(key, value);
    }
    let reader = pair
        .master
        .try_clone_reader()
        .map_err(|e| format!("failed to read PTY: {e}"))?;
    let writer = pair
        .master
        .take_writer()
        .map_err(|e| format!("failed to write PTY: {e}"))?;
    let child = pair
        .slave
        .spawn_command(command)
        .map_err(|e| format!("failed to start shell {}: {e}", access.shell))?;
    drop(pair.slave);
    let mut process = TerminalProcess {
        child: Some(child),
        master: pair.master,
        reader: None,
        signalled: false,
    };
    let output = Arc::new(Mutex::new(OutputBuffer::default()));
    let reader_output = Arc::clone(&output);
    process.reader = Some(std::thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0u8; 8192];
        loop {
            match std::io::Read::read(&mut reader, &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if let Ok(mut output) = reader_output.lock() {
                        output.append(&buf[..n]);
                    }
                }
            }
        }
    }));

    let durable = DurableTerminalRecord {
        schema_version: 1,
        session_id: Uuid::new_v4().to_string(),
        runtime_nonce: runtime_nonce().to_string(),
        process_id: std::process::id(),
        workspace: workspace.clone(),
        name: name.clone(),
        shell: access.shell.clone(),
        last_known_cwd: workspace.clone(),
        environment_summary: EnvironmentSummary {
            term: std::env::var("TERM").ok().filter(|value| !value.trim().is_empty()),
            virtual_env_active: std::env::var_os("VIRTUAL_ENV").is_some(),
            conda_env_active: std::env::var_os("CONDA_PREFIX").is_some(),
            nix_shell_active: std::env::var_os("IN_NIX_SHELL").is_some(),
            note: "Values and secrets are not persisted; in-shell environment changes are process-local."
                .to_string(),
        },
        state: DurableTerminalState::Idle,
        updated_at: chrono::Utc::now().to_rfc3339(),
        previous,
    };
    let state = TerminalSession {
        writer: Mutex::new(writer),
        output,
        read_cursor: 0,
        command: None,
        durable,
        durable_path,
    };
    state.persist()?;
    Ok(Arc::new(LiveTerminal {
        state: Mutex::new(state),
        process: Mutex::new(process),
        closed: AtomicBool::new(false),
        sandbox_command: prepared.command.clone(),
        sandbox_type: prepared.sandbox_type,
    }))
}

#[cfg(unix)]
fn write_bytes(session: &TerminalSession, bytes: &[u8]) -> Result<(), String> {
    let mut writer = session
        .writer
        .lock()
        .map_err(|_| "terminal PTY writer lock poisoned".to_string())?;
    writer
        .write_all(bytes)
        .map_err(|e| format!("PTY write failed: {e}"))?;
    writer.flush().map_err(|e| format!("PTY flush failed: {e}"))
}

#[cfg(unix)]
fn output_snapshot(session: &TerminalSession) -> String {
    session
        .output
        .lock()
        .map(|output| output.text())
        .unwrap_or_default()
}

#[cfg(unix)]
fn take_output(session: &mut TerminalSession) -> String {
    let Ok(output) = session.output.lock() else {
        return String::new();
    };
    let retained_start = output.total.saturating_sub(output.bytes.len() as u64);
    let start = session.read_cursor.max(retained_start);
    let skip = usize::try_from(start.saturating_sub(retained_start)).unwrap_or(usize::MAX);
    let bytes = output.bytes.iter().skip(skip).copied().collect::<Vec<_>>();
    session.read_cursor = output.total;
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(unix)]
fn prune_output(input: &str) -> String {
    if input.len() <= OUTPUT_LIMIT {
        return input.to_string();
    }
    let head = OUTPUT_LIMIT / 3;
    let tail = OUTPUT_LIMIT - head;
    let head_end = input
        .char_indices()
        .find(|(index, _)| *index >= head)
        .map_or(input.len(), |(index, _)| index);
    // Forward find: the smallest boundary whose suffix fits the tail budget,
    // i.e. the real start of the kept tail. A reverse scan would match the
    // last character (every index satisfies `len - index <= tail` near the
    // end) and preserve only one character of the errors the tail exists for.
    let tail_start = input
        .char_indices()
        .find(|(index, _)| input.len() - *index <= tail)
        .map_or(0, |(index, _)| index);
    format!(
        "{}\n… [output truncated: {} bytes omitted] …\n{}",
        &input[..head_end],
        input.len() - OUTPUT_LIMIT,
        &input[tail_start..]
    )
}

#[cfg(unix)]
fn completion(session: &TerminalSession) -> Option<(i32, String)> {
    let state = session.command.as_ref()?;
    let output = output_snapshot(session);
    let marker = format!("\n{}:", state.marker);
    let line = output
        .rsplit(&marker)
        .next()
        .and_then(|tail| tail.lines().next())?;
    let (status, cwd) = line.split_once(':')?;
    Some((status.parse().ok()?, cwd.to_string()))
}

#[cfg(unix)]
fn start_command(session: &mut TerminalSession, command: &str) -> Result<(), String> {
    if session.command.is_some() && completion(session).is_none() {
        return Err("terminal session already has a running foreground command".to_string());
    }
    let marker = format!("__CODEWHALE_TERM_{}__", Uuid::new_v4().simple());
    // The command must run in the CURRENT shell — a subshell would discard
    // exactly the state (cd, exports, functions, activated envs) this tool
    // exists to preserve (EXEC-001). The sentinel line is typed after the
    // command; the tty line discipline holds it until the foreground command
    // finishes reading input.
    let wrapped = format!(
        "{command}\n__cw_status=$?; printf '\\n{marker}:%s:%s\\n' \"$__cw_status\" \"$PWD\"\n"
    );
    write_bytes(session, wrapped.as_bytes())?;
    session.command = Some(CommandState { marker });
    session.durable.state = DurableTerminalState::Running;
    session.durable.updated_at = chrono::Utc::now().to_rfc3339();
    session.persist()?;
    Ok(())
}

#[cfg(unix)]
fn write_completion_sentinel(
    session: &TerminalSession,
    marker: &str,
    status: i32,
) -> Result<(), String> {
    let sentinel =
        format!("__cw_status={status}; printf '\\n{marker}:%s:%s\\n' \"$__cw_status\" \"$PWD\"\n");
    write_bytes(session, sentinel.as_bytes())
}

#[cfg(unix)]
#[cfg(test)]
fn wait_session(session: &mut TerminalSession, timeout: Duration) -> (Option<(i32, String)>, bool) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(done) = completion(session) {
            return (Some(done), false);
        }
        if Instant::now() >= deadline {
            return (None, true);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Wait without monopolizing the per-session lock. `terminal/send` and
/// `terminal/cancel` must be able to acquire the lock while a foreground
/// command is active; otherwise interactive input and cancellation deadlock
/// behind the waiter.
#[cfg(unix)]
fn wait_shared_session(
    session: &SharedSession,
    timeout: Duration,
) -> Result<(Option<(i32, String)>, bool), ToolError> {
    let deadline = Instant::now() + timeout;
    loop {
        let done = {
            let session = session.lock().map_err(ToolError::execution_failed)?;
            completion(&session)
        };
        if let Some(done) = done {
            return Ok((Some(done), false));
        }
        if Instant::now() >= deadline {
            return Ok((None, true));
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

/// Interrupt a foreground command and wait until the persistent shell confirms
/// that it is ready again.
///
/// Canonical PTYs may flush queued input when they process ETX. Resubmit the
/// completion sentinel until the shell acknowledges it so a busy host cannot
/// strand the session merely because the one post-interrupt write raced that
/// flush.
#[cfg(unix)]
fn cancel_shared_session(session: &SharedSession) -> Result<(i32, String), ToolError> {
    let marker = {
        let session = session.lock().map_err(ToolError::execution_failed)?;
        if session.command.is_none() || completion(&session).is_some() {
            return Err(ToolError::execution_failed(
                "terminal session has no running foreground command",
            ));
        }
        write_bytes(&session, &[3]).map_err(ToolError::execution_failed)?;
        session
            .command
            .as_ref()
            .expect("running command checked above")
            .marker
            .clone()
    };
    let deadline = Instant::now() + CANCEL_CONFIRM_TIMEOUT;

    loop {
        std::thread::sleep(CANCEL_SENTINEL_RETRY_INTERVAL);
        let session = session.lock().map_err(ToolError::execution_failed)?;
        if let Some(done) = completion(&session) {
            return Ok(done);
        }
        if Instant::now() >= deadline {
            return Err(ToolError::execution_failed(
                "terminal interrupt was sent, but cancellation was not confirmed within 2 seconds",
            ));
        }
        write_completion_sentinel(&session, &marker, 130).map_err(ToolError::execution_failed)?;
    }
}

#[cfg(unix)]
fn session_result(
    session: &mut TerminalSession,
    done: Option<(i32, String)>,
    timed_out: bool,
) -> ToolResult {
    let output = prune_output(&take_output(session));
    let finished = done.is_some();
    let (exit_code, cwd) = done.map_or((None, String::new()), |(code, cwd)| (Some(code), cwd));
    let status = if timed_out {
        "timed_out"
    } else if finished {
        "completed"
    } else {
        "running"
    };
    if !cwd.is_empty() {
        session.durable.last_known_cwd = PathBuf::from(&cwd);
    }
    session.durable.state = if timed_out || !finished {
        DurableTerminalState::Running
    } else if exit_code == Some(0) {
        DurableTerminalState::Idle
    } else if exit_code == Some(130) {
        DurableTerminalState::Canceled
    } else {
        DurableTerminalState::Failed
    };
    session.durable.updated_at = chrono::Utc::now().to_rfc3339();
    let persistence_error = session.persist().err();
    let previous = session.durable.previous.as_deref().map(|record| {
        json!({
            "session_id": record.session_id,
            "state": record.state,
            "last_known_cwd": record.last_known_cwd,
            "updated_at": record.updated_at,
        })
    });
    ToolResult {
        content: output,
        // A successful send while the command is still running is itself a
        // successful tool operation. Completed commands still report their
        // real exit status, and timeouts remain unsuccessful.
        success: !timed_out && (!finished || exit_code == Some(0)),
        metadata: Some(json!({
            "status": status,
            "exit_code": exit_code,
            "cwd": cwd,
            "session_persistent": true,
            "durability": "live shell is process-local; identity and last-known summary persist",
            "terminal_session_id": session.durable.session_id,
            "terminal_state": session.durable.state,
            "state_path": session.durable_path,
            "previous_session": previous,
            "persistence_error": persistence_error,
        })),
    }
}

#[cfg(unix)]
fn session_name(input: &serde_json::Value, required: bool) -> Result<&str, ToolError> {
    match input.get("session").and_then(serde_json::Value::as_str) {
        Some(name) if !name.is_empty() => Ok(name),
        Some(_) => Err(ToolError::execution_failed("session must not be empty")),
        None if required => Err(ToolError::missing_field("session")),
        None => Ok("term-1"),
    }
}

#[cfg(unix)]
fn timeout_secs(input: &serde_json::Value, key: &str) -> Result<Duration, ToolError> {
    Ok(Duration::from_secs(
        optional_u64(input, key, DEFAULT_TIMEOUT_SECS)?.clamp(1, MAX_TIMEOUT_SECS),
    ))
}

fn shell_allowed(context: &ToolContext) -> Result<(), ToolError> {
    if context.shell_policy.allows_shell() {
        Ok(())
    } else {
        Err(ToolError::execution_failed(
            "Shell tools are disabled by the active permission profile.",
        ))
    }
}

#[cfg(not(unix))]
fn unsupported() -> ToolResult {
    ToolResult::error("Stateful terminal sessions are currently supported on Unix only.")
}

macro_rules! terminal_tool_common {
    ($name:literal, $description:literal) => {
        fn name(&self) -> &'static str {
            $name
        }
        fn description(&self) -> &'static str {
            $description
        }
        fn capabilities(&self) -> Vec<ToolCapability> {
            vec![
                ToolCapability::ExecutesCode,
                ToolCapability::RequiresApproval,
            ]
        }
        fn approval_requirement(&self) -> ApprovalRequirement {
            ApprovalRequirement::Required
        }
    };
}

pub struct TerminalRunTool;
#[async_trait]
impl ToolSpec for TerminalRunTool {
    // The schema uses MFJS-unsupported keywords (bounds / nested or root
    // composition), so the strict projection would drop this tool from
    // every Moonshot request. Opt into the explicit strict:false relaxed
    // lane: the original schema ships verbatim behind the object-root
    // proof and local resource budgets (same escape as apply_patch).
    fn strict(&self) -> Option<bool> {
        Some(false)
    }

    terminal_tool_common!(
        "terminal/run",
        "Run a command in a persistent PTY shell session. cd, exports, shell functions, and activated environments persist across calls in this process. Identity and a non-secret last-known summary persist across restarts; prior shells are surfaced as stale/lost and are never reattached. On timeout the wait is abandoned but the command keeps running in the session (use terminal/wait or cancel). (Unix only)"
    );
    fn input_schema(&self) -> serde_json::Value {
        json!({"type":"object","properties":{"command":{"type":"string"},"session":{"type":"string","default":"term-1"},"timeout_secs":{"type":"integer","default":120,"minimum":1,"maximum":600}},"required":["command"]})
    }
    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        shell_allowed(context)?;
        #[cfg(unix)]
        {
            let command = required_str(&input, "command")?.to_string();
            let name = session_name(&input, false)?;
            let timeout = timeout_secs(&input, "timeout_secs")?;
            let access = TerminalAccess::new(name, context).map_err(ToolError::execution_failed)?;
            return tokio::task::spawn_blocking(move || {
                let session = access
                    .get_or_create()
                    .map_err(ToolError::execution_failed)?;
                {
                    let mut session = session.lock().map_err(ToolError::execution_failed)?;
                    start_command(&mut session, &command).map_err(ToolError::execution_failed)?;
                }
                let (done, timed_out) = wait_shared_session(&session, timeout)?;
                let mut session = session.lock().map_err(ToolError::execution_failed)?;
                Ok(session_result(&mut session, done, timed_out))
            })
            .await
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        }
        #[cfg(not(unix))]
        {
            let _ = input;
            Ok(unsupported())
        }
    }
}

pub struct TerminalSendTool;
#[async_trait]
impl ToolSpec for TerminalSendTool {
    // The schema uses MFJS-unsupported keywords (bounds / nested or root
    // composition), so the strict projection would drop this tool from
    // every Moonshot request. Opt into the explicit strict:false relaxed
    // lane: the original schema ships verbatim behind the object-root
    // proof and local resource budgets (same escape as apply_patch).
    fn strict(&self) -> Option<bool> {
        Some(false)
    }

    terminal_tool_common!(
        "terminal/send",
        "Send raw input to a live persistent terminal session. To interrupt the running foreground command use terminal/cancel — raw ETX typed here can flush the queued completion sentinel and leave the session reporting a command that never finishes. A prior-process shell is reported as stale/lost rather than reattached. (Unix only)"
    );
    fn input_schema(&self) -> serde_json::Value {
        json!({"type":"object","properties":{"session":{"type":"string"},"text":{"type":"string"},"wait_ms":{"type":"integer","default":250,"minimum":1,"maximum":60000}},"required":["session","text"]})
    }
    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        shell_allowed(context)?;
        #[cfg(unix)]
        {
            let name = session_name(&input, true)?;
            let text = required_str(&input, "text")?.as_bytes().to_vec();
            let wait =
                Duration::from_millis(optional_u64(&input, "wait_ms", 250)?.clamp(1, 60_000));
            let access = TerminalAccess::new(name, context).map_err(ToolError::execution_failed)?;
            return tokio::task::spawn_blocking(move || {
                let session = access.find().map_err(ToolError::execution_failed)?;
                {
                    let state = session.lock().map_err(ToolError::execution_failed)?;
                    write_bytes(&state, &text).map_err(ToolError::execution_failed)?;
                }
                std::thread::sleep(wait);
                let mut state = session.lock().map_err(ToolError::execution_failed)?;
                let done = completion(&state);
                Ok(session_result(&mut state, done, false))
            })
            .await
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        }
        #[cfg(not(unix))]
        {
            let _ = input;
            Ok(unsupported())
        }
    }
}

pub struct TerminalWaitTool;
#[async_trait]
impl ToolSpec for TerminalWaitTool {
    // The schema uses MFJS-unsupported keywords (bounds / nested or root
    // composition), so the strict projection would drop this tool from
    // every Moonshot request. Opt into the explicit strict:false relaxed
    // lane: the original schema ships verbatim behind the object-root
    // proof and local resource budgets (same escape as apply_patch).
    fn strict(&self) -> Option<bool> {
        Some(false)
    }

    terminal_tool_common!(
        "terminal/wait",
        "Wait for the current foreground command in a live persistent terminal session and return the output produced since the previous call — at most 32KiB per call; if more was produced the middle is omitted in-band and cannot be re-fetched, so poll promptly for chatty commands. A prior-process shell is reported as stale/lost rather than reattached. The session buffer holds at most 512KiB; older bytes are dropped silently. (Unix only)"
    );
    fn input_schema(&self) -> serde_json::Value {
        json!({"type":"object","properties":{"session":{"type":"string"},"timeout_secs":{"type":"integer","default":120,"minimum":1,"maximum":600}},"required":["session"]})
    }
    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        shell_allowed(context)?;
        #[cfg(unix)]
        {
            let name = session_name(&input, true)?;
            let timeout = timeout_secs(&input, "timeout_secs")?;
            let access = TerminalAccess::new(name, context).map_err(ToolError::execution_failed)?;
            return tokio::task::spawn_blocking(move || {
                let session = access.find().map_err(ToolError::execution_failed)?;
                let (done, timed_out) = wait_shared_session(&session, timeout)?;
                let mut session = session.lock().map_err(ToolError::execution_failed)?;
                Ok(session_result(&mut session, done, timed_out))
            })
            .await
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        }
        #[cfg(not(unix))]
        {
            let _ = input;
            Ok(unsupported())
        }
    }
}

pub struct TerminalCancelTool;
#[async_trait]
impl ToolSpec for TerminalCancelTool {
    terminal_tool_common!(
        "terminal/cancel",
        "Interrupt the running foreground command with ETX, resubmitting the completion sentinel until the shell acknowledges. The live terminal session survives and can be reused; its non-secret summary persists. (Unix only)"
    );
    fn input_schema(&self) -> serde_json::Value {
        json!({"type":"object","properties":{"session":{"type":"string"}},"required":["session"]})
    }
    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        shell_allowed(context)?;
        #[cfg(unix)]
        {
            let name = session_name(&input, true)?;
            let access = TerminalAccess::new(name, context).map_err(ToolError::execution_failed)?;
            return tokio::task::spawn_blocking(move || {
                let session = access.find().map_err(ToolError::execution_failed)?;
                let done = cancel_shared_session(&session)?;
                let mut session = session.lock().map_err(ToolError::execution_failed)?;
                let mut result = session_result(&mut session, Some(done), false);
                result.success = true;
                if let Some(metadata) = result.metadata.as_mut() {
                    metadata["status"] = json!("canceled");
                    metadata["canceled"] = json!(true);
                }
                Ok(result)
            })
            .await
            .map_err(|e| ToolError::execution_failed(e.to_string()))?;
        }
        #[cfg(not(unix))]
        {
            let _ = input;
            Ok(unsupported())
        }
    }
}

pub struct TerminalResetTool;
#[async_trait]
impl ToolSpec for TerminalResetTool {
    terminal_tool_common!(
        "terminal/reset",
        "Kill and recreate a persistent terminal session with a fresh environment. This loses live cd, exports, functions, activated environments, and running work while retaining the prior historical summary. (Unix only)"
    );
    fn input_schema(&self) -> serde_json::Value {
        json!({"type":"object","properties":{"session":{"type":"string"}},"required":["session"]})
    }
    async fn execute(
        &self,
        input: serde_json::Value,
        context: &ToolContext,
    ) -> Result<ToolResult, ToolError> {
        shell_allowed(context)?;
        #[cfg(unix)]
        {
            let name = session_name(&input, true)?.to_string();
            let access =
                TerminalAccess::new(&name, context).map_err(ToolError::execution_failed)?;
            return tokio::task::spawn_blocking(move || {
                access.reset().map_err(ToolError::execution_failed)?;
                Ok(ToolResult { content: format!("Reset terminal session '{name}'. Lost shell state and any running command."), success: true, metadata: Some(json!({"session":name,"reset":true,"lost_state":["cwd","environment","functions","activated environments","running command"]})) })
            }).await.map_err(|e| ToolError::execution_failed(e.to_string()))?;
        }
        #[cfg(not(unix))]
        {
            let _ = input;
            Ok(unsupported())
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn full_access(name: &str, workspace: &Path) -> TerminalAccess {
        TerminalAccess::new(
            name,
            &ToolContext::new(workspace)
                .with_elevated_sandbox_policy(SandboxPolicy::DangerFullAccess),
        )
        .unwrap()
    }

    fn fresh(name: &str) -> SharedSession {
        create_session(&full_access(name, Path::new("/tmp"))).unwrap()
    }

    fn run(session: &SharedSession, command: &str, timeout: Duration) -> ToolResult {
        let mut session = session.lock().unwrap();
        start_command(&mut session, command).unwrap();
        let (done, timed_out) = wait_session(&mut session, timeout);
        session_result(&mut session, done, timed_out)
    }

    #[test]
    #[cfg(unix)]
    fn cd_persists_between_runs() {
        let session = fresh("test-cd");
        let _ = run(
            &session,
            "mkdir -p /tmp/cw-term-cd-proof && cd /tmp/cw-term-cd-proof",
            Duration::from_secs(3),
        );
        // A separate run must still be inside the directory — this is the
        // whole point of the stateful session (EXEC-001).
        let result = run(&session, "pwd", Duration::from_secs(3));
        assert!(result.content.contains("cw-term-cd-proof"), "{}", {
            &result.content
        });
    }

    #[test]
    #[cfg(unix)]
    fn export_persists_and_sessions_are_isolated() {
        let one = fresh("test-env-one");
        let two = fresh("test-env-two");
        let _ = run(&one, "export CW_TERM_TEST=present", Duration::from_secs(3));
        assert!(
            run(&one, "printf %s $CW_TERM_TEST", Duration::from_secs(3))
                .content
                .contains("present")
        );
        assert!(
            !run(
                &two,
                "printf %s ${CW_TERM_TEST-unset}",
                Duration::from_secs(3)
            )
            .content
            .contains("present")
        );
    }

    #[test]
    #[cfg(unix)]
    fn reset_replaces_shell_environment() {
        let workspace = tempfile::tempdir().unwrap();
        let access = full_access("test-reset", workspace.path());
        let session = access.get_or_create().unwrap();
        let _ = run(
            &session,
            "export CW_TERM_RESET=present",
            Duration::from_secs(3),
        );
        assert!(
            run(&session, "printf %s $CW_TERM_RESET", Duration::from_secs(3))
                .content
                .contains("present")
        );
        access.reset().unwrap();
        let replacement = access.find().unwrap();
        assert!(
            !run(
                &replacement,
                "printf %s ${CW_TERM_RESET-unset}",
                Duration::from_secs(3)
            )
            .content
            .contains("present")
        );
        access.open_registry().unwrap().remove(&access.key);
    }

    #[test]
    #[cfg(unix)]
    fn timeout_leaves_session_alive() {
        let session = fresh("test-timeout");
        let result = run(
            &session,
            "printf before; sleep 2",
            Duration::from_millis(100),
        );
        assert_eq!(result.metadata.as_ref().unwrap()["status"], "timed_out");
        let result = {
            let mut session_guard = session.lock().unwrap();
            let (done, timed_out) = wait_session(&mut session_guard, Duration::from_secs(3));
            session_result(&mut session_guard, done, timed_out)
        };
        assert_eq!(result.metadata.as_ref().unwrap()["status"], "completed");
        let result = run(&session, "printf after", Duration::from_secs(3));
        assert!(result.content.contains("after"));
    }

    #[test]
    #[cfg(unix)]
    fn cancel_interrupts_sleep_and_session_survives() {
        let session = fresh("test-cancel");
        let worker = Arc::clone(&session);
        {
            let mut guard = worker.lock().unwrap();
            start_command(&mut guard, "sleep 10").unwrap();
        }
        let handle = std::thread::spawn(move || {
            let (done, timed_out) = wait_shared_session(&worker, Duration::from_secs(30)).unwrap();
            let mut guard = worker.lock().unwrap();
            session_result(&mut guard, done, timed_out)
        });
        std::thread::sleep(Duration::from_millis(150));
        let done = cancel_shared_session(&session).unwrap();
        let result = handle.join().unwrap();
        assert_eq!(done.0, 130);
        assert_eq!(result.metadata.as_ref().unwrap()["exit_code"], 130);
        assert!(
            run(&session, "printf alive", Duration::from_secs(3))
                .content
                .contains("alive")
        );
    }

    #[test]
    fn narrowed_posture_without_a_backend_fails_closed() {
        assert!(pty_lacks_required_sandbox(
            &crate::sandbox::SandboxPolicy::ReadOnly,
            crate::sandbox::SandboxType::None,
        ));
        assert!(!pty_lacks_required_sandbox(
            &crate::sandbox::SandboxPolicy::DangerFullAccess,
            crate::sandbox::SandboxType::None,
        ));
    }

    #[test]
    fn full_access_prepares_an_unsandboxed_pty() {
        let prepared = prepare_pty_shell(
            &ShellManager::new(PathBuf::from("/tmp")),
            "/bin/sh",
            Path::new("/tmp"),
            SandboxPolicy::DangerFullAccess,
        )
        .expect("full access may start a PTY");
        assert_eq!(prepared.sandbox_type, SandboxType::None);
        assert_eq!(prepared.command[0], "/bin/sh");
        assert_eq!(prepared.command[1], "-i");
    }

    #[test]
    #[cfg(unix)]
    fn session_names_are_scoped_to_workspace() {
        let first_workspace = tempfile::tempdir().unwrap();
        let second_workspace = tempfile::tempdir().unwrap();
        let first_access = full_access("shared-name", first_workspace.path());
        let second_access = full_access("shared-name", second_workspace.path());
        let first = first_access.get_or_create().unwrap();
        let second = second_access.get_or_create().unwrap();
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(first_access.find().is_ok());
        assert!(second_access.find().is_ok());
        assert!(
            full_access("shared-name", Path::new("/tmp"))
                .find()
                .is_err()
        );
        for access in [&first_access, &second_access] {
            access.open_registry().unwrap().remove(&access.key);
        }
    }

    #[test]
    #[cfg(unix)]
    fn durable_summary_marks_prior_process_shell_stale_and_preserves_history() {
        let workspace = tempfile::tempdir().unwrap();
        let canonical_workspace = workspace.path().canonicalize().unwrap();
        let name = format!("restart-proof-{}", Uuid::new_v4());
        let access = full_access(&name, workspace.path());
        let first = access.get_or_create().unwrap();
        let first_record = first.lock().unwrap().durable.clone();
        assert_eq!(first_record.state, DurableTerminalState::Idle);
        assert_eq!(first_record.last_known_cwd, canonical_workspace);
        assert!(!first_record.session_id.is_empty());

        // Removing only the process-local registry entry models a restart.
        // The durable record remains, but cannot be used to reattach.
        access.open_registry().unwrap().remove(&access.key);
        drop(first);
        let stale = match access.find() {
            Ok(_) => panic!("persisted session must not be reattached"),
            Err(error) => error,
        };
        assert!(stale.contains("stale/lost"), "{stale}");
        assert!(stale.contains("start a replacement"), "{stale}");

        let replacement = create_session(&access).unwrap();
        let replacement = replacement.lock().unwrap();
        assert_ne!(replacement.durable.session_id, first_record.session_id);
        let previous = replacement.durable.previous.as_deref().unwrap();
        assert_eq!(previous.session_id, first_record.session_id);
        assert_eq!(previous.state, DurableTerminalState::StaleLost);
        assert_eq!(previous.last_known_cwd, canonical_workspace);
        assert_ne!(replacement.durable.runtime_nonce, "");
    }

    #[test]
    #[cfg(unix)]
    fn output_is_capped_with_notice() {
        let session = fresh("test-output-cap");
        let result = run(&session, "yes x | head -n 100000", Duration::from_secs(3));
        assert!(result.content.len() <= OUTPUT_LIMIT + 100);
        assert!(result.content.contains("output truncated"));
    }

    #[test]
    #[cfg(unix)]
    fn prune_output_keeps_a_real_tail_not_just_the_last_character() {
        // The kept tail is the point of head+tail pruning: failures print at
        // the end, so a regression that preserves only one character (a
        // reverse scan finds the final boundary trivially) must fail here.
        let payload = format!("{}{}", "h".repeat(OUTPUT_LIMIT), "TAIL-MARKER\n".repeat(10));
        let pruned = prune_output(&payload);
        assert!(pruned.contains("output truncated"));
        // A generous suffix of the original survives — not a lone character.
        let kept_tail = pruned.rsplit("…\n").next().unwrap_or("");
        assert!(
            kept_tail.contains("TAIL-MARKER"),
            "the pruned output must keep actual tail content: {kept_tail:?}"
        );
        assert!(
            kept_tail.len() > OUTPUT_LIMIT / 10,
            "the kept tail must be a real window (~2/3 of the cap), got {len} bytes",
            len = kept_tail.len()
        );
    }

    #[test]
    fn forkguard_owned_interactive_terminal_closes_with_its_host_session() {
        use super::super::shell::new_owned_terminal_shell_manager;

        let workspace = tempfile::tempdir().unwrap();
        let authorized = Arc::new(AtomicBool::new(true));
        let grant = Arc::clone(&authorized);
        let host =
            new_owned_terminal_shell_manager(workspace.path().into(), "owned-session", move || {
                grant.load(Ordering::Acquire)
            });
        let context = ToolContext::new(workspace.path())
            .with_shell_manager(host.clone())
            .with_state_namespace("owned-session")
            .with_elevated_sandbox_policy(SandboxPolicy::DangerFullAccess);
        let owned = TerminalAccess::new("fixture", &context).unwrap();
        let terminal = owned.get_or_create().unwrap();
        let ordinary = full_access("fixture", workspace.path());
        let other = ordinary.get_or_create().unwrap();
        assert!(!Arc::ptr_eq(&terminal, &other));
        assert!(run(&terminal, "printf ready", Duration::from_secs(3)).success);
        assert!(
            host.lock()
                .unwrap()
                .kill_running_for_session("owned-session")
                .is_ok()
        );
        assert!(owned.find().is_ok());

        assert!(
            run(
                &terminal,
                "(sleep 2; printf completed > late-output.txt) & printf ready",
                Duration::from_secs(1),
            )
            .success
        );
        authorized.store(false, Ordering::Release);
        assert!(owned.get_or_create().is_err());
        host.lock().unwrap().close_owned_terminals().unwrap();
        assert!(terminal.lock().is_err());
        assert!(terminal.process.lock().unwrap().child.is_none());
        assert!(!workspace.path().join("late-output.txt").exists());
        assert!(ordinary.find().is_ok());
        let owned_state = durable_path("fixture", workspace.path(), Some("owned-session")).unwrap();
        assert!(owned_state.is_file());
        ordinary.reset().unwrap();
        ordinary.open_registry().unwrap().remove(&ordinary.key);
    }

    #[test]
    #[cfg(any(
        target_os = "macos",
        all(target_os = "linux", not(target_env = "ohos"))
    ))]
    fn forkguard_persistent_terminal_inherits_shell_manager_read_masks() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path().canonicalize().unwrap();
        let protected = root.join(".codewhale-test-terminal-sessions");
        let context = ToolContext::new(&root).with_elevated_sandbox_policy(SandboxPolicy::ReadOnly);
        {
            let mut manager = context.shell_manager.lock().unwrap();
            manager.set_prefer_bwrap(true);
            manager.set_denied_read_subpaths(vec![protected.clone()]);
            if manager.configured_sandbox_type().is_none() {
                return;
            }
        }
        assert!(!protected.exists());
        let first = TerminalAccess::new("fixture", &context).unwrap();
        assert_eq!(first.durable_path.parent(), Some(protected.as_path()));
        assert_ne!(first.launch.sandbox_type, SandboxType::None);
        assert!(
            first
                .launch
                .command
                .iter()
                .any(|arg| arg.contains(protected.to_str().unwrap()))
        );
        let later = TerminalAccess::new("fixture", &context).unwrap();
        assert_eq!(first.launch.command, later.launch.command);
    }
}
