#![allow(dead_code)]

//! Sandbox module for secure command execution.
//!
//! This module provides sandboxing capabilities for shell commands executed by
//! CodeWhale. Sandboxing restricts what system resources a command can access,
//! preventing accidental or malicious damage to the system.
//!
//! # Platform Support
//!
//! - **macOS**: Uses Seatbelt (`sandbox-exec`) when the runtime probe succeeds
//! - **Linux**: Uses bubblewrap only when the user opts in and `/usr/bin/bwrap`
//!   is executable. The seccomp helper is not wired into child execution and
//!   therefore is not advertised.
//! - **OpenHarmony**: No local Linux sandbox is advertised. Bubblewrap,
//!   seccomp, and Linux `prctl` hardening are gated out under `target_env =
//!   "ohos"`.
//! - **Windows**: No OS sandbox is advertised yet. The planned first helper
//!   contract is process-tree containment only via a Windows Job Object; it
//!   must not claim filesystem, network, registry, or AppContainer isolation.
//!
//! # Usage
//!
//! ```rust,ignore
//! use sandbox::{SandboxManager, CommandSpec, SandboxPolicy};
//!
//! let manager = SandboxManager::new();
//! let spec = CommandSpec::shell("ls -la", PathBuf::from("."), Duration::from_secs(30))
//!     .with_policy(SandboxPolicy::default());
//!
//! let exec_env = manager.prepare(&spec);
//! // exec_env.command now contains the sandboxed command
//! ```

pub mod backend;
pub mod opensandbox;
pub mod policy;
pub mod process_hardening;
pub mod read_guard;

#[cfg(target_os = "macos")]
pub mod seatbelt;

#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
pub mod seccomp;

#[cfg(all(target_os = "linux", not(target_env = "ohos")))]
pub mod bwrap;

#[cfg(target_os = "windows")]
pub mod windows;

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

pub use policy::SandboxPolicy;

/// Public OS-sandbox capability labels consumed by the website facts
/// generator. Keep this list limited to wrappers that the command execution
/// path can actually select and apply.
#[allow(dead_code)]
// EXTERNAL CONTRACT — zero Rust references by design: the website's docs
// drift gate parses this const out of the source text (web/lib/facts-drift.ts
// and web/scripts/facts-lib.mjs match the literal declaration). Deleting or
// renaming it silently breaks that gate.
pub const PUBLIC_SANDBOX_BACKENDS: &[&str] = &[
    "seatbelt (macOS, when available)",
    "bubblewrap (Linux, opt-in when installed)",
];

/// Specification for a command to be executed, potentially within a sandbox.
///
/// This struct captures all the information needed to execute a command:
/// the program and arguments, working directory, environment variables,
/// timeout, and sandbox policy.
#[derive(Debug, Clone)]
pub struct CommandSpec {
    /// The program to execute (e.g., "sh", "python", "cargo").
    pub program: String,

    /// Arguments to pass to the program.
    pub args: Vec<String>,

    /// Working directory for the command.
    pub cwd: PathBuf,

    /// Additional environment variables to set.
    pub env: HashMap<String, String>,

    /// Maximum execution time before the command is killed.
    pub timeout: Duration,

    /// Sandbox policy controlling resource access.
    pub sandbox_policy: SandboxPolicy,

    /// Optional justification for why this command needs to run.
    /// Used for logging and audit purposes.
    pub justification: Option<String>,

    /// The shell command exactly as requested, before the dispatcher adds
    /// shell-specific wrapping (encoding prefixes, exit-code capture, temp
    /// `-File` scripts). Authoritative for display; `None` for specs built
    /// directly from a program + args.
    pub requested_command: Option<String>,
}

impl CommandSpec {
    /// Create a `CommandSpec` for running a shell command via the platform shell.
    pub fn shell(command: &str, cwd: PathBuf, timeout: Duration) -> Self {
        let dispatcher = crate::shell_dispatcher::global_dispatcher();

        #[cfg(windows)]
        let (program, args) = {
            let cmd = Self::windows_shell_text(dispatcher.kind(), command);
            dispatcher.build_command_parts(&cmd)
        };
        #[cfg(not(windows))]
        let (program, args) = dispatcher.build_command_parts(command);

        Self::from_shell_parts(program, args, cwd, timeout, command)
    }

    /// Like [`CommandSpec::shell`], but forces the PowerShell
    /// `-EncodedCommand` form: the script travels as a UTF-16LE base64
    /// argument instead of a temp `.ps1`, so the Windows execution policy
    /// (which governs script files) cannot refuse it and no quoting or BOM
    /// handling is involved. Returns `None` when the detected shell is not
    /// PowerShell or when the encoded payload cannot fit a Windows command
    /// line, and the caller then keeps the original invocation.
    pub fn powershell_encoded_shell(
        command: &str,
        cwd: PathBuf,
        timeout: Duration,
    ) -> Option<Self> {
        let dispatcher = crate::shell_dispatcher::global_dispatcher();

        #[cfg(windows)]
        let cmd = Self::windows_shell_text(dispatcher.kind(), command);
        #[cfg(not(windows))]
        let cmd = command.to_string();

        let (program, args) = dispatcher.build_powershell_encoded_parts(&cmd)?;
        Some(Self::from_shell_parts(program, args, cwd, timeout, command))
    }

    /// The exact command text the platform shell receives. Both shell
    /// constructors must agree on it: cmd.exe needs `chcp` while PowerShell
    /// sets the console output encoding directly (issue #982). The prefix
    /// keys on the PowerShell *family*, not on the two detected variants, so a
    /// custom PowerShell path (accepted by `is_powershell`) keeps the UTF-8
    /// output contract on both the normal and the encoded retry path.
    #[cfg(windows)]
    fn windows_shell_text(kind: &crate::shell_dispatcher::ShellKind, command: &str) -> String {
        if kind.is_powershell() {
            format!("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; {command}")
        } else if matches!(kind, crate::shell_dispatcher::ShellKind::Cmd) {
            format!("chcp 65001 >NUL & {command}")
        } else {
            command.to_string()
        }
    }

    /// Shared construction for both shell forms, so the two cannot drift on the
    /// default env, the policy slot, or the displayed command.
    fn from_shell_parts(
        program: String,
        args: Vec<String>,
        cwd: PathBuf,
        timeout: Duration,
        requested_command: &str,
    ) -> Self {
        let env = {
            #[cfg(windows)]
            {
                windows_shell_default_env()
            }
            #[cfg(not(windows))]
            {
                HashMap::new()
            }
        };

        Self {
            program,
            args,
            cwd,
            env,
            timeout,
            sandbox_policy: SandboxPolicy::default(),
            justification: None,
            requested_command: Some(requested_command.to_string()),
        }
    }

    /// Create a `CommandSpec` for running a program directly.
    pub fn program(program: &str, args: Vec<String>, cwd: PathBuf, timeout: Duration) -> Self {
        Self {
            program: program.to_string(),
            args,
            cwd,
            env: HashMap::new(),
            timeout,
            sandbox_policy: SandboxPolicy::default(),
            justification: None,
            requested_command: None,
        }
    }

    /// Set the sandbox policy for this command.
    pub fn with_policy(mut self, policy: SandboxPolicy) -> Self {
        self.sandbox_policy = policy;
        self
    }

    /// Add environment variables without discarding shell defaults.
    pub fn with_env(mut self, env: HashMap<String, String>) -> Self {
        for (key, value) in env {
            self = self.with_env_var(&key, &value);
        }
        self
    }

    /// Add a single environment variable.
    pub fn with_env_var(mut self, key: &str, value: &str) -> Self {
        // Windows environment names are case-insensitive. Remove an earlier
        // spelling so the override cannot depend on HashMap iteration order.
        #[cfg(windows)]
        self.env
            .retain(|existing, _| !existing.eq_ignore_ascii_case(key));
        self.env.insert(key.to_string(), value.to_string());
        self
    }

    /// Set a justification for this command (for logging/audit).
    pub fn with_justification(mut self, justification: &str) -> Self {
        self.justification = Some(justification.to_string());
        self
    }

    /// Get the original command as a single string (for display).
    pub fn display_command(&self) -> String {
        if let Some(requested) = &self.requested_command {
            return requested.clone();
        }
        if self.args.len() == 2
            && self.args[0] == "-c"
            && matches!(
                self.program.as_str(),
                "sh" | "bash" | "/bin/sh" | "/bin/bash" | "/usr/bin/sh" | "/usr/bin/bash"
            )
        {
            // For shell commands, show the actual command
            self.args[1].clone()
        } else if self.args.len() == 2
            && self.args[0] == "-c"
            && !self.program.eq_ignore_ascii_case("cmd")
            && !self.program.eq_ignore_ascii_case("pwsh")
            && !self.program.eq_ignore_ascii_case("pwsh.exe")
            && !self.program.eq_ignore_ascii_case("powershell")
            && !self.program.eq_ignore_ascii_case("powershell.exe")
        {
            self.args[1].clone()
        } else if self.program.eq_ignore_ascii_case("cmd")
            && self.args.len() == 2
            && self.args[0].eq_ignore_ascii_case("/C")
        {
            // Strip the `chcp 65001 >NUL & ` prefix we add on Windows for
            // UTF-8 output (issue #982).
            let raw = &self.args[1];
            raw.strip_prefix("chcp 65001 >NUL & ")
                .unwrap_or(raw)
                .to_string()
        } else if {
            let program = self.program.to_ascii_lowercase();
            program == "pwsh"
                || program == "pwsh.exe"
                || program == "powershell"
                || program == "powershell.exe"
        } && self.args.len() >= 3
            && self.args[0].eq_ignore_ascii_case("-NoProfile")
            && self.args[1].eq_ignore_ascii_case("-Command")
        {
            // Strip the PowerShell encoding prefix.
            let raw = &self.args[2];
            raw.strip_prefix("[Console]::OutputEncoding = [System.Text.Encoding]::UTF8; ")
                .unwrap_or(raw)
                .to_string()
        } else {
            // For other commands, join program and args
            let mut parts = vec![self.program.clone()];
            parts.extend(self.args.clone());
            parts.join(" ")
        }
    }
}

fn windows_shell_default_env() -> HashMap<String, String> {
    HashMap::from([("PYTHONIOENCODING".to_string(), "utf-8".to_string())])
}

/// The type of sandbox being used for execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SandboxType {
    /// No sandboxing - command runs with full permissions.
    #[default]
    None,

    /// macOS Seatbelt (sandbox-exec) sandboxing.
    #[cfg(target_os = "macos")]
    MacosSeatbelt,

    /// Linux bubblewrap namespace sandboxing.
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    LinuxBubblewrap,

    /// Windows process-containment helper.
    ///
    /// Not advertised until a helper enforces Job Object cleanup. This does
    /// not imply filesystem, network, registry, or AppContainer isolation.
    #[cfg(target_os = "windows")]
    Windows,
}

impl std::fmt::Display for SandboxType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SandboxType::None => write!(f, "none"),
            #[cfg(target_os = "macos")]
            SandboxType::MacosSeatbelt => write!(f, "macos-seatbelt"),
            #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
            SandboxType::LinuxBubblewrap => write!(f, "linux-bwrap"),
            #[cfg(target_os = "windows")]
            SandboxType::Windows => write!(f, "windows-sandbox"),
        }
    }
}

/// The execution environment after sandbox transformation.
///
/// This contains the actual command to run (which may include sandbox wrapper
/// commands) and all necessary environment configuration.
#[derive(Debug)]
pub struct ExecEnv {
    /// The full command to execute (may include sandbox wrapper).
    pub command: Vec<String>,

    /// Working directory for execution.
    pub cwd: PathBuf,

    /// Environment variables to set.
    pub env: HashMap<String, String>,

    /// Timeout for the command.
    pub timeout: Duration,

    /// The type of sandbox being used.
    pub sandbox_type: SandboxType,

    /// The original policy (for reference).
    pub policy: SandboxPolicy,
}

impl ExecEnv {
    /// Get the program to execute (first element of command).
    pub fn program(&self) -> &str {
        self.command
            .first()
            .map_or("sh", std::string::String::as_str)
    }

    /// Get the arguments (all elements after the first).
    pub fn args(&self) -> &[String] {
        if self.command.len() > 1 {
            &self.command[1..]
        } else {
            &[]
        }
    }

    /// Check if this execution is sandboxed.
    pub fn is_sandboxed(&self) -> bool {
        !matches!(self.sandbox_type, SandboxType::None)
    }
}

/// Detect what sandbox technology is available on the current platform.
pub fn get_platform_sandbox() -> Option<SandboxType> {
    get_platform_sandbox_with_bwrap_preference(false)
}

/// Detect the sandbox wrapper the configured command path can actually use.
///
/// Linux bubblewrap is deliberately opt-in. Source-only sandbox prototypes do
/// not make commands sandboxed unless the child launch path applies them.
pub fn get_platform_sandbox_with_bwrap_preference(prefer_bwrap: bool) -> Option<SandboxType> {
    #[cfg(target_os = "macos")]
    {
        if seatbelt::is_available() {
            return Some(SandboxType::MacosSeatbelt);
        }
    }

    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    {
        if prefer_bwrap && bwrap::is_available() {
            return Some(SandboxType::LinuxBubblewrap);
        }
    }

    #[cfg(not(all(target_os = "linux", not(target_env = "ohos"))))]
    let _ = prefer_bwrap;

    #[cfg(target_os = "windows")]
    {
        if windows::is_available() {
            return Some(SandboxType::Windows);
        }
    }

    None
}

/// Check if sandboxing is available on this platform.
pub fn is_sandbox_available() -> bool {
    get_platform_sandbox().is_some()
}

/// Manager for sandbox operations.
///
/// User-configured bwrap bind-mount extensions (#5410).
///
/// The default `--ro-bind / /` already exposes the host filesystem
/// read-only, so extra read-only roots are rarely needed; they exist for
/// setups where a policy or a future default narrows the root bind. Device
/// roots cover host device nodes that must stay writable (e.g. `/dev/null`
/// for redirection) — under a read-only root bind `open(O_WRONLY)` on such
/// nodes fails with `EROFS`, which is the original #5410 report.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BwrapMountExtensions {
    /// Extra host paths to bind read-only inside the sandbox. Non-existent
    /// or non-directory paths are skipped silently (same rule as writable
    /// roots — a sandbox must never fail to start because config went
    /// stale).
    pub read_only_roots: Vec<PathBuf>,
    /// Host device-node paths to bind read-write (e.g. `/dev/null`).
    /// Non-existent paths are skipped; paths that exist but are not
    /// character/block devices are skipped too — this key must never become
    /// a general writable-root escape hatch.
    pub device_roots: Vec<PathBuf>,
}

impl BwrapMountExtensions {
    /// Resolve configured paths against the live filesystem, returning
    /// `(read_only_mounts, device_mounts)` as canonical paths that exist and
    /// satisfy each key's constraints. The bwrap module only exists on
    /// Linux, so the resolution inlines the same two checks its
    /// `existing_directory` performs (canonicalize + is_dir) — the type is
    /// carried on every platform because `SandboxManager` is.
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    fn resolve(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        let read_only = self
            .read_only_roots
            .iter()
            .filter_map(|path| bwrap::existing_directory_shim(path))
            .filter(|path| path != std::path::Path::new("/"))
            .collect();
        let devices = self
            .device_roots
            .iter()
            .filter_map(|path| {
                let canonical = path.canonicalize().ok()?;
                let meta = std::fs::metadata(&canonical).ok()?;
                use std::os::unix::fs::FileTypeExt;
                let file_type = meta.file_type();
                (file_type.is_char_device() || file_type.is_block_device()).then_some(canonical)
            })
            .collect();
        (read_only, devices)
    }

    /// Same resolution on non-Linux platforms, where the sandbox manager
    /// carries the type but never uses it: there is no bwrap to build a
    /// command for, so the extension lists resolve empty rather than doing
    /// filesystem work whose result would be discarded.
    #[cfg(not(all(target_os = "linux", not(target_env = "ohos"))))]
    fn resolve(&self) -> (Vec<PathBuf>, Vec<PathBuf>) {
        (Vec::new(), Vec::new())
    }
}

/// Expand a leading `~` or `~/` to the user's home directory. Paths without
/// the prefix (and any path when no home directory is resolvable) pass
/// through unchanged.
fn expand_home_prefix(path: PathBuf) -> PathBuf {
    let Some(text) = path.to_str() else {
        return path;
    };
    if text == "~" {
        return dirs::home_dir().unwrap_or(path);
    }
    if let Some(rest) = text.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    path
}

/// The `SandboxManager` is responsible for:
/// - Detecting available sandbox technologies
/// - Transforming `CommandSpecs` into sandboxed `ExecEnvs`
/// - Detecting sandbox denials from command output
#[derive(Debug, Default)]
pub struct SandboxManager {
    /// Cached sandbox availability check.
    sandbox_available: Option<bool>,

    /// Force a specific sandbox type (for testing).
    #[allow(dead_code)]
    forced_sandbox: Option<SandboxType>,

    /// When true and bwrap is executable on Linux, route commands through
    /// bubblewrap (#2184).
    prefer_bwrap: bool,

    /// User-configured bwrap bind-mount extensions (#5410): extra
    /// read-only roots and writable device nodes.
    bwrap_extensions: BwrapMountExtensions,

    /// Opt-in read deny-list (S1, #5568): paths sandboxed commands must not
    /// be able to read even though the sandbox otherwise grants full-disk
    /// read (Seatbelt appends last-match-wins deny rules; bubblewrap masks
    /// each path). Empty by default — today's behavior unchanged.
    denied_read_subpaths: Vec<PathBuf>,
}

impl SandboxManager {
    /// Create a new `SandboxManager`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a new `SandboxManager` with bwrap preference (#2184).
    ///
    /// When `prefer_bwrap` is true and `/usr/bin/bwrap` is executable on Linux,
    /// exec_shell commands will be routed through bubblewrap.
    pub fn with_bwrap_preference(prefer_bwrap: bool) -> Self {
        Self {
            prefer_bwrap,
            ..Self::default()
        }
    }

    /// Set the bwrap preference (#2184).
    pub fn set_prefer_bwrap(&mut self, prefer: bool) {
        self.prefer_bwrap = prefer;
        self.sandbox_available = None;
    }

    /// Set user-configured bwrap mount extensions (#5410): extra read-only
    /// roots and writable device nodes such as `/dev/null`.
    pub fn set_bwrap_extensions(&mut self, extensions: BwrapMountExtensions) {
        self.bwrap_extensions = extensions;
    }

    /// Extend the opt-in read deny-list (S1, #5568) with additional paths,
    /// preserving any previously installed masks.
    pub fn extend_denied_read_subpaths(&mut self, paths: Vec<PathBuf>) {
        let mut merged = self.denied_read_subpaths.clone();
        merged.extend(paths);
        self.set_denied_read_subpaths(merged);
    }

    /// Set the opt-in read deny-list (S1, #5568). A leading `~` in a path
    /// expands to the user's home directory here, and each existing path is
    /// ALSO recorded in canonicalized form when that differs: macOS Seatbelt
    /// matches the kernel-resolved path, so a rule written against
    /// `/var/...` alone never fires for the real `/private/var/...` file —
    /// the deny must name both spellings to actually deny.
    pub fn set_denied_read_subpaths(&mut self, paths: Vec<PathBuf>) {
        let mut resolved: Vec<PathBuf> = Vec::with_capacity(paths.len());
        for path in paths.into_iter().map(expand_home_prefix) {
            if let Ok(canonical) = std::fs::canonicalize(&path)
                && canonical != path
                && !resolved.contains(&canonical)
            {
                resolved.push(canonical);
            }
            if !resolved.contains(&path) {
                resolved.push(path);
            }
        }
        self.denied_read_subpaths = resolved;
    }

    /// Test-only view of the resolved deny-list (post home-expansion and
    /// canonicalization).
    #[cfg(test)]
    pub fn denied_read_subpaths_for_test(&self) -> &[PathBuf] {
        &self.denied_read_subpaths
    }

    /// Check if sandboxing is available.
    pub fn is_available(&mut self) -> bool {
        if let Some(available) = self.sandbox_available {
            return available;
        }

        let available = self.configured_sandbox().is_some();
        self.sandbox_available = Some(available);
        available
    }

    /// Return the wrapper this manager is configured and able to apply.
    pub fn configured_sandbox(&self) -> Option<SandboxType> {
        get_platform_sandbox_with_bwrap_preference(self.prefer_bwrap)
    }

    /// Select the appropriate sandbox type for the given policy.
    pub fn select_sandbox(&self, policy: &SandboxPolicy) -> SandboxType {
        // If the policy doesn't want sandboxing, return None
        if !policy.should_sandbox() {
            return SandboxType::None;
        }

        // Check for forced sandbox (testing)
        if let Some(forced) = self.forced_sandbox {
            return forced;
        }

        self.configured_sandbox().unwrap_or(SandboxType::None)
    }

    /// Transform a `CommandSpec` into a sandboxed `ExecEnv`.
    ///
    /// This is the main entry point for sandboxing. It takes a command
    /// specification and returns the actual command to run, which may
    /// include sandbox wrapper commands.
    pub fn prepare(&self, spec: &CommandSpec) -> ExecEnv {
        let sandbox_type = self.select_sandbox(&spec.sandbox_policy);

        match sandbox_type {
            SandboxType::None => Self::prepare_unsandboxed(spec),

            #[cfg(target_os = "macos")]
            SandboxType::MacosSeatbelt => self.prepare_seatbelt(spec),

            #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
            SandboxType::LinuxBubblewrap => self.prepare_bwrap(spec),

            #[cfg(target_os = "windows")]
            SandboxType::Windows => Self::prepare_windows(spec),
        }
    }

    /// Check the prepared launch, since a policy can fall back to an unwrapped
    /// process and bubblewrap can skip a directory that does not yet exist.
    pub(crate) fn protects_read_directories(&self, env: &ExecEnv, directories: &[PathBuf]) -> bool {
        let canonical =
            |path: &std::path::Path| crate::sandbox::read_guard::canonicalize_for_check(path);
        let denied_matches = |path: &std::path::Path| {
            let resolved = canonical(path);
            self.denied_read_subpaths
                .iter()
                .any(|denied| denied == path || canonical(denied) == resolved)
        };
        if directories.is_empty()
            // Non-UTF-8 paths cannot be expressed losslessly in the OS
            // wrapper's string command line; never claim the wrapper masks
            // them so the shell's parsed operand gate still applies.
            || directories.iter().any(|path| path.to_str().is_none())
            || !directories.iter().all(|path| denied_matches(path))
        {
            return false;
        }
        match env.sandbox_type {
            #[cfg(target_os = "macos")]
            SandboxType::MacosSeatbelt => true,
            #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
            SandboxType::LinuxBubblewrap => directories.iter().all(|path| {
                let resolved = canonical(path);
                let Ok(metadata) = std::fs::metadata(&resolved) else {
                    // Bubblewrap emits no mask for a path that does not exist
                    // yet, so this launch has not actually protected it; leave
                    // the predicate false so the caller's operand gate still
                    // applies and a path materialized before spawn stays
                    // enforced.
                    return false;
                };
                if metadata.is_dir() {
                    env.command
                        .windows(2)
                        .take_while(|args| args[0] != "--")
                        .any(|args| {
                            args[0] == "--tmpfs"
                                && canonical(std::path::Path::new(&args[1])) == resolved
                        })
                } else {
                    env.command
                        .windows(3)
                        .take_while(|args| args[0] != "--")
                        .any(|args| {
                            args[0] == "--ro-bind"
                                && args[1] == "/dev/null"
                                && canonical(std::path::Path::new(&args[2])) == resolved
                        })
                }
            }),
            _ => false,
        }
    }

    /// Prepare an unsandboxed execution environment.
    fn prepare_unsandboxed(spec: &CommandSpec) -> ExecEnv {
        let mut command = vec![spec.program.clone()];
        command.extend(spec.args.clone());

        ExecEnv {
            command,
            cwd: spec.cwd.clone(),
            env: spec.env.clone(),
            timeout: spec.timeout,
            sandbox_type: SandboxType::None,
            policy: spec.sandbox_policy.clone(),
        }
    }

    /// Prepare a Seatbelt-sandboxed execution environment (macOS).
    #[cfg(target_os = "macos")]
    fn prepare_seatbelt(&self, spec: &CommandSpec) -> ExecEnv {
        // Build the original command
        let mut original_command = vec![spec.program.clone()];
        original_command.extend(spec.args.clone());

        // Generate sandbox-exec arguments
        let seatbelt_args = seatbelt::create_seatbelt_args(
            original_command,
            &spec.sandbox_policy,
            &spec.cwd,
            &self.denied_read_subpaths,
        );

        // Prepend sandbox-exec to the command
        let mut command = vec![seatbelt::SANDBOX_EXEC_PATH.to_string()];
        command.extend(seatbelt_args);

        // Add sandbox indicator to environment
        let mut env = spec.env.clone();
        env.insert("CODEWHALE_SANDBOX".to_string(), "seatbelt".to_string());
        env.insert("DEEPSEEK_SANDBOX".to_string(), "seatbelt".to_string());

        ExecEnv {
            command,
            cwd: spec.cwd.clone(),
            env,
            timeout: spec.timeout,
            sandbox_type: SandboxType::MacosSeatbelt,
            policy: spec.sandbox_policy.clone(),
        }
    }

    /// Prepare a bubblewrap-sandboxed execution environment (Linux).
    ///
    /// Carries the standard container trio `--dev /dev`, `--proc /proc`,
    /// `--tmpfs /tmp` (#5410): without a private `/dev`, host device nodes
    /// inherited through the read-only root bind reject `open(O_WRONLY)`
    /// with `EROFS` — `foo >/dev/null` was the original report — and
    /// without `/proc`, toolchains that read process tables misbehave.
    /// `/tmp` is writable-but-isolated (tmpfs) so linkers and test
    /// harnesses have scratch space without widening the filesystem
    /// policy. User-configured extensions (extra read-only roots,
    /// writable device nodes) apply after the defaults.
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    fn prepare_bwrap(&self, spec: &CommandSpec) -> ExecEnv {
        let writable_roots = spec.sandbox_policy.get_writable_roots(&spec.cwd);
        let command = bwrap::build_bwrap_command(
            &spec.cwd,
            &spec.program,
            &spec.args,
            &writable_roots,
            spec.sandbox_policy.has_network_access(),
            &self.bwrap_extensions,
            &self.denied_read_subpaths,
        );

        let mut env = spec.env.clone();
        env.insert("CODEWHALE_SANDBOX".to_string(), "bwrap".to_string());
        env.insert("DEEPSEEK_SANDBOX".to_string(), "bwrap".to_string());

        ExecEnv {
            command,
            cwd: spec.cwd.clone(),
            env,
            timeout: spec.timeout,
            sandbox_type: SandboxType::LinuxBubblewrap,
            policy: spec.sandbox_policy.clone(),
        }
    }

    /// Prepare a Windows helper execution environment.
    ///
    /// Windows support is currently not advertised by `get_platform_sandbox`.
    /// This branch only exists for forced tests and future helper wiring.
    /// The first supported helper contract is process-tree containment only;
    /// it must not be presented as filesystem or network isolation.
    #[cfg(target_os = "windows")]
    fn prepare_windows(spec: &CommandSpec) -> ExecEnv {
        let mut command = vec![spec.program.clone()];
        command.extend(spec.args.clone());

        let mut env = spec.env.clone();
        let kind = windows::select_best_kind(&spec.sandbox_policy, &spec.cwd);
        env.insert("CODEWHALE_SANDBOX".to_string(), format!("windows:{kind}"));
        env.insert("DEEPSEEK_SANDBOX".to_string(), format!("windows:{kind}"));
        if !spec.sandbox_policy.has_network_access() {
            env.insert(
                "CODEWHALE_SANDBOX_BLOCK_NETWORK".to_string(),
                "1".to_string(),
            );
            env.insert(
                "DEEPSEEK_SANDBOX_BLOCK_NETWORK".to_string(),
                "1".to_string(),
            );
        }

        ExecEnv {
            command,
            cwd: spec.cwd.clone(),
            env,
            timeout: spec.timeout,
            sandbox_type: SandboxType::Windows,
            policy: spec.sandbox_policy.clone(),
        }
    }

    /// Check if a command failure was due to sandbox denial.
    ///
    /// This helps distinguish between legitimate command failures and
    /// sandbox-blocked operations.
    pub fn was_denied(sandbox_type: SandboxType, exit_code: i32, stderr: &str) -> bool {
        #[cfg(not(any(
            target_os = "macos",
            all(target_os = "linux", not(target_env = "ohos"))
        )))]
        let _ = (exit_code, stderr);

        match sandbox_type {
            SandboxType::None => false,

            #[cfg(target_os = "macos")]
            SandboxType::MacosSeatbelt => seatbelt::detect_denial(exit_code, stderr),

            #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
            SandboxType::LinuxBubblewrap => bwrap::detect_denial(exit_code, stderr),

            #[cfg(target_os = "windows")]
            SandboxType::Windows => windows::detect_denial(exit_code, stderr),
        }
    }

    /// Get a human-readable description of why a command was blocked.
    pub fn denial_message(sandbox_type: SandboxType, stderr: &str) -> String {
        #[cfg(not(any(
            target_os = "macos",
            all(target_os = "linux", not(target_env = "ohos"))
        )))]
        let _ = stderr;

        match sandbox_type {
            SandboxType::None => "Command failed (no sandbox)".to_string(),

            #[cfg(target_os = "macos")]
            SandboxType::MacosSeatbelt => {
                if stderr.contains("file-write") {
                    "Sandbox blocked write access. The command tried to write to a protected location.".to_string()
                } else if stderr.contains("network") {
                    "Sandbox blocked network access. Enable network_access in sandbox policy if needed.".to_string()
                } else {
                    format!(
                        "Sandbox blocked operation: {}",
                        stderr.lines().next().unwrap_or("unknown")
                    )
                }
            }

            #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
            SandboxType::LinuxBubblewrap => {
                if let Some(error) = stderr
                    .lines()
                    .map(str::trim_start)
                    .find(|line| line.starts_with("bwrap:"))
                {
                    format!("Bubblewrap could not create the sandbox: {}", error)
                } else if stderr.contains("Read-only file system") {
                    "Bubblewrap blocked access outside the writable workspace view.".to_string()
                } else {
                    format!(
                        "Bubblewrap blocked operation: {}",
                        stderr.lines().next().unwrap_or("unknown")
                    )
                }
            }

            #[cfg(target_os = "windows")]
            SandboxType::Windows => {
                if stderr.contains("Access is denied") {
                    "Windows sandbox blocked access. The command lacked required privileges."
                        .to_string()
                } else if stderr.contains("network") {
                    "Windows sandbox blocked network access. Enable network_access in policy if needed."
                        .to_string()
                } else {
                    format!(
                        "Windows sandbox blocked operation: {}",
                        stderr.lines().next().unwrap_or("unknown")
                    )
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_command_spec_shell() {
        let spec = CommandSpec::shell("echo hello", PathBuf::from("/tmp"), Duration::from_secs(30));

        // Program and args depend on the detected shell.
        assert!(!spec.program.is_empty(), "program must not be empty");
        assert!(!spec.args.is_empty(), "args must not be empty");
        assert_eq!(spec.display_command(), "echo hello");
    }

    #[test]
    fn test_command_spec_shell_custom_posix_path_display() {
        let spec = CommandSpec {
            program: "/bin/zsh".to_string(),
            args: vec!["-c".to_string(), "echo hello".to_string()],
            cwd: PathBuf::from("/tmp"),
            env: HashMap::new(),
            timeout: Duration::from_secs(30),
            sandbox_policy: SandboxPolicy::default(),
            justification: None,
            requested_command: None,
        };

        assert_eq!(spec.display_command(), "echo hello");
    }

    #[test]
    fn test_command_spec_shell_quoted_arg_not_split() {
        // Regression for #1691: a `-m` message containing spaces must remain a
        // single, unsplit argv entry. The shell command string is passed
        // verbatim as ONE argument (`sh -c <cmd>` / `cmd /C <payload>`); we
        // must never tokenize it ourselves into `feat:` / `complete` /
        // `sub-pages"`.
        let cmd = r#"git commit -m "feat: complete sub-pages""#;
        let spec = CommandSpec::shell(cmd, PathBuf::from("/tmp"), Duration::from_secs(30));

        let dispatcher = crate::shell_dispatcher::global_dispatcher();
        assert_eq!(spec.program, dispatcher.kind().binary());
        // The quoted message survives in exactly ONE argv slot, regardless of
        // which shell-specific wrapping (encoding prefix, exit-code capture)
        // the dispatcher added around it. This single-line ASCII command never
        // takes the temp `-File` path, so the payload stays on the argv.
        let carriers: Vec<&String> = spec
            .args
            .iter()
            .filter(|arg| arg.contains(r#""feat: complete sub-pages""#))
            .collect();
        assert_eq!(carriers.len(), 1, "args: {:?}", spec.args);
        // And no argv entry is a tokenized fragment of the message.
        assert!(
            !spec
                .args
                .iter()
                .any(|arg| arg == "feat:" || arg == "complete" || arg == "sub-pages\""),
            "args: {:?}",
            spec.args
        );
        assert_eq!(spec.display_command(), cmd);
    }

    #[test]
    fn test_command_spec_program() {
        let spec = CommandSpec::program(
            "cargo",
            vec!["build".to_string(), "--release".to_string()],
            PathBuf::from("/project"),
            Duration::from_secs(300),
        );

        assert_eq!(spec.program, "cargo");
        assert_eq!(spec.display_command(), "cargo build --release");
    }

    #[test]
    fn test_command_spec_builder() {
        let spec = CommandSpec::shell("test", PathBuf::from("."), Duration::from_secs(10))
            .with_policy(SandboxPolicy::ReadOnly)
            .with_env_var("FOO", "bar")
            .with_justification("Testing");

        assert!(matches!(spec.sandbox_policy, SandboxPolicy::ReadOnly));
        assert_eq!(spec.env.get("FOO"), Some(&"bar".to_string()));
        assert_eq!(spec.justification, Some("Testing".to_string()));
    }

    #[test]
    fn windows_shell_default_env_forces_python_pipe_stdio_utf8() {
        let env = windows_shell_default_env();

        assert_eq!(
            env.get("PYTHONIOENCODING").map(String::as_str),
            Some("utf-8")
        );
    }

    #[test]
    fn command_spec_env_overlays_preserve_existing_values() {
        let spec = CommandSpec::program("test", vec![], PathBuf::from("."), Duration::from_secs(5))
            .with_env_var("FIRST", "original")
            .with_env(HashMap::new())
            .with_env(HashMap::from([("SECOND".to_string(), "added".to_string())]));
        assert_eq!(spec.env.get("FIRST").map(String::as_str), Some("original"));
        assert_eq!(spec.env.get("SECOND").map(String::as_str), Some("added"));
        let spec = spec.with_env(HashMap::from([(
            "FIRST".to_string(),
            "override".to_string(),
        )]));
        assert_eq!(spec.env.get("FIRST").map(String::as_str), Some("override"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn forkguard_windows_shell_env_overlays_keep_python_stdio_utf8() {
        use crate::shell_dispatcher::ShellKind;

        let _lock = crate::test_support::lock_test_env();
        let _legacy_python = crate::test_support::EnvVarGuard::set("PYTHONIOENCODING", "gbk");
        let kind = crate::shell_dispatcher::global_dispatcher().kind();
        let command = if kind.is_powershell() {
            "Write-Output $env:PYTHONIOENCODING; Write-Output '中文-output'"
        } else if matches!(kind, ShellKind::Cmd) {
            "echo %PYTHONIOENCODING%& echo 中文-output"
        } else {
            "printf '%s\\n' \"$PYTHONIOENCODING\" '中文-output'"
        };
        for encoded in [false, true] {
            if encoded && !kind.is_powershell() {
                continue;
            }
            for extra_env in [
                HashMap::new(),
                HashMap::from([(
                    "CODEWHALE_ENCODING_PROBE".to_string(),
                    "present".to_string(),
                )]),
            ] {
                let cwd = std::env::temp_dir();
                let timeout = Duration::from_secs(30);
                let spec = if encoded {
                    CommandSpec::powershell_encoded_shell(command, cwd, timeout)
                        .expect("Windows PowerShell encoded form")
                } else {
                    CommandSpec::shell(command, cwd, timeout)
                }
                .with_env(extra_env)
                .with_policy(SandboxPolicy::DangerFullAccess);
                let exec = SandboxManager::new().prepare(&spec);
                let mut cmd = tokio::process::Command::new(exec.program());
                cmd.args(exec.args())
                    .current_dir(&spec.cwd)
                    .kill_on_drop(true);
                crate::utils::suppress_console_window(cmd.as_std_mut());
                crate::child_env::apply_to_tokio_command(
                    &mut cmd,
                    crate::child_env::string_map_env(&exec.env),
                );
                let output = tokio::time::timeout(spec.timeout, cmd.output())
                    .await
                    .expect("shell environment probe timed out")
                    .expect("run shell with overlaid environment");
                assert!(output.status.success(), "{output:?}");
                let stdout = String::from_utf8(output.stdout).expect("UTF-8 shell output");
                assert!(stdout.lines().any(|line| line == "utf-8"), "{stdout:?}");
                assert!(stdout.contains("中文-output"), "{stdout:?}");
            }
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_shell_env_explicit_override_is_case_insensitive() {
        let spec = CommandSpec::shell(
            "Write-Output 'probe'",
            std::env::temp_dir(),
            Duration::from_secs(5),
        )
        .with_env(HashMap::from([(
            "pythonioencoding".to_string(),
            "gbk".to_string(),
        )]));
        let matches: Vec<_> = spec
            .env
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("PYTHONIOENCODING"))
            .collect();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].1, "gbk");
        let spec = spec.with_env_var("PYTHONIOENCODING", "utf-8");
        assert_eq!(
            spec.env.get("PYTHONIOENCODING").map(String::as_str),
            Some("utf-8")
        );
        assert!(!spec.env.contains_key("pythonioencoding"));
    }

    // The UTF-8 output contract keys on the PowerShell family: a custom
    // PowerShell path is accepted by `is_powershell`, so it must get the prefix
    // on both the normal shell spec and the encoded fallback.
    #[cfg(windows)]
    #[test]
    fn forkguard_windows_shell_text_matches_the_shell_family() {
        use crate::shell_dispatcher::ShellKind;

        let command = "Write-Output 'x'";
        let prefix = "[Console]::OutputEncoding";
        for kind in [ShellKind::Pwsh, ShellKind::WindowsPowerShell] {
            assert!(
                CommandSpec::windows_shell_text(&kind, command).starts_with(prefix),
                "{kind:?} must keep the UTF-8 contract"
            );
        }
        let custom_powershell = ShellKind::Custom {
            binary: r"C:\Tools\pwsh.exe".to_string(),
            flag: "-c".to_string(),
        };
        assert!(
            CommandSpec::windows_shell_text(&custom_powershell, command).starts_with(prefix),
            "a custom PowerShell path must keep the UTF-8 contract"
        );
        assert!(
            CommandSpec::windows_shell_text(&ShellKind::Cmd, command).starts_with("chcp 65001"),
            "cmd.exe switches the code page instead"
        );
        let custom_bash = ShellKind::Custom {
            binary: "bash".to_string(),
            flag: "-c".to_string(),
        };
        assert_eq!(
            CommandSpec::windows_shell_text(&custom_bash, command),
            command,
            "a non-PowerShell custom shell keeps the raw command"
        );
    }

    #[test]
    fn test_sandbox_manager_new() {
        let manager = SandboxManager::new();
        assert!(manager.sandbox_available.is_none());
    }

    #[test]
    fn test_sandbox_manager_select_sandbox() {
        let manager = SandboxManager::new();

        // DangerFullAccess should never sandbox
        let no_sandbox = manager.select_sandbox(&SandboxPolicy::DangerFullAccess);
        assert_eq!(no_sandbox, SandboxType::None);

        // ExternalSandbox should never sandbox
        let external = manager.select_sandbox(&SandboxPolicy::ExternalSandbox {
            network_access: true,
        });
        assert_eq!(external, SandboxType::None);
    }

    #[test]
    fn test_prepare_unsandboxed() {
        let manager = SandboxManager::new();
        let spec = CommandSpec::shell("echo test", PathBuf::from("/tmp"), Duration::from_secs(30))
            .with_policy(SandboxPolicy::DangerFullAccess);

        let env = manager.prepare(&spec);

        assert_eq!(env.sandbox_type, SandboxType::None);
        // Unsandboxed preparation passes the spec through untouched: the
        // command is exactly the spec's program followed by the dispatcher-
        // built args, whatever wrapping the current shell required.
        let mut expected = vec![spec.program.clone()];
        expected.extend(spec.args.iter().cloned());
        assert_eq!(env.command, expected);
        assert!(!env.is_sandboxed());
    }

    #[test]
    fn test_exec_env_helpers() {
        let env = ExecEnv {
            command: vec![
                "sandbox-exec".to_string(),
                "-p".to_string(),
                "policy".to_string(),
                "--".to_string(),
                "echo".to_string(),
                "hello".to_string(),
            ],
            cwd: PathBuf::from("/tmp"),
            env: HashMap::new(),
            timeout: Duration::from_secs(30),
            sandbox_type: SandboxType::None,
            policy: SandboxPolicy::default(),
        };

        assert_eq!(env.program(), "sandbox-exec");
        assert_eq!(env.args().len(), 5);
    }

    #[test]
    fn test_sandbox_type_display() {
        assert_eq!(format!("{}", SandboxType::None), "none");

        #[cfg(target_os = "macos")]
        assert_eq!(format!("{}", SandboxType::MacosSeatbelt), "macos-seatbelt");

        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        assert_eq!(format!("{}", SandboxType::LinuxBubblewrap), "linux-bwrap");
    }

    // ── Parity tests (#2187) ──────────────────────────────────────────────

    #[test]
    #[cfg(target_os = "macos")]
    fn test_parity_macos_seatbelt_available() {
        // Match real runtime availability (`seatbelt::is_available` via
        // `get_platform_sandbox`), not merely the presence of sandbox-exec or a
        // diagnostics layer that may report seatbelt at another boundary.
        // On hosts where sandbox-exec exists but is denied (e.g. some CI /
        // restricted macOS environments), skip rather than asserting a false
        // positive.
        match get_platform_sandbox() {
            Some(SandboxType::MacosSeatbelt) => {}
            None => {
                eprintln!("skipping: MacosSeatbelt unavailable via get_platform_sandbox()");
            }
            Some(other) => panic!("unexpected macOS sandbox type: {other:?}"),
        }
    }

    #[test]
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    fn linux_default_never_claims_an_unwired_sandbox() {
        assert_eq!(get_platform_sandbox(), None);
        assert_eq!(get_platform_sandbox_with_bwrap_preference(false), None);
    }

    #[test]
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    fn linux_bwrap_selection_requires_opt_in_and_executable() {
        let expected = bwrap::is_available().then_some(SandboxType::LinuxBubblewrap);
        assert_eq!(get_platform_sandbox_with_bwrap_preference(true), expected);

        let manager = SandboxManager::with_bwrap_preference(true);
        let selected = manager.select_sandbox(&SandboxPolicy::default());
        assert_eq!(selected, expected.unwrap_or(SandboxType::None));
    }

    #[test]
    fn test_parity_denial_zero_exit_never_denied() {
        assert!(!SandboxManager::was_denied(
            SandboxType::None,
            0,
            "anything"
        ));
        #[cfg(target_os = "macos")]
        assert!(!SandboxManager::was_denied(
            SandboxType::MacosSeatbelt,
            0,
            ""
        ));
        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        assert!(!SandboxManager::was_denied(
            SandboxType::LinuxBubblewrap,
            0,
            ""
        ));
        #[cfg(target_os = "windows")]
        assert!(!SandboxManager::was_denied(SandboxType::Windows, 0, ""));
    }

    #[test]
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    fn bwrap_denial_is_not_inferred_from_seccomp_text() {
        assert!(!SandboxManager::was_denied(
            SandboxType::LinuxBubblewrap,
            1,
            "Bad system call"
        ));
        assert!(SandboxManager::was_denied(
            SandboxType::LinuxBubblewrap,
            1,
            "Read-only file system"
        ));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn test_parity_seatbelt_file_write_detected() {
        // Seatbelt patterns use "Sandbox: <cmd> denied <operation>" format.
        assert!(SandboxManager::was_denied(
            SandboxType::MacosSeatbelt,
            1,
            "Sandbox: ls denied file-write*"
        ));
        assert!(SandboxManager::was_denied(
            SandboxType::MacosSeatbelt,
            1,
            "Operation not permitted"
        ));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn sandbox_child_env_exports_codewhale_marker_and_legacy_alias() {
        let manager = SandboxManager {
            forced_sandbox: Some(SandboxType::MacosSeatbelt),
            ..SandboxManager::default()
        };
        let spec = CommandSpec::shell("true", PathBuf::from("/tmp"), Duration::from_secs(5));
        let env = manager.prepare(&spec);

        assert_eq!(
            env.env.get("CODEWHALE_SANDBOX").map(String::as_str),
            Some("seatbelt")
        );
        assert_eq!(
            env.env.get("DEEPSEEK_SANDBOX").map(String::as_str),
            Some("seatbelt")
        );
    }

    #[test]
    fn test_parity_manager_default_no_bwrap() {
        let manager = SandboxManager::default();
        let spec = CommandSpec::shell("true", PathBuf::from("/tmp"), Duration::from_secs(5))
            .with_policy(SandboxPolicy::default());
        let env = manager.prepare(&spec);
        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        {
            let primary_marker = env.env.get("CODEWHALE_SANDBOX");
            let marker = env.env.get("DEEPSEEK_SANDBOX");
            assert!(primary_marker.is_none());
            assert!(marker.is_none());
            assert_eq!(env.sandbox_type, SandboxType::None);
        }
        let _ = env;
    }

    #[test]
    fn test_parity_manager_with_bwrap() {
        let manager = SandboxManager::with_bwrap_preference(true);
        let spec = CommandSpec::shell("true", PathBuf::from("/tmp"), Duration::from_secs(5))
            .with_policy(SandboxPolicy::default());
        let env = manager.prepare(&spec);
        #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
        {
            if crate::sandbox::bwrap::is_available() {
                let primary_marker = env.env.get("CODEWHALE_SANDBOX");
                let marker = env.env.get("DEEPSEEK_SANDBOX");
                assert_eq!(primary_marker.map(String::as_str), Some("bwrap"));
                assert_eq!(marker.map(String::as_str), Some("bwrap"));
                assert_eq!(env.sandbox_type, SandboxType::LinuxBubblewrap);
                assert_eq!(env.program(), bwrap::BWRAP_PATH);
            } else {
                assert_eq!(env.sandbox_type, SandboxType::None);
                assert!(!env.env.contains_key("CODEWHALE_SANDBOX"));
                assert!(!env.env.contains_key("DEEPSEEK_SANDBOX"));
            }
        }
        let _ = env;
    }

    #[test]
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    fn bwrap_read_only_policy_keeps_the_working_directory_read_only() {
        let manager = SandboxManager {
            forced_sandbox: Some(SandboxType::LinuxBubblewrap),
            ..SandboxManager::default()
        };
        let spec = CommandSpec::shell("true", PathBuf::from("/tmp"), Duration::from_secs(5))
            .with_policy(SandboxPolicy::ReadOnly);
        let env = manager.prepare(&spec);

        assert_eq!(env.sandbox_type, SandboxType::LinuxBubblewrap);
        assert!(!env.command.iter().any(|arg| arg == "--bind"));
        assert!(!env.command.iter().any(|arg| arg == "--share-net"));
    }

    #[test]
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    fn bwrap_workspace_policy_maps_additional_roots_and_network_access() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workspace = dir.path().join("workspace");
        let extra = dir.path().join("extra");
        std::fs::create_dir_all(&workspace).expect("workspace");
        std::fs::create_dir_all(&extra).expect("extra");

        let manager = SandboxManager {
            forced_sandbox: Some(SandboxType::LinuxBubblewrap),
            ..SandboxManager::default()
        };
        let policy = SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![extra.clone()],
            network_access: true,
            exclude_tmpdir: true,
            exclude_slash_tmp: true,
        };
        let spec = CommandSpec::shell("true", workspace.clone(), Duration::from_secs(5))
            .with_policy(policy);
        let env = manager.prepare(&spec);

        for root in [workspace, extra] {
            let root = root
                .canonicalize()
                .expect("writable root")
                .to_string_lossy()
                .into_owned();
            assert!(env.command.windows(3).any(|args| args[0] == "--bind"
                && args[1].as_str() == root.as_str()
                && args[2].as_str() == root.as_str()));
        }
        assert!(env.command.iter().any(|arg| arg == "--share-net"));
    }

    #[test]
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    fn full_access_and_external_policies_bypass_forced_bwrap() {
        let manager = SandboxManager {
            forced_sandbox: Some(SandboxType::LinuxBubblewrap),
            ..SandboxManager::default()
        };

        for policy in [
            SandboxPolicy::DangerFullAccess,
            SandboxPolicy::ExternalSandbox {
                network_access: false,
            },
        ] {
            let spec = CommandSpec::shell("true", PathBuf::from("/tmp"), Duration::from_secs(5))
                .with_policy(policy);
            let env = manager.prepare(&spec);
            assert_eq!(env.sandbox_type, SandboxType::None);
            assert_ne!(env.program(), bwrap::BWRAP_PATH);
        }
    }

    #[test]
    fn test_parity_exec_env_for_all_policies() {
        let manager = SandboxManager::new();
        let policies = [
            SandboxPolicy::DangerFullAccess,
            SandboxPolicy::ReadOnly,
            SandboxPolicy::workspace_with_network(),
            SandboxPolicy::default(),
        ];
        for policy in &policies {
            let spec = CommandSpec::shell("true", PathBuf::from("/tmp"), Duration::from_secs(5))
                .with_policy(policy.clone());
            let env = manager.prepare(&spec);
            assert_eq!(env.policy, *policy);
        }
    }

    #[test]
    #[cfg(all(target_os = "linux", not(target_env = "ohos")))]
    fn protects_read_directories_accepts_bwrap_file_and_dir_masks_canonically() {
        let dir = tempfile::tempdir().expect("tempdir");
        let archive = dir.path().join(".codewhale/state/subagent-transcripts");
        let ledger = dir.path().join(".codewhale/state/subagents.v1.json");
        let absent = dir.path().join(".deepseek/state/subagents.v1.json");
        std::fs::create_dir_all(&archive).expect("mkdir archive");
        std::fs::write(&ledger, "{}").expect("write ledger");

        let mut manager = SandboxManager::with_bwrap_preference(true);
        manager.forced_sandbox = Some(SandboxType::LinuxBubblewrap);
        manager.set_denied_read_subpaths(vec![archive.clone(), ledger.clone(), absent.clone()]);
        let spec = CommandSpec::shell(
            "true",
            dir.path().to_path_buf(),
            std::time::Duration::from_secs(5),
        )
        .with_policy(SandboxPolicy::ReadOnly);
        let env = manager.prepare(&spec);
        assert_eq!(env.sandbox_type, SandboxType::LinuxBubblewrap);
        assert!(
            manager.protects_read_directories(&env, &[archive.clone(), ledger.clone()]),
            "directory tmpfs + file /dev/null masks must both satisfy the predicate"
        );
        assert!(
            !manager.protects_read_directories(&env, &[archive, ledger, absent]),
            "bwrap emits no mask for an absent path, so the wrapper must not be treated as protecting it"
        );
    }
}
