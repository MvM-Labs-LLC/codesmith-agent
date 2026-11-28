//! Concrete shell-process manager (pty / process / sandbox plumbing).
//!
//! This module hosts the terminal-agnostic `ShellManager` — background
//! process management, sandboxed sync/interactive execution, output
//! truncation — plus its supporting types (`BackgroundShell`, decision
//! helpers, and the `ShellManagerHost` bridge onto `ShellManagerApi`).
//!
//! ## Terminal raw-mode trait-erasure
//!
//! `ShellManager`'s sandboxed sync/interactive exec paths must briefly
//! release the host terminal from raw mode so the child can own the
//! tty (issue #1690). `crossterm` is a terminal-coupled dependency that this
//! runtime crate deliberately does NOT pull in. To keep `ShellManager`
//! portable while preserving that save/restore, the raw-mode toggle is
//! abstracted behind the [`ShellTerminalControl`] trait: the CLI supplies a
//! crossterm-backed implementation; non-CLI hosts (tests, app-server) use
//! [`NoopTerminalControl`] (raw mode is never enabled there, so the toggle
//! is a no-op).

#![allow(unsafe_code)] // libc::kill / libc::prctl in kill_child_process_group / install_parent_death_signal

// Concrete shell-process manager (pty / process / sandbox plumbing), background
// process management, the `ShellManagerHost` bridge onto `ShellManagerApi`,
// and supporting decision helpers. Physically migrated from the TUI's `tools::shell`
// (C4-3b.7a.4.c) so the engine core can host shell execution without depending on the
// terminal-coupled binary. crossterm raw-mode is trait-erased via `ShellTerminalControl`;
// the CLI injects a crossterm impl, non-CLI hosts get `NoopTerminalControl`.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use uuid::Uuid;
use wait_timeout::ChildExt;

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use crate::host_services::ShellManagerApi;
use crate::tools::git_env::merge_git_scrub_env;
use crate::tools::shell_output::truncate_with_meta;
use crate::tools::shell_types::{
    ShellDeltaResult, ShellJobDetail, ShellJobSnapshot, ShellResult, ShellStatus,
};
use codesmith_sandbox::child_env;
use codesmith_sandbox::runtime::{
    CommandSpec, ExecEnv, SandboxBackend, SandboxDecision, SandboxExecRequest, SandboxManager,
    SandboxPolicy as ExecutionSandboxPolicy, SandboxRuntimeConfig, SandboxTaskPlane,
    SandboxTaskStatus, SandboxType,
};

/// Terminal raw-mode control for shell execution.
///
/// Implemented by the CLI (crossterm-backed) and by
/// [`NoopTerminalControl`] for non-terminal hosts. See the module docs for
/// the rationale.
pub trait ShellTerminalControl: Send + Sync {
    /// Whether the host currently has terminal raw mode enabled.
    fn raw_mode_enabled(&self) -> bool;
    /// Disable terminal raw mode (best-effort; errors are swallowed by the
    /// caller).
    fn disable_raw_mode(&self);
    /// Re-enable terminal raw mode (best-effort).
    fn enable_raw_mode(&self);
}

/// No-op [`ShellTerminalControl`] for non-terminal hosts.
///
/// Raw mode is never enabled outside the CLI, so every method is a no-op and
/// [`raw_mode_enabled`](ShellTerminalControl::raw_mode_enabled) returns
/// `false`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopTerminalControl;

impl ShellTerminalControl for NoopTerminalControl {
    fn raw_mode_enabled(&self) -> bool {
        false
    }
    fn disable_raw_mode(&self) {}
    fn enable_raw_mode(&self) {}
}

/// Convenience: the default terminal control (no-op) used when a host does
/// not inject a crossterm-backed implementation.
pub fn default_terminal_control() -> Arc<dyn ShellTerminalControl> {
    Arc::new(NoopTerminalControl)
}

/// RAII guard that restores terminal raw mode on drop when `restore` is set.
///
/// Holds an `Arc<dyn ShellTerminalControl>` so it can be dropped without
/// borrowing `ShellManager` — the guard outlives the `&self` borrow taken by
/// the surrounding spawn call.
struct RawModeGuard {
    restore: bool,
    terminal: Arc<dyn ShellTerminalControl>,
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.restore {
            self.terminal.enable_raw_mode();
        }
    }
}

pub enum ShellChild {
    Process(Child),
    Pty(Box<dyn portable_pty::Child + Send>),
}

/// Send `signal` to the process group led by `pid` (the child must have
/// been spawned with `process_group(0)`). ESRCH is tolerated — the group
/// may already be gone; other errors propagate to the caller.
#[cfg(unix)]
pub fn signal_process_group_of(pid: u32, signal: libc::c_int) -> std::io::Result<()> {
    let pgid = pid as libc::pid_t;
    if pgid <= 0 {
        return Ok(());
    }
    let result = unsafe { libc::kill(-pgid, signal) };
    if result == 0 {
        Ok(())
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            Ok(())
        } else {
            Err(err)
        }
    }
}

/// Kill the process group led by `pid` (the child must have been spawned
/// with `process_group(0)`). ESRCH is tolerated — the group may already
/// be gone. Unlike [`kill_child_process_group`] there is no child handle
/// to fall back to, so other errors propagate to the caller.
#[cfg(unix)]
pub fn kill_process_group_of(pid: u32) -> std::io::Result<()> {
    signal_process_group_of(pid, libc::SIGKILL)
}

/// Ask the process group led by `pid` to terminate (`SIGTERM`): what a
/// program waiting on the user needs in order to release what it holds — a
/// lock file, an editor session — before a kill is escalated to. ESRCH is
/// tolerated and errors ignored (best effort). Non-unix no-op: only the
/// direct child can be signalled there.
pub fn terminate_process_group_of_opt(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let _ = signal_process_group_of(pid, libc::SIGTERM);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Grace period a sync reader thread gets to finish after the child has
/// exited before it is detached: normally EOF arrives immediately; a
/// grandchild holding the pipe write-ends open never EOFs, and waiting
/// longer than this would freeze the manager mutex.
const SYNC_READER_JOIN_GRACE: Duration = Duration::from_secs(2);

/// Join a reader thread with a bounded deadline, detaching it if the
/// pipe never EOFs (grandchild outside the process group still holds the
/// write-end). The thread's bytes land in the Arc-shared buffer it was
/// given; a detached thread simply never contributes more.
fn drain_reader_thread(handle: std::thread::JoinHandle<()>) {
    let deadline = Instant::now() + SYNC_READER_JOIN_GRACE;
    while !handle.is_finished() {
        if Instant::now() >= deadline {
            return; // detach
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let _ = handle.join();
}

/// Kill `child`'s whole process group (the child must have been spawned
/// with `process_group(0)`), falling back to the direct child. ESRCH is
/// tolerated — the group may already be gone. Public so the CLI hook
/// executor can enforce its timeout against `sh -c` grandchildren too.
#[cfg(unix)]
pub fn kill_child_process_group(child: &mut Child) -> std::io::Result<()> {
    if kill_process_group_of(child.id()).is_err() {
        child.kill()
    } else {
        Ok(())
    }
}

/// Put a spawned tokio child in its own process group (unix) so a timeout
/// kill can take the whole tree — `kill_on_drop` / `start_kill` reach only
/// the direct child, orphaning interpreters and helper processes the child
/// spawned. Pair with [`kill_process_group_of_opt`] on the timeout path.
/// No-op on non-unix.
pub fn tokio_own_process_group(cmd: &mut tokio::process::Command) {
    #[cfg(unix)]
    {
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// Kill the process group led by `pid` when only the pid is known (the
/// child handle was consumed by a dropped wait future). ESRCH-tolerant
/// like [`kill_process_group_of`]; errors are ignored — this runs on a
/// best-effort timeout path. Non-unix no-op: only the direct child can
/// be killed there (`kill_on_drop`'s reach). Public so the
/// js_execution / code_execution tool paths share one cfg dance.
pub fn kill_process_group_of_opt(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        let _ = kill_process_group_of(pid);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

/// Configure parent-death signaling so shell-spawned children are reaped when
/// the host dies abnormally (#421). On Linux this installs
/// `PR_SET_PDEATHSIG(SIGTERM)` via `pre_exec` — the kernel then sends SIGTERM
/// to the child the moment the parent process exits, even on SIGKILL of the
/// host. The cancellation path already SIGKILLs the whole process group, so
/// this only fires when the parent dies without running its drop / cleanup
/// code (panic during shutdown, OOM, hardware crash, etc.).
///
/// On macOS / Windows there's no kernel equivalent. The existing graceful
/// path (`kill_child_process_group` from the cancellation token) still
/// handles normal shutdown; abnormal exit can leak children — tracked as a
/// follow-up watchdog item per the original issue's acceptance criteria.
#[cfg(target_os = "linux")]
fn install_parent_death_signal(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: `pre_exec` runs in the child between fork and exec. The closure
    // only calls `libc::prctl` with stack-allocated constant arguments and
    // does not touch heap memory or the parent's locks. Both requirements
    // (async-signal-safe + no allocation in the post-fork window) are met.
    unsafe {
        cmd.pre_exec(|| {
            // A failed prctl only loses the parent-death safety net;
            // returning Err would abort the whole spawn, and there is no
            // async-signal-safe way to surface the errno from the child.
            let _ = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0);
            Ok(())
        });
    }
}

/// Attach `args` to a `std::process::Command`, honoring shell-quoting on
/// Windows.
///
/// Issue #1691: on Windows the shell command is invoked as
/// `cmd /C "chcp 65001 >NUL & <command>"`. Rust's `Command::arg` applies
/// MSVCRT (`CommandLineToArgvW`) escaping, turning the embedded `"` in a
/// quoted argument (e.g. `git commit -m "feat: complete sub-pages"`) into
/// `\"`. `cmd.exe` does NOT use MSVCRT parsing — it treats `\` literally and
/// `"` as a bare quote toggle — so the escaped payload is mis-tokenized and
/// `git` receives `feat:`, `complete`, `sub-pages"` as separate pathspecs
/// (the reported `pathspec 'sub-pages"' did not match` symptom). Passing the
/// `cmd /C` payload through `CommandExt::raw_arg` suppresses std's escaping so
/// the string reaches `cmd.exe` verbatim, exactly as a terminal would.
#[cfg(windows)]
pub fn push_shell_args(cmd: &mut Command, program: &str, args: &[String]) {
    use std::os::windows::process::CommandExt;
    // The `cmd /C <payload>` shape is the only place std's per-arg escaping
    // corrupts a quoted command. Pass `/C` and the payload raw so the quotes
    // survive; any other program keeps normal (correct) escaping. Match `cmd`
    // by file stem so a full path (`C:\Windows\System32\cmd.exe`) or `.exe`
    // suffix still triggers the raw-arg path.
    let is_cmd = std::path::Path::new(program)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("cmd"))
        .unwrap_or(false);
    if is_cmd && args.len() == 2 && args[0].eq_ignore_ascii_case("/C") {
        cmd.raw_arg(&args[0]);
        cmd.raw_arg(&args[1]);
    } else {
        cmd.args(args);
    }
}

#[cfg(not(windows))]
pub fn push_shell_args(cmd: &mut Command, _program: &str, args: &[String]) {
    // Unix delegates tokenization entirely to `sh -c <command>`; the command
    // string is passed as a single argv entry and never split by us.
    cmd.args(args);
}

#[cfg(not(target_os = "linux"))]
fn install_parent_death_signal(_cmd: &mut Command) {
    // No kernel-level equivalent on macOS / Windows. The cooperative
    // cancellation + process_group SIGKILL path covers normal shutdown;
    // abnormal exit (panic without unwind, SIGKILL of the host) can still
    // leak children on those platforms — tracked as a follow-up.
}

#[derive(Clone, Copy, Debug)]
struct ShellExitStatus {
    code: Option<i32>,
    success: bool,
}

impl ShellExitStatus {
    fn from_std(status: std::process::ExitStatus) -> Self {
        Self {
            code: status.code(),
            success: status.success(),
        }
    }

    fn from_pty(status: portable_pty::ExitStatus) -> Self {
        let code = i32::try_from(status.exit_code()).unwrap_or(i32::MAX);
        Self {
            code: Some(code),
            success: status.success(),
        }
    }
}

impl ShellChild {
    fn try_wait(&mut self) -> std::io::Result<Option<ShellExitStatus>> {
        match self {
            ShellChild::Process(child) => child
                .try_wait()
                .map(|status| status.map(ShellExitStatus::from_std)),
            ShellChild::Pty(child) => child
                .try_wait()
                .map(|status| status.map(ShellExitStatus::from_pty)),
        }
    }

    fn wait(&mut self) -> std::io::Result<ShellExitStatus> {
        match self {
            ShellChild::Process(child) => child.wait().map(ShellExitStatus::from_std),
            ShellChild::Pty(child) => child.wait().map(ShellExitStatus::from_pty),
        }
    }

    fn kill(&mut self) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            ShellChild::Process(child) => kill_child_process_group(child),
            #[cfg(not(unix))]
            ShellChild::Process(child) => child.kill(),
            ShellChild::Pty(child) => child.kill(),
        }
    }
}

pub enum StdinWriter {
    Pipe(ChildStdin),
    Pty(Box<dyn Write + Send>),
}

impl StdinWriter {
    fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            StdinWriter::Pipe(stdin) => stdin.write_all(data),
            StdinWriter::Pty(writer) => writer.write_all(data),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            StdinWriter::Pipe(stdin) => stdin.flush(),
            StdinWriter::Pty(writer) => writer.flush(),
        }
    }
}

fn spawn_reader_thread<R: Read + Send + 'static>(
    mut reader: R,
    buffer: Arc<Mutex<Vec<u8>>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut chunk = [0u8; 4096];
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    if let Ok(mut guard) = buffer.lock() {
                        guard.extend_from_slice(&chunk[..n]);
                    }
                }
                Err(_) => break,
            }
        }
    })
}

fn apply_shell_result_decision_metadata(result: &mut ShellResult, decision: &SandboxDecision) {
    result.sandbox_requested = decision.sandbox_requested;
    result.sandbox_effective = decision.sandbox_effective;
    result.sandboxed = decision.sandbox_effective;
    result.sandbox_type = decision.sandbox_backend.clone();
    result.sandbox_backend = decision.sandbox_backend.clone();
    result.sandbox_unavailable_reason = decision.sandbox_unavailable_reason.clone();
    result.sandbox_fallback_allowed = decision.sandbox_fallback_allowed;
    result.sandbox_excluded_command = decision.sandbox_excluded_command.clone();
    result.sandbox_fail_closed = decision.sandbox_fail_closed;
}

/// A `ShellResult` for a command refused before spawn: the policy demanded
/// confinement that could not be delivered (decision-level refusal or
/// Landlock ruleset construction failure). Diagnosable through stderr and
/// the decision metadata; never a silent unconfined run.
fn sandbox_refusal_result(decision: &SandboxDecision, detail: String) -> ShellResult {
    let stderr_len = detail.len();
    let mut result = ShellResult {
        task_id: None,
        status: ShellStatus::Failed,
        exit_code: None,
        stdout: String::new(),
        stderr: detail,
        duration_ms: 0,
        stdout_len: 0,
        stderr_len,
        stdout_omitted: 0,
        stderr_omitted: 0,
        stdout_truncated: false,
        stderr_truncated: false,
        sandboxed: false,
        sandbox_type: None,
        sandbox_denied: true,
        sandbox_requested: false,
        sandbox_effective: false,
        sandbox_backend: None,
        sandbox_unavailable_reason: None,
        sandbox_fallback_allowed: false,
        sandbox_excluded_command: None,
        sandbox_fail_closed: false,
    };
    apply_shell_result_decision_metadata(&mut result, decision);
    result
}

/// Apply the in-child half of an [`ExecEnv`]: a Landlock-confined
/// environment installs its `pre_exec` hook here so the (already-built)
/// ruleset is applied between fork and exec. Every other backend is
/// argv-wrapped by `SandboxManager::prepare` and needs no in-child step —
/// this is a no-op for them. Public so the CLI `sandbox run` subcommand
/// applies the same hook at its own spawn site.
#[cfg(target_os = "linux")]
pub fn install_sandbox_preexec(exec_env: &ExecEnv, cmd: &mut Command) {
    if exec_env.sandbox_type == SandboxType::LinuxLandlock
        && let Some(sandbox) = exec_env.landlock.clone()
    {
        // SAFETY: the closure runs in the child between fork and exec and
        // only invokes `prctl(PR_SET_NO_NEW_PRIVS)` +
        // `landlock_restrict_self` — raw syscalls with a stack-captured fd,
        // no allocation, no parent-state access (same posture as
        // `install_parent_death_signal`). The ruleset itself was created
        // and populated with rules in the parent at `prepare` time.
        unsafe {
            cmd.pre_exec(move || sandbox.apply());
        }
    }
}

/// Non-Linux platforms have no in-child sandbox step (Seatbelt and bwrap
/// are argv wrappers applied by `SandboxManager::prepare`).
#[cfg(not(target_os = "linux"))]
pub fn install_sandbox_preexec(_exec_env: &ExecEnv, _cmd: &mut Command) {}

/// A live task on a replaced-world backend (`SandboxBackend::task_plane`):
/// the backend handle (for status/kill/classify calls) plus the
/// backend-local task id.
struct BackendTask {
    backend: Arc<dyn SandboxBackend>,
    task: String,
}

/// A background shell process being tracked
pub struct BackgroundShell {
    pub id: String,
    pub command: String,
    pub working_dir: PathBuf,
    pub status: ShellStatus,
    pub exit_code: Option<i32>,
    pub started_at: Instant,
    finished_at: Option<Instant>,
    pub sandbox_type: SandboxType,
    pub sandbox_decision: SandboxDecision,
    pub linked_task_id: Option<String>,
    /// Set while a foreground wait owns the job (`set_foreground_wait`).
    foreground_wait: bool,
    stdout_buffer: Arc<Mutex<Vec<u8>>>,
    stderr_buffer: Option<Arc<Mutex<Vec<u8>>>>,
    stdout_cursor: usize,
    stderr_cursor: usize,
    pub stdin: Option<StdinWriter>,
    pub child: Option<ShellChild>,
    pub stdout_thread: Option<std::thread::JoinHandle<()>>,
    pub stderr_thread: Option<std::thread::JoinHandle<()>>,
    /// Replaced-world backend task this job rides (`None` for locally
    /// spawned children). When set, `child` is `None`, the output stream
    /// comes from the plane's reader, and terminal state comes from
    /// `status` polls.
    backend_task: Option<BackendTask>,
    /// Backend-classified denial captured at the terminal transition
    /// (`Some` once a backend task finished; `None` for local children,
    /// which use `SandboxManager::was_denied` instead).
    backend_denial: Option<bool>,
}

impl BackgroundShell {
    /// Check if the process has completed and update status
    pub fn poll(&mut self) -> bool {
        if self.status != ShellStatus::Running {
            return true;
        }

        if self.backend_task.is_some() {
            return self.poll_backend_task();
        }

        if let Some(ref mut child) = self.child {
            match child.try_wait() {
                Ok(Some(status)) => {
                    self.exit_code = status.code;
                    self.status = if status.success {
                        ShellStatus::Completed
                    } else {
                        ShellStatus::Failed
                    };
                    self.finished_at.get_or_insert_with(Instant::now);
                    self.collect_output();
                    true
                }
                Ok(None) => false, // Still running
                Err(_) => {
                    self.status = ShellStatus::Failed;
                    self.finished_at.get_or_insert_with(Instant::now);
                    self.collect_output();
                    true
                }
            }
        } else {
            true
        }
    }

    /// Poll a replaced-world backend task. Output is drained by the reader
    /// thread (`SandboxTaskSpawn`'s stream closes at task end); this only
    /// resolves the terminal state.
    fn poll_backend_task(&mut self) -> bool {
        let Some(task) = self.backend_task.as_ref() else {
            return true;
        };
        let Some(plane) = task.backend.task_plane() else {
            // A spawned task always has a plane; a vanished one is terminal.
            self.finish_backend_task(None, ShellStatus::Failed);
            return true;
        };
        match plane.status(&task.task) {
            Ok(SandboxTaskStatus::Running) => false,
            Ok(SandboxTaskStatus::Exited(code)) => {
                let status = if code == 0 {
                    ShellStatus::Completed
                } else {
                    ShellStatus::Failed
                };
                self.finish_backend_task(Some(code), status);
                true
            }
            Ok(SandboxTaskStatus::Gone) => {
                self.finish_backend_task(None, ShellStatus::Failed);
                true
            }
            Err(err) => {
                // Transient control-plane error (daemon hiccup): one failed
                // probe must not declare the task dead. The next poll
                // retries; residual tasks are swept by the backend's
                // engine-shutdown stop() if the plane stays broken.
                tracing::debug!(
                    "sandbox backend status probe failed for {}: {err:#}",
                    task.task
                );
                false
            }
        }
    }

    /// Move a backend task to its terminal state: record the exit, wait for
    /// the output follower to drain (it closes at task end — bounded wait so
    /// the final bytes land in the buffer before the first post-exit
    /// snapshot reads it), classify the denial, and release the backend's
    /// resources.
    fn finish_backend_task(&mut self, exit_code: Option<i32>, status: ShellStatus) {
        if let Some(thread) = self.stdout_thread.as_ref()
            && !thread.is_finished()
        {
            let deadline = Instant::now() + Duration::from_millis(1000);
            while !thread.is_finished() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        // Classify against BOTH streams: docker-style backends separate
        // stderr (where a denial usually lands), others may combine.
        let (stdout_full, stderr_full, ..) = self.full_output();
        let combined = format!("{stdout_full}\n{stderr_full}");
        self.backend_denial = Some(self.backend_task.as_ref().is_some_and(|task| {
            task.backend
                .classify_denial(exit_code.unwrap_or(-1), &combined)
                .is_some()
        }));
        if let Some(task) = self.backend_task.take()
            && let Some(plane) = task.backend.task_plane()
            && let Err(err) = plane.cleanup(&task.task)
        {
            tracing::warn!(
                "sandbox backend task cleanup failed for {}: {err:#}",
                task.task
            );
        }
        drop(self.stdout_thread.take());
        drop(self.stderr_thread.take());
        self.stdin = None;
        self.exit_code = exit_code;
        self.status = status;
        self.finished_at.get_or_insert_with(Instant::now);
    }

    /// Kill a backend task through its plane and mark it Killed.
    fn kill_backend_task(&mut self) -> Result<()> {
        if let Some(task) = self.backend_task.as_ref()
            && let Some(plane) = task.backend.task_plane()
        {
            plane
                .kill(&task.task)
                .with_context(|| format!("Failed to kill sandbox backend task {}", task.task))?;
        }
        self.finish_backend_task(None, ShellStatus::Killed);
        Ok(())
    }

    /// Collect output from the background threads
    fn collect_output(&mut self) {
        // Kill the whole process group before collecting: when the shell
        // spawned persistent background jobs (e.g. `nohup curl`), those
        // subprocesses keep the pipe write-ends open after the shell exits.
        #[cfg(unix)]
        if let Some(ShellChild::Process(ref mut proc)) = self.child {
            let _ = kill_child_process_group(proc);
        }
        // Reader threads only touch Arc-shared buffers and terminate on
        // their own once the pipes hit EOF. Joining them here can block
        // forever — a grandchild that escaped the process group (setsid) or
        // non-unix builds with no process groups keep the write-ends open —
        // while the manager mutex is held, freezing every other caller.
        // Detach instead; the buffers stay readable either way.
        drop(self.stdout_thread.take());
        drop(self.stderr_thread.take());
        self.stdin = None;
        self.child = None;
    }

    fn write_stdin(&mut self, input: &str, close: bool) -> Result<()> {
        if let Some(stdin) = self.stdin.as_mut() {
            if !input.is_empty() {
                stdin
                    .write_all(input.as_bytes())
                    .context("Failed to write to stdin")?;
                stdin.flush().ok();
            }
            if close {
                self.stdin = None;
            }
            return Ok(());
        }

        if input.is_empty() && close {
            return Ok(());
        }

        Err(anyhow!("stdin is not available for task {}", self.id))
    }

    fn full_output(&self) -> (String, String, usize, usize) {
        let stdout_bytes = self
            .stdout_buffer
            .lock()
            .map(|data| data.clone())
            .unwrap_or_default();
        let stderr_bytes = self
            .stderr_buffer
            .as_ref()
            .and_then(|buffer| buffer.lock().ok().map(|data| data.clone()))
            .unwrap_or_default();

        let stdout_len = stdout_bytes.len();
        let stderr_len = stderr_bytes.len();

        (
            String::from_utf8_lossy(&stdout_bytes).into_owned(),
            String::from_utf8_lossy(&stderr_bytes).into_owned(),
            stdout_len,
            stderr_len,
        )
    }

    /// Stderr-only view of the accumulated output. `sandbox_denied` runs on
    /// every poll of a finished job (`get_output_delta`); cloning only
    /// stderr there avoids an O(stdout-bytes) copy under the ShellManager
    /// mutex on long-output jobs.
    fn stderr_output(&self) -> String {
        self.stderr_buffer
            .as_ref()
            .and_then(|buffer| {
                buffer
                    .lock()
                    .ok()
                    .map(|data| String::from_utf8_lossy(&data).into_owned())
            })
            .unwrap_or_default()
    }

    fn take_delta(&mut self) -> (String, String, usize, usize, usize, usize) {
        let (stdout_delta, stdout_total) =
            take_delta_from_buffer(&self.stdout_buffer, &mut self.stdout_cursor);
        let (stderr_delta, stderr_total) = if let Some(buffer) = self.stderr_buffer.as_ref() {
            take_delta_from_buffer(buffer, &mut self.stderr_cursor)
        } else {
            (Vec::new(), 0)
        };

        let stdout_delta_len = stdout_delta.len();
        let stderr_delta_len = stderr_delta.len();

        (
            String::from_utf8_lossy(&stdout_delta).to_string(),
            String::from_utf8_lossy(&stderr_delta).to_string(),
            stdout_delta_len,
            stderr_delta_len,
            stdout_total,
            stderr_total,
        )
    }

    fn sandbox_denied(&self) -> bool {
        if matches!(self.status, ShellStatus::Running) {
            return false;
        }
        if let Some(denied) = self.backend_denial {
            return denied;
        }
        let stderr_full = self.stderr_output();
        SandboxManager::was_denied(
            self.sandbox_type,
            self.exit_code.unwrap_or(-1),
            &stderr_full,
        )
    }

    /// Kill the process
    fn kill(&mut self) -> Result<()> {
        if self.backend_task.is_some() {
            return self.kill_backend_task();
        }
        if let Some(ref mut child) = self.child {
            child.kill().context("Failed to kill process")?;
            let _ = child.wait();
        }
        self.status = ShellStatus::Killed;
        self.finished_at.get_or_insert_with(Instant::now);
        self.collect_output();
        Ok(())
    }

    /// Get a snapshot of the current state
    #[allow(dead_code)]
    pub fn snapshot(&self) -> ShellResult {
        let sandboxed = self.sandbox_decision.sandbox_effective;
        let (stdout_full, stderr_full, _, _) = self.full_output();
        let (stdout, stdout_meta) = truncate_with_meta(&stdout_full);
        let (stderr, stderr_meta) = truncate_with_meta(&stderr_full);
        let mut result = ShellResult {
            task_id: Some(self.id.clone()),
            status: self.status.clone(),
            exit_code: self.exit_code,
            stdout,
            stderr,
            duration_ms: u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            stdout_len: stdout_meta.original_len,
            stderr_len: stderr_meta.original_len,
            stdout_omitted: stdout_meta.omitted,
            stderr_omitted: stderr_meta.omitted,
            stdout_truncated: stdout_meta.truncated,
            stderr_truncated: stderr_meta.truncated,
            sandboxed,
            sandbox_type: if sandboxed {
                Some(self.sandbox_type.to_string())
            } else {
                None
            },
            sandbox_denied: self.sandbox_denied(),
            sandbox_requested: false,
            sandbox_effective: false,
            sandbox_backend: None,
            sandbox_unavailable_reason: None,
            sandbox_fallback_allowed: false,
            sandbox_excluded_command: None,
            sandbox_fail_closed: false,
        };
        apply_shell_result_decision_metadata(&mut result, &self.sandbox_decision);
        result
    }

    fn job_snapshot(&self) -> ShellJobSnapshot {
        // Use tail_from_buffer instead of full_output so we never clone the
        // entire accumulated stdout/stderr for display purposes.  full_output
        // is O(total_bytes_written), which caused the ShellManager mutex to be
        // held for an arbitrarily long time during list_jobs() calls from the
        // host event loop — freezing input handling on long automation runs.
        let (stdout_len, stdout_tail) = tail_from_buffer(&self.stdout_buffer, 1200);
        let (stderr_len, stderr_tail) = self
            .stderr_buffer
            .as_ref()
            .map(|buf| tail_from_buffer(buf, 1200))
            .unwrap_or((0, String::new()));
        ShellJobSnapshot {
            id: self.id.clone(),
            job_id: self.id.clone(),
            command: self.command.clone(),
            cwd: self.working_dir.clone(),
            status: self.status.clone(),
            exit_code: self.exit_code,
            elapsed_ms: u64::try_from(self.started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            stdout_tail,
            stderr_tail,
            stdout_len,
            stderr_len,
            stdin_available: self.stdin.is_some() && self.status == ShellStatus::Running,
            stale: false,
            linked_task_id: self.linked_task_id.clone(),
            foreground: self.foreground_wait,
        }
    }

    fn job_detail(&self) -> ShellJobDetail {
        let (stdout, stderr, _, _) = self.full_output();
        ShellJobDetail {
            snapshot: self.job_snapshot(),
            stdout,
            stderr,
        }
    }
}

impl Drop for BackgroundShell {
    fn drop(&mut self) {
        if self.status != ShellStatus::Running {
            return;
        }
        if let Some(task) = self.backend_task.as_ref()
            && let Some(plane) = task.backend.task_plane()
        {
            // Fire-and-forget kill: drop must not wait on the control plane
            // (the bounded drain belongs to finish_backend_task). A container
            // that survives a failed drop-kill is swept by the backend's
            // engine-shutdown stop() / next-start prepare().
            if let Err(err) = plane.kill(&task.task) {
                tracing::warn!(
                    "failed to kill sandbox backend task {} on drop: {err:#}",
                    task.task
                );
            }
            return;
        }
        if let Some(ref mut child) = self.child {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

pub fn apply_runtime_filesystem_policy(
    policy: &mut ExecutionSandboxPolicy,
    runtime: &SandboxRuntimeConfig,
) {
    if let Some(mode) = runtime.filesystem.mode.as_deref() {
        let normalized = mode.trim().to_ascii_lowercase();
        match normalized.as_str() {
            "read-only" | "readonly" => {
                *policy = ExecutionSandboxPolicy::ReadOnly;
                return;
            }
            "danger-full-access" | "danger_full_access" | "none" => {
                *policy = ExecutionSandboxPolicy::DangerFullAccess;
                return;
            }
            "external-sandbox" | "external_sandbox" => {
                *policy = ExecutionSandboxPolicy::ExternalSandbox {
                    network_access: runtime.network.enabled.unwrap_or(true),
                };
                return;
            }
            "workspace-write" | "workspace_write" | "workspace" => {}
            _ => {}
        }
    }

    let ExecutionSandboxPolicy::WorkspaceWrite {
        writable_roots,
        network_access,
        exclude_tmpdir,
        exclude_slash_tmp,
        ..
    } = policy
    else {
        return;
    };

    if let Some(enabled) = runtime.network.enabled {
        *network_access = enabled;
    }
    if runtime.network.allow_managed_domains_only {
        // Local OS sandboxes cannot enforce host allow-lists; keep the command
        // network-restricted unless a backend with domain policy support runs it.
        *network_access = false;
    }

    for root in &runtime.filesystem.writable_roots {
        if !writable_roots.iter().any(|existing| existing == root) {
            writable_roots.push(root.clone());
        }
    }
    for root in &runtime.filesystem.allow_write {
        if !writable_roots.iter().any(|existing| existing == root) {
            writable_roots.push(root.clone());
        }
    }
    if let Some(value) = runtime.filesystem.exclude_tmpdir {
        *exclude_tmpdir = value;
    }
    if let Some(value) = runtime.filesystem.exclude_slash_tmp {
        *exclude_slash_tmp = value;
    }
}

fn sandbox_unavailable_reason(prefer_bwrap: bool) -> String {
    #[cfg(target_os = "macos")]
    {
        let _ = prefer_bwrap;
        if !codesmith_sandbox::runtime::seatbelt::is_available() {
            return "macOS sandbox-exec is unavailable".to_string();
        }
    }
    #[cfg(target_os = "linux")]
    {
        // Backend selection prefers bwrap automatically; a missing bwrap
        // with Landlock present is NOT unavailability.
        let _ = prefer_bwrap;
        if !codesmith_sandbox::runtime::landlock::is_available()
            && !codesmith_sandbox::runtime::bwrap::is_available()
        {
            return "no Linux sandbox backend is available (install bubblewrap, e.g. \
                    'apt install bubblewrap', or run a Landlock-capable kernel, 5.13+)"
                .to_string();
        }
    }
    #[cfg(target_os = "windows")]
    {
        let _ = prefer_bwrap;
        if !codesmith_sandbox::runtime::windows::is_available() {
            return "Windows sandbox helper is unavailable".to_string();
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
    {
        let _ = prefer_bwrap;
        return "no sandbox backend is available on this platform".to_string();
    }
    "sandbox backend is unavailable".to_string()
}

/// Compose the refusal (or explicitly-allowed fallback) reason for a policy
/// that demands confinement no backend on this platform can enforce.
/// Aligned with the general agent's `SANDBOX_UNAVAILABLE` error contract: diagnosable,
/// and naming the alternative modes instead of silently running unconfined.
fn sandbox_refusal_reason(
    policy: &ExecutionSandboxPolicy,
    detail: &str,
    fail_closed: bool,
) -> String {
    if fail_closed {
        format!(
            "SANDBOX_UNAVAILABLE: policy '{}' requires confinement but {detail}; refusing to \
             run the command unconfined. Install an enforcing backend, or opt out explicitly: \
             [sandbox] enabled = false, or [sandbox] fail_if_unavailable = false",
            policy.name()
        )
    } else {
        format!(
            "SANDBOX_UNAVAILABLE: policy '{}' requires confinement but {detail}; running \
             unconfined only because fail_if_unavailable = false is set explicitly. Install an \
             enforcing backend or disable the sandbox deliberately",
            policy.name()
        )
    }
}

pub fn decide_sandbox(
    manager: &SandboxManager,
    runtime: &SandboxRuntimeConfig,
    policy: &ExecutionSandboxPolicy,
    command: &str,
    program: &str,
) -> codesmith_sandbox::runtime::SandboxDecision {
    if !policy.should_sandbox() {
        return codesmith_sandbox::runtime::SandboxDecision::unsandboxed(policy);
    }
    if !runtime.enabled {
        return codesmith_sandbox::runtime::SandboxDecision::disabled(
            policy,
            "sandbox disabled by configuration",
        );
    }
    if !runtime.platform_enabled() {
        return codesmith_sandbox::runtime::SandboxDecision::disabled(
            policy,
            format!(
                "sandbox disabled for platform {}",
                codesmith_sandbox::runtime::current_platform()
            ),
        );
    }
    if runtime.command_is_excluded(program, command) {
        return codesmith_sandbox::runtime::SandboxDecision::excluded(policy, program.to_string());
    }

    let sandbox_type = manager.select_sandbox(policy);
    if matches!(sandbox_type, SandboxType::None) {
        return codesmith_sandbox::runtime::SandboxDecision::unavailable(
            policy,
            sandbox_refusal_reason(
                policy,
                &sandbox_unavailable_reason(runtime.prefer_bwrap),
                runtime.fail_if_unavailable,
            ),
            runtime.fail_if_unavailable,
        );
    }

    codesmith_sandbox::runtime::SandboxDecision::enforcing(policy, sandbox_type)
}

/// Decide the confinement claim for a command routed to a replaced-world
/// backend, and the policy the backend should compile. Routing itself is
/// total (the backend replaces local execution); this computes what the
/// decision reports and what confinement the backend applies:
///
/// - `DangerFullAccess` runs in the backend unconfined, reported as
///   unsandboxed;
/// - every other policy confines — `ExternalSandbox` *delegates*
///   confinement to the backend (its honesty table is the authority on
///   what is actually enforced), `ReadOnly` / `WorkspaceWrite` are
///   compiled by the backend into its own dialect;
/// - `runtime.enabled = false` drops confinement (unconfined in the
///   backend), reported as disabled — the same meaning as the local plane.
///   `create_backend` now rejects a configured backend under a disabled
///   runtime, so no shipped configuration reaches this arm; it stays as
///   defense in depth;
/// - the exclusion list drops confinement, *not* containerization: there
///   is no local execution to unsandbox to, so the command still runs in
///   the backend with no confinement flags, reported as excluded.
///
/// Platform enablement is a local-OS concept and deliberately not consulted.
fn decide_backend_sandbox(
    backend: &dyn SandboxBackend,
    runtime: &SandboxRuntimeConfig,
    policy: &ExecutionSandboxPolicy,
    command: &str,
    program: &str,
) -> (SandboxDecision, ExecutionSandboxPolicy) {
    if matches!(policy, ExecutionSandboxPolicy::DangerFullAccess) {
        return (SandboxDecision::unsandboxed(policy), policy.clone());
    }
    if !runtime.enabled {
        return (
            SandboxDecision::disabled(policy, "sandbox disabled by configuration"),
            ExecutionSandboxPolicy::DangerFullAccess,
        );
    }
    if runtime.command_is_excluded(program, command) {
        return (
            SandboxDecision::excluded(policy, program.to_string()),
            ExecutionSandboxPolicy::DangerFullAccess,
        );
    }
    (
        SandboxDecision::enforcing_backend(policy, backend.id()),
        policy.clone(),
    )
}

/// Manages background shell processes with optional sandboxing.
pub struct ShellManager {
    pub processes: HashMap<String, BackgroundShell>,
    stale_jobs: HashMap<String, ShellJobSnapshot>,
    default_workspace: PathBuf,
    sandbox_manager: SandboxManager,
    sandbox_policy: ExecutionSandboxPolicy,
    sandbox_runtime: SandboxRuntimeConfig,
    foreground_background_requested: bool,
    /// Replaced-world sandbox backend (engine lifetime). When set, every
    /// execute routes through it — the backend replaces local execution
    /// entirely (see `execute_via_backend`); the local OS plane is
    /// bypassed. Task-plane backends join the background-job machinery;
    /// one-shot backends fail closed here (the tool layer runs them
    /// through the synchronous request/response path).
    sandbox_backend: Option<Arc<dyn SandboxBackend>>,
    /// Terminal raw-mode controller. The CLI injects a crossterm-backed
    /// implementation; non-CLI hosts (tests) get a no-op. Trait-erased so
    /// `ShellManager` can live in the terminal-agnostic runtime crate.
    terminal: Arc<dyn ShellTerminalControl>,
}

impl std::fmt::Debug for ShellManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShellManager")
            .field("processes", &self.processes.len())
            .field("stale_jobs", &self.stale_jobs.len())
            .field("default_workspace", &self.default_workspace)
            .field("sandbox_policy", &self.sandbox_policy)
            .field(
                "foreground_background_requested",
                &self.foreground_background_requested,
            )
            .finish()
    }
}

impl ShellManager {
    /// Create a new `ShellManager` with default (no sandbox) policy and a
    /// no-op terminal controller (raw mode is never enabled outside the CLI).
    pub fn new(workspace: PathBuf) -> Self {
        Self {
            processes: HashMap::new(),
            stale_jobs: HashMap::new(),
            default_workspace: workspace,
            sandbox_manager: SandboxManager::new(),
            sandbox_policy: ExecutionSandboxPolicy::default(),
            sandbox_runtime: SandboxRuntimeConfig::default(),
            foreground_background_requested: false,
            sandbox_backend: None,
            terminal: default_terminal_control(),
        }
    }

    /// Create a new `ShellManager` with a specific sandbox policy.
    #[allow(dead_code)]
    pub fn with_sandbox(workspace: PathBuf, policy: ExecutionSandboxPolicy) -> Self {
        Self {
            processes: HashMap::new(),
            stale_jobs: HashMap::new(),
            default_workspace: workspace,
            sandbox_manager: SandboxManager::new(),
            sandbox_policy: policy,
            sandbox_runtime: SandboxRuntimeConfig::default(),
            foreground_background_requested: false,
            sandbox_backend: None,
            terminal: default_terminal_control(),
        }
    }

    /// Create a new `ShellManager` with an explicit terminal raw-mode
    /// controller. The CLI uses this to inject its crossterm-backed
    /// implementation so sandboxed sync/interactive exec can save/restore
    /// raw mode around child spawn.
    pub fn with_terminal_control(
        workspace: PathBuf,
        terminal: Arc<dyn ShellTerminalControl>,
    ) -> Self {
        Self {
            processes: HashMap::new(),
            stale_jobs: HashMap::new(),
            default_workspace: workspace,
            sandbox_manager: SandboxManager::new(),
            sandbox_policy: ExecutionSandboxPolicy::default(),
            sandbox_runtime: SandboxRuntimeConfig::default(),
            foreground_background_requested: false,
            sandbox_backend: None,
            terminal,
        }
    }

    /// Set the sandbox policy for future commands.
    #[allow(dead_code)]
    pub fn set_sandbox_policy(&mut self, policy: ExecutionSandboxPolicy) {
        self.sandbox_policy = policy;
    }

    /// Get the current sandbox policy.
    #[allow(dead_code)]
    pub fn sandbox_policy(&self) -> &ExecutionSandboxPolicy {
        &self.sandbox_policy
    }

    /// Enable or disable bubblewrap passthrough (#2184).
    ///
    /// When enabled and `/usr/bin/bwrap` is present on Linux, exec_shell
    /// commands are routed through bubblewrap for filesystem isolation.
    #[allow(dead_code)] // Wired from EngineConfig in follow-up PR
    pub fn set_prefer_bwrap(&mut self, prefer: bool) {
        self.sandbox_manager.set_prefer_bwrap(prefer);
        self.sandbox_runtime.prefer_bwrap = prefer;
    }

    pub fn set_sandbox_runtime(&mut self, runtime: SandboxRuntimeConfig) {
        self.sandbox_manager.set_prefer_bwrap(runtime.prefer_bwrap);
        self.sandbox_runtime = runtime;
    }

    /// Install (or clear) the replaced-world sandbox backend. Wired once at
    /// engine build, engine lifetime; the backend's availability was proven
    /// by its `prepare()` there, so the exec path never falls back to local
    /// execution.
    pub fn set_sandbox_backend(&mut self, backend: Option<Arc<dyn SandboxBackend>>) {
        self.sandbox_backend = backend;
    }

    /// The routed backend's id, or `None` for the local execution plane.
    pub fn sandbox_backend_id(&self) -> Option<String> {
        self.sandbox_backend.as_ref().map(|b| b.id().to_string())
    }

    /// Request that the active foreground shell wait detach and leave its
    /// process running in the background job table.
    pub fn request_foreground_background(&mut self) {
        self.foreground_background_requested = true;
    }

    fn clear_foreground_background_request(&mut self) {
        self.foreground_background_requested = false;
    }

    fn take_foreground_background_request(&mut self) -> bool {
        let requested = self.foreground_background_requested;
        self.foreground_background_requested = false;
        requested
    }

    /// Check if sandboxing is available on this platform.
    #[allow(dead_code)]
    pub fn is_sandbox_available(&mut self) -> bool {
        self.sandbox_manager.is_available()
    }

    #[allow(dead_code)]
    pub fn default_workspace(&self) -> &Path {
        &self.default_workspace
    }

    /// Execute a shell command with the configured sandbox policy.
    #[allow(dead_code)]
    pub fn execute(
        &mut self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: u64,
        background: bool,
    ) -> Result<ShellResult> {
        self.execute_with_policy(command, working_dir, timeout_ms, background, None)
    }

    /// Execute a shell command with a specific sandbox policy (overrides default).
    #[allow(dead_code)]
    pub fn execute_with_policy(
        &mut self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: u64,
        background: bool,
        policy_override: Option<ExecutionSandboxPolicy>,
    ) -> Result<ShellResult> {
        self.execute_with_options(
            command,
            working_dir,
            timeout_ms,
            background,
            None,
            false,
            policy_override,
        )
    }

    /// Execute a shell command with stdin/TTY options.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_with_options(
        &mut self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: u64,
        background: bool,
        stdin_data: Option<&str>,
        tty: bool,
        policy_override: Option<ExecutionSandboxPolicy>,
    ) -> Result<ShellResult> {
        self.execute_with_options_env(
            command,
            working_dir,
            timeout_ms,
            background,
            stdin_data,
            tty,
            policy_override,
            HashMap::new(),
        )
    }

    /// Same as `execute_with_options`, plus an extra env-var map that is
    /// merged into the spawned process environment. Used by the `shell_env`
    /// hook injection path (#456); other callers should use the simpler
    /// wrapper above.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_with_options_env(
        &mut self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: u64,
        background: bool,
        stdin_data: Option<&str>,
        tty: bool,
        policy_override: Option<ExecutionSandboxPolicy>,
        extra_env: HashMap<String, String>,
    ) -> Result<ShellResult> {
        // Log execution via ShellDispatcher when SHELL_DISPATCHER_LOG is set.
        codesmith_sandbox::shell_dispatcher::ShellDispatcher::log_exec(command);

        let work_dir = working_dir.map_or_else(|| self.default_workspace.clone(), PathBuf::from);

        // Clamp timeout to max 10 minutes (600000ms)
        let timeout_ms = timeout_ms.clamp(1000, 600_000);

        // Use override policy if provided, otherwise use the manager's policy
        let mut policy = policy_override.unwrap_or_else(|| self.sandbox_policy.clone());
        apply_runtime_filesystem_policy(&mut policy, &self.sandbox_runtime);

        let mut env = extra_env;
        merge_git_scrub_env(&mut env);

        // Replaced-world routing: a configured backend replaces local
        // execution entirely (foreground and background alike). Fail-closed
        // for backends without a task plane — never a silent local run.
        if let Some(backend) = self.sandbox_backend.clone() {
            return self.execute_via_backend(
                &backend, command, &work_dir, policy, env, timeout_ms, background, stdin_data, tty,
            );
        }

        // Create command spec and prepare sandboxed environment
        let spec = CommandSpec::shell(command, work_dir.clone(), Duration::from_millis(timeout_ms))
            .with_policy(policy.clone())
            .with_env(env);
        let decision = decide_sandbox(
            &self.sandbox_manager,
            &self.sandbox_runtime,
            &policy,
            command,
            &spec.program,
        );
        if !decision.allows_execution() {
            return Ok(sandbox_refusal_result(
                &decision,
                decision
                    .sandbox_unavailable_reason
                    .clone()
                    .unwrap_or_else(|| "sandbox unavailable".to_string()),
            ));
        }
        let mut decision = decision;
        let exec_env = if decision.sandbox_effective {
            match self.sandbox_manager.prepare(&spec) {
                Ok(exec_env) => exec_env,
                Err(e) => {
                    let reason = sandbox_refusal_reason(
                        &policy,
                        &format!("the sandbox backend failed to prepare: {e:#}"),
                        self.sandbox_runtime.fail_if_unavailable,
                    );
                    decision.sandbox_effective = false;
                    decision.sandbox_unavailable_reason = Some(reason.clone());
                    if self.sandbox_runtime.fail_if_unavailable {
                        // Fail closed: a ruleset the kernel rejects must not
                        // degrade into an unconfined spawn.
                        decision.sandbox_fail_closed = true;
                        return Ok(sandbox_refusal_result(&decision, reason));
                    }
                    // Explicit fail-open opt-out: the refusal reason stays on
                    // the record while the command runs unconfined — the
                    // decision never claims enforcement it did not deliver.
                    tracing::warn!(
                        "sandbox prepare failed; running unconfined per fail_if_unavailable = false: {e:#}"
                    );
                    SandboxManager::prepare_unsandboxed_for_fallback(&spec)
                }
            }
        } else {
            SandboxManager::prepare_unsandboxed_for_fallback(&spec)
        };

        if background {
            self.spawn_background_sandboxed(
                command, &work_dir, &exec_env, stdin_data, tty, &decision,
            )
        } else {
            if tty {
                return Err(anyhow!(
                    "TTY mode requires background execution (set background: true)."
                ));
            }
            Self::execute_sync_sandboxed(
                command,
                &work_dir,
                timeout_ms,
                stdin_data,
                &exec_env,
                &decision,
                &self.terminal,
            )
        }
    }

    /// Route an execution through a replaced-world backend (see
    /// [`SandboxBackend`](codesmith_sandbox::runtime::SandboxBackend)).
    ///
    /// Routing is total: the command runs in the backend whether the policy
    /// demands confinement or not. What this computes is the *confinement
    /// claim* (`decide_backend_sandbox`) and the policy the backend
    /// compiles; see that function for the enabled/excluded semantics. A
    /// backend without a task plane, or one that does not declare
    /// interactive support while tty/stdin was requested, fails closed —
    /// the tool layer gives one-shot backends their synchronous path, so
    /// reaching those refusals here means a non-tool caller.
    #[allow(clippy::too_many_arguments)]
    fn execute_via_backend(
        &mut self,
        backend: &Arc<dyn SandboxBackend>,
        original_command: &str,
        working_dir: &Path,
        policy: ExecutionSandboxPolicy,
        env: HashMap<String, String>,
        timeout_ms: u64,
        background: bool,
        stdin_data: Option<&str>,
        tty: bool,
    ) -> Result<ShellResult> {
        let refused = |reason: String| {
            let decision = SandboxDecision::unavailable(&policy, reason.clone(), true);
            Ok(sandbox_refusal_result(&decision, reason))
        };
        let Some(plane) = backend.task_plane() else {
            return refused(format!(
                "SANDBOX_UNAVAILABLE: sandbox backend '{}' has no background-task plane, so it \
                 cannot serve this execution path (the exec tool routes one-shot backends through \
                 its synchronous path); refusing to run the command locally while a backend is \
                 configured",
                backend.id()
            ));
        };
        if (tty || stdin_data.is_some()) && !backend.capabilities().interactive {
            return refused(format!(
                "SANDBOX_UNAVAILABLE: sandbox backend '{}' does not support tty/stdin execution \
                 (its capabilities declare interactive = false); rerun without tty/stdin",
                backend.id()
            ));
        }

        // Program detection for the exclusion check — same dispatcher the
        // local path uses.
        let spec = CommandSpec::shell(
            original_command,
            working_dir.to_path_buf(),
            Duration::from_millis(timeout_ms),
        );
        let (decision, exec_policy) = decide_backend_sandbox(
            backend.as_ref(),
            &self.sandbox_runtime,
            &policy,
            original_command,
            &spec.program,
        );
        if !decision.allows_execution() {
            return Ok(sandbox_refusal_result(
                &decision,
                decision
                    .sandbox_unavailable_reason
                    .clone()
                    .unwrap_or_else(|| "sandbox unavailable".to_string()),
            ));
        }
        let request = SandboxExecRequest {
            cmd: original_command.to_string(),
            env,
            cwd: working_dir.to_path_buf(),
            timeout_ms,
            stdin: None,
            policy: exec_policy,
        };
        let spawned = self.spawn_backend_task(
            backend,
            plane,
            original_command,
            working_dir,
            request,
            decision,
        )?;
        if background {
            return Ok(spawned);
        }
        // Sync foreground for callers that do not drive the background poll
        // loop themselves (the exec tool always spawns background + polls):
        // wait up to the timeout, then hand back the settled snapshot.
        let task_id = spawned
            .task_id
            .clone()
            .ok_or_else(|| anyhow!("backend spawn did not return a task id"))?;
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            let running = self.poll_task_running(&task_id).unwrap_or(false);
            if !running {
                break;
            }
            if Instant::now() >= deadline {
                let mut result = self.kill(&task_id)?;
                result.status = ShellStatus::TimedOut;
                return Ok(result);
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        self.get_output(&task_id, false, 0)
    }

    /// Spawn a background job on a backend task plane. The job joins the
    /// same registry / delta / kill machinery as local children: the
    /// plane's output stream feeds the standard reader thread, terminal
    /// state comes from `status` polls, and kill/cleanup route through the
    /// plane. Combined output (stdout+stderr interleaved, the shape the
    /// container CLIs give) rides the stdout buffer, mirroring the local
    /// tty path.
    fn spawn_backend_task(
        &mut self,
        backend: &Arc<dyn SandboxBackend>,
        plane: &dyn SandboxTaskPlane,
        original_command: &str,
        working_dir: &Path,
        request: SandboxExecRequest,
        decision: SandboxDecision,
    ) -> Result<ShellResult> {
        let task_id = format!("shell_{}", &Uuid::new_v4().to_string()[..8]);
        let spawned = plane
            .spawn(request)
            .with_context(|| format!("Failed to spawn on sandbox backend '{}'", backend.id()))?;

        let stdout_buffer = Arc::new(Mutex::new(Vec::new()));
        let stderr_buffer = spawned
            .stderr
            .as_ref()
            .map(|_| Arc::new(Mutex::new(Vec::new())));
        let stdout_thread = Some(spawn_reader_thread(
            spawned.stdout,
            Arc::clone(&stdout_buffer),
        ));
        let stderr_thread = match (spawned.stderr, stderr_buffer.as_ref()) {
            (Some(stream), Some(buffer)) => Some(spawn_reader_thread(stream, Arc::clone(buffer))),
            _ => None,
        };

        let bg_shell = BackgroundShell {
            id: task_id.clone(),
            command: original_command.to_string(),
            working_dir: working_dir.to_path_buf(),
            status: ShellStatus::Running,
            exit_code: None,
            started_at: Instant::now(),
            finished_at: None,
            sandbox_type: SandboxType::None,
            sandbox_decision: decision.clone(),
            linked_task_id: None,
            stdout_buffer,
            stderr_buffer,
            stdout_cursor: 0,
            stderr_cursor: 0,
            stdin: None,
            child: None,
            stdout_thread,
            stderr_thread,
            backend_task: Some(BackendTask {
                backend: Arc::clone(backend),
                task: spawned.task,
            }),
            backend_denial: None,
            foreground_wait: false,
        };
        self.processes.insert(task_id.clone(), bg_shell);

        let mut result = ShellResult {
            task_id: Some(task_id),
            status: ShellStatus::Running,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 0,
            stdout_len: 0,
            stderr_len: 0,
            stdout_omitted: 0,
            stderr_omitted: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            sandboxed: decision.sandbox_effective,
            sandbox_type: None,
            sandbox_denied: false,
            sandbox_requested: false,
            sandbox_effective: false,
            sandbox_backend: None,
            sandbox_unavailable_reason: None,
            sandbox_fallback_allowed: false,
            sandbox_excluded_command: None,
            sandbox_fail_closed: false,
        };
        apply_shell_result_decision_metadata(&mut result, &decision);
        Ok(result)
    }

    /// Execute a shell command interactively (stdin/stdout/stderr inherit from terminal).
    #[allow(dead_code)]
    pub fn execute_interactive(
        &mut self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: u64,
    ) -> Result<ShellResult> {
        self.execute_interactive_with_policy(command, working_dir, timeout_ms, None)
    }

    /// Execute a shell command interactively with a specific sandbox policy override.
    pub fn execute_interactive_with_policy(
        &mut self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: u64,
        policy_override: Option<ExecutionSandboxPolicy>,
    ) -> Result<ShellResult> {
        self.execute_interactive_with_policy_env(
            command,
            working_dir,
            timeout_ms,
            policy_override,
            HashMap::new(),
        )
    }

    /// Interactive variant that accepts extra env vars (#456 shell_env hook).
    pub fn execute_interactive_with_policy_env(
        &mut self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: u64,
        policy_override: Option<ExecutionSandboxPolicy>,
        extra_env: HashMap<String, String>,
    ) -> Result<ShellResult> {
        codesmith_sandbox::shell_dispatcher::ShellDispatcher::log_exec(command);

        let work_dir = working_dir.map_or_else(|| self.default_workspace.clone(), PathBuf::from);

        // Interactive execution needs a local terminal; a replaced-world
        // backend has none. Fail closed rather than spawning locally while
        // a backend is configured.
        if let Some(backend) = self.sandbox_backend.as_ref() {
            let reason = format!(
                "SANDBOX_UNAVAILABLE: sandbox backend '{}' cannot serve interactive execution; \
                 rerun as a regular (non-interactive) command",
                backend.id()
            );
            let mut policy = policy_override.unwrap_or_else(|| self.sandbox_policy.clone());
            apply_runtime_filesystem_policy(&mut policy, &self.sandbox_runtime);
            let decision = SandboxDecision::unavailable(&policy, reason.clone(), true);
            return Ok(sandbox_refusal_result(&decision, reason));
        }

        let timeout_ms = timeout_ms.clamp(1000, 600_000);
        let mut policy = policy_override.unwrap_or_else(|| self.sandbox_policy.clone());
        apply_runtime_filesystem_policy(&mut policy, &self.sandbox_runtime);

        let mut env = extra_env;
        merge_git_scrub_env(&mut env);

        let spec = CommandSpec::shell(command, work_dir.clone(), Duration::from_millis(timeout_ms))
            .with_policy(policy.clone())
            .with_env(env);
        let decision = decide_sandbox(
            &self.sandbox_manager,
            &self.sandbox_runtime,
            &policy,
            command,
            &spec.program,
        );
        if !decision.allows_execution() {
            return Ok(sandbox_refusal_result(
                &decision,
                decision
                    .sandbox_unavailable_reason
                    .clone()
                    .unwrap_or_else(|| "sandbox unavailable".to_string()),
            ));
        }
        let mut decision = decision;
        let exec_env = if decision.sandbox_effective {
            match self.sandbox_manager.prepare(&spec) {
                Ok(exec_env) => exec_env,
                Err(e) => {
                    let reason = sandbox_refusal_reason(
                        &policy,
                        &format!("the sandbox backend failed to prepare: {e:#}"),
                        self.sandbox_runtime.fail_if_unavailable,
                    );
                    decision.sandbox_effective = false;
                    decision.sandbox_unavailable_reason = Some(reason.clone());
                    if self.sandbox_runtime.fail_if_unavailable {
                        // Fail closed: a ruleset the kernel rejects must not
                        // degrade into an unconfined spawn.
                        decision.sandbox_fail_closed = true;
                        return Ok(sandbox_refusal_result(&decision, reason));
                    }
                    // Explicit fail-open opt-out: the refusal reason stays on
                    // the record while the command runs unconfined — the
                    // decision never claims enforcement it did not deliver.
                    tracing::warn!(
                        "sandbox prepare failed; running unconfined per fail_if_unavailable = false: {e:#}"
                    );
                    SandboxManager::prepare_unsandboxed_for_fallback(&spec)
                }
            }
        } else {
            SandboxManager::prepare_unsandboxed_for_fallback(&spec)
        };

        Self::execute_interactive_sandboxed(
            command,
            &work_dir,
            timeout_ms,
            &exec_env,
            &decision,
            &self.terminal,
        )
    }

    /// Execute command synchronously with timeout (sandboxed).
    fn execute_sync_sandboxed(
        original_command: &str,
        working_dir: &std::path::Path,
        timeout_ms: u64,
        stdin_data: Option<&str>,
        exec_env: &ExecEnv,
        decision: &codesmith_sandbox::runtime::SandboxDecision,
        terminal: &Arc<dyn ShellTerminalControl>,
    ) -> Result<ShellResult> {
        let started = Instant::now();
        let timeout = Duration::from_millis(timeout_ms);
        let sandbox_type = exec_env.sandbox_type;
        let sandboxed = decision.sandbox_effective;

        // Build the command from ExecEnv
        let program = exec_env.program();
        let args = exec_env.args();

        let mut cmd = Command::new(program);
        push_shell_args(&mut cmd, program, args);
        cmd.current_dir(working_dir)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            cmd.process_group(0);
        }
        install_parent_death_signal(&mut cmd);
        install_sandbox_preexec(exec_env, &mut cmd);

        match stdin_data {
            Some(_) => {
                cmd.stdin(Stdio::piped());
            }
            // Never the caller's terminal: the child runs in a group of its
            // own (a timeout then takes the whole tree), and a background
            // group is stopped by SIGTTIN the moment it reads the terminal.
            None => {
                cmd.stdin(Stdio::null());
            }
        }

        child_env::apply_to_command(&mut cmd, child_env::string_map_env(&exec_env.env));

        // Disable raw mode before spawn; restore only if raw mode was active
        // on entry (issue #1690). Trait-erased so `ShellManager` can live in
        // the terminal-agnostic runtime crate; the CLI injects a crossterm
        // implementation, non-CLI hosts get a no-op.
        let raw_mode_was_enabled = terminal.raw_mode_enabled();
        if raw_mode_was_enabled {
            terminal.disable_raw_mode();
        }
        let _guard = RawModeGuard {
            restore: raw_mode_was_enabled,
            terminal: Arc::clone(terminal),
        };

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to execute: {original_command}"))?;

        // Take the pipe ends and start draining BEFORE feeding stdin: a
        // chatty child can fill the OS pipe buffer while we are still
        // blocked in write_all (neither reader exists yet), stop reading
        // its stdin, and deadlock both sides.
        let stdout_handle = child.stdout.take().context("Failed to capture stdout")?;
        let stderr_handle = child.stderr.take().context("Failed to capture stderr")?;

        // The incremental readers publish every chunk as it arrives and are
        // joined with a bounded deadline below: a grandchild that escaped the
        // process group (setsid, `nohup job &`) keeps the pipe write-ends
        // open past the child's exit, so the read never EOFs and an unbounded
        // join would freeze the manager mutex forever — the same failure
        // `BackgroundShell::collect_output` detaches for. What the child
        // wrote before it exited is in the buffer either way; the
        // publish-at-EOF readers this replaced had contributed nothing when
        // they were detached.
        let stdout_buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stderr_buffer = Arc::new(std::sync::Mutex::new(Vec::new()));
        let stdout_thread = spawn_reader_thread(stdout_handle, Arc::clone(&stdout_buffer));
        let stderr_thread = spawn_reader_thread(stderr_handle, Arc::clone(&stderr_buffer));

        if let Some(input) = stdin_data
            && let Some(mut stdin) = child.stdin.take()
        {
            stdin
                .write_all(input.as_bytes())
                .context("Failed to write to stdin")?;
            stdin.flush().ok();
        }

        // Wait with timeout
        if let Some(status) = child.wait_timeout(timeout)? {
            drain_reader_thread(stdout_thread);
            drain_reader_thread(stderr_thread);
            let stdout = stdout_buffer.lock().map(|b| b.clone()).unwrap_or_default();
            let stderr = stderr_buffer.lock().map(|b| b.clone()).unwrap_or_default();
            let stdout_str = String::from_utf8_lossy(&stdout).to_string();
            let stderr_str = String::from_utf8_lossy(&stderr).to_string();
            let exit_code = status.code().unwrap_or(-1);

            // Check if sandbox denied the operation
            let sandbox_denied = SandboxManager::was_denied(sandbox_type, exit_code, &stderr_str);
            let (stdout, stdout_meta) = truncate_with_meta(&stdout_str);
            let (stderr, stderr_meta) = truncate_with_meta(&stderr_str);

            let mut result = ShellResult {
                task_id: None,
                status: if status.success() {
                    ShellStatus::Completed
                } else {
                    ShellStatus::Failed
                },
                exit_code: status.code(),
                stdout,
                stderr,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                stdout_len: stdout_meta.original_len,
                stderr_len: stderr_meta.original_len,
                stdout_omitted: stdout_meta.omitted,
                stderr_omitted: stderr_meta.omitted,
                stdout_truncated: stdout_meta.truncated,
                stderr_truncated: stderr_meta.truncated,
                sandboxed,
                sandbox_type: if sandboxed {
                    Some(sandbox_type.to_string())
                } else {
                    None
                },
                sandbox_denied,
                sandbox_requested: false,
                sandbox_effective: false,
                sandbox_backend: None,
                sandbox_unavailable_reason: None,
                sandbox_fallback_allowed: false,
                sandbox_excluded_command: None,
                sandbox_fail_closed: false,
            };
            apply_shell_result_decision_metadata(&mut result, decision);
            Ok(result)
        } else {
            // Timeout - kill the process
            #[cfg(unix)]
            let _ = kill_child_process_group(&mut child);
            #[cfg(not(unix))]
            let _ = child.kill();
            let status = child.wait().ok();
            drain_reader_thread(stdout_thread);
            drain_reader_thread(stderr_thread);
            let stdout = stdout_buffer.lock().map(|b| b.clone()).unwrap_or_default();
            let stderr = stderr_buffer.lock().map(|b| b.clone()).unwrap_or_default();
            let stdout_str = String::from_utf8_lossy(&stdout).to_string();
            let stderr_str = String::from_utf8_lossy(&stderr).to_string();
            let (stdout, stdout_meta) = truncate_with_meta(&stdout_str);
            let (stderr, stderr_meta) = truncate_with_meta(&stderr_str);

            let mut result = ShellResult {
                task_id: None,
                status: ShellStatus::TimedOut,
                exit_code: status.and_then(|s| s.code()),
                stdout,
                stderr,
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                stdout_len: stdout_meta.original_len,
                stderr_len: stderr_meta.original_len,
                stdout_omitted: stdout_meta.omitted,
                stderr_omitted: stderr_meta.omitted,
                stdout_truncated: stdout_meta.truncated,
                stderr_truncated: stderr_meta.truncated,
                sandboxed,
                sandbox_type: if sandboxed {
                    Some(sandbox_type.to_string())
                } else {
                    None
                },
                sandbox_denied: false,
                sandbox_requested: false,
                sandbox_effective: false,
                sandbox_backend: None,
                sandbox_unavailable_reason: None,
                sandbox_fallback_allowed: false,
                sandbox_excluded_command: None,
                sandbox_fail_closed: false,
            };
            apply_shell_result_decision_metadata(&mut result, decision);
            Ok(result)
        }
    }

    /// Execute command interactively with timeout (sandboxed).
    fn execute_interactive_sandboxed(
        original_command: &str,
        working_dir: &std::path::Path,
        timeout_ms: u64,
        exec_env: &ExecEnv,
        decision: &codesmith_sandbox::runtime::SandboxDecision,
        terminal: &Arc<dyn ShellTerminalControl>,
    ) -> Result<ShellResult> {
        let started = Instant::now();
        let timeout = Duration::from_millis(timeout_ms);
        let sandbox_type = exec_env.sandbox_type;
        let sandboxed = decision.sandbox_effective;

        let program = exec_env.program();
        let args = exec_env.args();

        let mut cmd = Command::new(program);
        push_shell_args(&mut cmd, program, args);
        cmd.current_dir(working_dir)
            .stdin(Stdio::inherit())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        // No process group of its own: the child has to sit in the caller's
        // foreground group to read the terminal. In a group of its own the
        // kernel stopped it with SIGTTIN on its first read, and the call ran
        // on to its timeout. Taken with it: a terminal Ctrl-C now reaches the
        // child together with the REPL, as it reaches any foreground program,
        // and the timeout below ends the child alone.
        install_parent_death_signal(&mut cmd);
        install_sandbox_preexec(exec_env, &mut cmd);

        // Disable raw mode before spawn; restore only if raw mode was active
        // on entry (issue #1690). Trait-erased so `ShellManager` can live in
        // the terminal-agnostic runtime crate; the CLI injects a crossterm
        // implementation, non-CLI hosts get a no-op.
        let raw_mode_was_enabled = terminal.raw_mode_enabled();
        if raw_mode_was_enabled {
            terminal.disable_raw_mode();
        }
        let _guard = RawModeGuard {
            restore: raw_mode_was_enabled,
            terminal: Arc::clone(terminal),
        };

        child_env::apply_to_command(&mut cmd, child_env::string_map_env(&exec_env.env));

        let mut child = cmd
            .spawn()
            .with_context(|| format!("Failed to execute: {original_command}"))?;

        if let Some(status) = child.wait_timeout(timeout)? {
            let mut result = ShellResult {
                task_id: None,
                status: if status.success() {
                    ShellStatus::Completed
                } else {
                    ShellStatus::Failed
                },
                exit_code: status.code(),
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                stdout_len: 0,
                stderr_len: 0,
                stdout_omitted: 0,
                stderr_omitted: 0,
                stdout_truncated: false,
                stderr_truncated: false,
                sandboxed,
                sandbox_type: if sandboxed {
                    Some(sandbox_type.to_string())
                } else {
                    None
                },
                sandbox_denied: false,
                sandbox_requested: false,
                sandbox_effective: false,
                sandbox_backend: None,
                sandbox_unavailable_reason: None,
                sandbox_fallback_allowed: false,
                sandbox_excluded_command: None,
                sandbox_fail_closed: false,
            };
            apply_shell_result_decision_metadata(&mut result, decision);
            Ok(result)
        } else {
            // The child shares the caller's process group (see the spawn):
            // only the child itself is signalled.
            let _ = child.kill();
            let status = child.wait().ok();

            let mut result = ShellResult {
                task_id: None,
                status: ShellStatus::TimedOut,
                exit_code: status.and_then(|s| s.code()),
                stdout: String::new(),
                stderr: String::new(),
                duration_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
                stdout_len: 0,
                stderr_len: 0,
                stdout_omitted: 0,
                stderr_omitted: 0,
                stdout_truncated: false,
                stderr_truncated: false,
                sandboxed,
                sandbox_type: if sandboxed {
                    Some(sandbox_type.to_string())
                } else {
                    None
                },
                sandbox_denied: false,
                sandbox_requested: false,
                sandbox_effective: false,
                sandbox_backend: None,
                sandbox_unavailable_reason: None,
                sandbox_fallback_allowed: false,
                sandbox_excluded_command: None,
                sandbox_fail_closed: false,
            };
            apply_shell_result_decision_metadata(&mut result, decision);
            Ok(result)
        }
    }

    /// Spawn a background process (sandboxed).
    fn spawn_background_sandboxed(
        &mut self,
        original_command: &str,
        working_dir: &std::path::Path,
        exec_env: &ExecEnv,
        stdin_data: Option<&str>,
        tty: bool,
        decision: &SandboxDecision,
    ) -> Result<ShellResult> {
        let task_id = format!("shell_{}", &Uuid::new_v4().to_string()[..8]);
        let started = Instant::now();
        let sandbox_type = exec_env.sandbox_type;
        let sandboxed = decision.sandbox_effective;

        #[cfg(target_os = "linux")]
        if tty && exec_env.sandbox_type == SandboxType::LinuxLandlock {
            // portable-pty's `CommandBuilder` has no pre-exec hook, so the
            // Landlock ruleset cannot be applied to a PTY spawn. Refuse with
            // the remedy instead of spawning unconfined while the decision
            // claims enforcement.
            let reason = "SANDBOX_UNAVAILABLE: the Landlock backend cannot confine PTY \
                          (tty) spawns — no pre-exec hook exists in the PTY spawn path; \
                          rerun without tty or install bubblewrap"
                .to_string();
            let mut refused = decision.clone();
            refused.sandbox_effective = false;
            refused.sandbox_fail_closed = true;
            refused.sandbox_unavailable_reason = Some(reason.clone());
            return Ok(sandbox_refusal_result(&refused, reason));
        }

        // Build the command from ExecEnv
        let program = exec_env.program();
        let args = exec_env.args();

        let stdout_buffer = Arc::new(Mutex::new(Vec::new()));
        let stderr_buffer = if tty {
            None
        } else {
            Some(Arc::new(Mutex::new(Vec::new())))
        };

        let (child, stdin, stdout_thread, stderr_thread) = if tty {
            let pty_system = native_pty_system();
            let pair = pty_system
                .openpty(PtySize {
                    rows: 24,
                    cols: 80,
                    pixel_width: 0,
                    pixel_height: 0,
                })
                .context("Failed to open PTY")?;

            let mut cmd = CommandBuilder::new(program);
            for arg in args {
                cmd.arg(arg);
            }
            cmd.cwd(working_dir);
            child_env::apply_to_pty_command(&mut cmd, child_env::string_map_env(&exec_env.env));

            let child = pair
                .slave
                .spawn_command(cmd)
                .with_context(|| format!("Failed to spawn PTY command: {original_command}"))?;
            drop(pair.slave);

            let reader = pair
                .master
                .try_clone_reader()
                .context("Failed to clone PTY reader")?;
            let stdout_thread = Some(spawn_reader_thread(reader, Arc::clone(&stdout_buffer)));
            let writer = pair
                .master
                .take_writer()
                .context("Failed to take PTY writer")?;

            (
                ShellChild::Pty(child),
                Some(StdinWriter::Pty(writer)),
                stdout_thread,
                None,
            )
        } else {
            let mut cmd = Command::new(program);
            push_shell_args(&mut cmd, program, args);
            cmd.current_dir(working_dir)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            #[cfg(unix)]
            {
                cmd.process_group(0);
            }
            install_parent_death_signal(&mut cmd);
            install_sandbox_preexec(exec_env, &mut cmd);

            child_env::apply_to_command(&mut cmd, child_env::string_map_env(&exec_env.env));

            let mut child = cmd
                .spawn()
                .with_context(|| format!("Failed to spawn background: {original_command}"))?;

            let stdout_handle = child.stdout.take().context("Failed to capture stdout")?;
            let stderr_handle = child.stderr.take().context("Failed to capture stderr")?;
            let stdin_handle = child.stdin.take().map(StdinWriter::Pipe);

            let stdout_thread = Some(spawn_reader_thread(
                stdout_handle,
                Arc::clone(&stdout_buffer),
            ));
            let stderr_thread = stderr_buffer
                .as_ref()
                .map(|buffer| spawn_reader_thread(stderr_handle, Arc::clone(buffer)));

            (
                ShellChild::Process(child),
                stdin_handle,
                stdout_thread,
                stderr_thread,
            )
        };

        let mut bg_shell = BackgroundShell {
            id: task_id.clone(),
            command: original_command.to_string(),
            working_dir: working_dir.to_path_buf(),
            status: ShellStatus::Running,
            exit_code: None,
            started_at: started,
            finished_at: None,
            sandbox_type,
            sandbox_decision: decision.clone(),
            linked_task_id: None,
            stdout_buffer,
            stderr_buffer,
            stdout_cursor: 0,
            stderr_cursor: 0,
            stdin,
            child: Some(child),
            stdout_thread,
            stderr_thread,
            backend_task: None,
            backend_denial: None,
            foreground_wait: false,
        };

        if let Some(input) = stdin_data {
            let _ = bg_shell.write_stdin(input, false);
        }

        self.processes.insert(task_id.clone(), bg_shell);

        let mut result = ShellResult {
            task_id: Some(task_id),
            status: ShellStatus::Running,
            exit_code: None,
            stdout: String::new(),
            stderr: String::new(),
            duration_ms: 0,
            stdout_len: 0,
            stderr_len: 0,
            stdout_omitted: 0,
            stderr_omitted: 0,
            stdout_truncated: false,
            stderr_truncated: false,
            sandboxed,
            sandbox_type: if sandboxed {
                Some(sandbox_type.to_string())
            } else {
                None
            },
            sandbox_denied: false,
            sandbox_requested: false,
            sandbox_effective: false,
            sandbox_backend: None,
            sandbox_unavailable_reason: None,
            sandbox_fallback_allowed: false,
            sandbox_excluded_command: None,
            sandbox_fail_closed: false,
        };
        apply_shell_result_decision_metadata(&mut result, decision);
        Ok(result)
    }

    /// Poll `task_id` once and report whether it is still running.
    ///
    /// Companion for callers that need to wait for a job without holding the
    /// manager mutex: poll under a brief lock, sleep unlocked, repeat.
    pub fn poll_task_running(&mut self, task_id: &str) -> Result<bool> {
        let shell = self
            .processes
            .get_mut(task_id)
            .ok_or_else(|| anyhow!("Task {task_id} not found"))?;
        if shell.status != ShellStatus::Running {
            return Ok(false);
        }
        Ok(!shell.poll())
    }

    /// Get output from a background process
    #[allow(dead_code)]
    pub fn get_output(
        &mut self,
        task_id: &str,
        block: bool,
        timeout_ms: u64,
    ) -> Result<ShellResult> {
        let shell = self
            .processes
            .get_mut(task_id)
            .ok_or_else(|| anyhow!("Task {task_id} not found"))?;

        if block && shell.status == ShellStatus::Running {
            // Cap the blocking wait: this runs with `&mut self` (callers
            // hold the shared manager lock), so a 600 s wedge here freezes
            // every other shell operation. A caller that needs to wait
            // longer re-polls; the return is the same still-running
            // snapshot either way.
            let timeout = Duration::from_millis(timeout_ms.clamp(1000, 30_000));
            let deadline = Instant::now() + timeout;

            while shell.status == ShellStatus::Running && Instant::now() < deadline {
                if shell.poll() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }

            // If still running after timeout
            if shell.status == ShellStatus::Running {
                return Ok(shell.snapshot());
            }
        } else {
            shell.poll();
        }

        Ok(shell.snapshot())
    }

    /// Write data to stdin of a background process.
    pub fn write_stdin(&mut self, task_id: &str, input: &str, close: bool) -> Result<()> {
        let shell = self
            .processes
            .get_mut(task_id)
            .ok_or_else(|| anyhow!("Task {task_id} not found"))?;
        shell.write_stdin(input, close)?;
        Ok(())
    }

    /// Get incremental output from a background process, consuming any new output.
    pub fn get_output_delta(
        &mut self,
        task_id: &str,
        wait: bool,
        timeout_ms: u64,
    ) -> Result<ShellDeltaResult> {
        let shell = self
            .processes
            .get_mut(task_id)
            .ok_or_else(|| anyhow!("Task {task_id} not found"))?;

        if wait && shell.status == ShellStatus::Running {
            // Same 30 s cap as `get_output`: the shared manager lock must
            // not be wedged for the old 600 s ceiling.
            let timeout = Duration::from_millis(timeout_ms.clamp(1000, 30_000));
            let deadline = Instant::now() + timeout;

            while shell.status == ShellStatus::Running && Instant::now() < deadline {
                if shell.poll() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        } else {
            shell.poll();
        }

        let (
            stdout_delta,
            stderr_delta,
            stdout_delta_len,
            stderr_delta_len,
            stdout_total,
            stderr_total,
        ) = shell.take_delta();
        let (stdout, stdout_meta) = truncate_with_meta(&stdout_delta);
        let (stderr, stderr_meta) = truncate_with_meta(&stderr_delta);
        let sandboxed = shell.sandbox_decision.sandbox_effective;

        let command = shell.command.clone();
        let mut result = ShellResult {
            task_id: Some(shell.id.clone()),
            status: shell.status.clone(),
            exit_code: shell.exit_code,
            stdout,
            stderr,
            duration_ms: u64::try_from(shell.started_at.elapsed().as_millis()).unwrap_or(u64::MAX),
            stdout_len: stdout_meta.original_len.max(stdout_delta_len),
            stderr_len: stderr_meta.original_len.max(stderr_delta_len),
            stdout_omitted: stdout_meta.omitted,
            stderr_omitted: stderr_meta.omitted,
            stdout_truncated: stdout_meta.truncated,
            stderr_truncated: stderr_meta.truncated,
            sandboxed,
            sandbox_type: if sandboxed {
                Some(shell.sandbox_type.to_string())
            } else {
                None
            },
            sandbox_denied: shell.sandbox_denied(),
            sandbox_requested: false,
            sandbox_effective: false,
            sandbox_backend: None,
            sandbox_unavailable_reason: None,
            sandbox_fallback_allowed: false,
            sandbox_excluded_command: None,
            sandbox_fail_closed: false,
        };
        apply_shell_result_decision_metadata(&mut result, &shell.sandbox_decision);

        Ok(ShellDeltaResult {
            command,
            result,
            stdout_total_len: stdout_total,
            stderr_total_len: stderr_total,
        })
    }

    /// Kill a running background process
    pub fn kill(&mut self, task_id: &str) -> Result<ShellResult> {
        let shell = self
            .processes
            .get_mut(task_id)
            .ok_or_else(|| anyhow!("Task {task_id} not found"))?;

        shell.kill()?;
        Ok(shell.snapshot())
    }

    /// Kill every currently running background shell process.
    pub fn kill_running(&mut self) -> Result<Vec<ShellResult>> {
        let ids = self
            .processes
            .iter()
            .filter(|(_, shell)| shell.status == ShellStatus::Running)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();

        let mut results = Vec::with_capacity(ids.len());
        for id in ids {
            results.push(self.kill(&id)?);
        }
        Ok(results)
    }

    /// Poll a background process and return incremental output.
    pub fn poll_delta(
        &mut self,
        task_id: &str,
        wait: bool,
        timeout_ms: u64,
    ) -> Result<ShellDeltaResult> {
        self.get_output_delta(task_id, wait, timeout_ms)
    }

    /// Attach durable task context to a live shell job.
    pub fn tag_linked_task(&mut self, task_id: &str, linked_task_id: Option<String>) -> Result<()> {
        let shell = self
            .processes
            .get_mut(task_id)
            .ok_or_else(|| anyhow!("Task {task_id} not found"))?;
        shell.linked_task_id = linked_task_id;
        Ok(())
    }

    /// Mark (or unmark) a job as owned by a foreground wait. The engine's
    /// shell-job watcher skips such a job: its completion is the calling
    /// tool's result, not a background event. Unmarking — a foreground wait
    /// that detached with Ctrl+B — lets the real background completion
    /// bridge. An unknown id is a no-op (the job was already evicted).
    pub fn set_foreground_wait(&mut self, task_id: &str, foreground: bool) {
        if let Some(shell) = self.processes.get_mut(task_id) {
            shell.foreground_wait = foreground;
        }
    }

    /// Inspect full output for a live or stale job.
    pub fn inspect_job(&mut self, task_id: &str) -> Result<ShellJobDetail> {
        if let Some(shell) = self.processes.get_mut(task_id) {
            shell.poll();
            return Ok(shell.job_detail());
        }
        if let Some(snapshot) = self.stale_jobs.get(task_id) {
            return Ok(ShellJobDetail {
                snapshot: snapshot.clone(),
                stdout: snapshot.stdout_tail.clone(),
                stderr: snapshot.stderr_tail.clone(),
            });
        }
        Err(anyhow!("Task {task_id} not found"))
    }

    /// List all live and known-stale background shell jobs for the host UI.
    pub fn list_jobs(&mut self) -> Vec<ShellJobSnapshot> {
        self.list_jobs_at(Instant::now())
    }

    /// [`Self::list_jobs`] against an explicit `now`, for the retention sweep.
    fn list_jobs_at(&mut self, now: Instant) -> Vec<ShellJobSnapshot> {
        for shell in self.processes.values_mut() {
            shell.poll();
        }
        // Evict completed processes older than 1 hour to bound memory growth.
        self.cleanup_at(now, Duration::from_secs(3600));

        let mut jobs = self
            .processes
            .values()
            .map(BackgroundShell::job_snapshot)
            .collect::<Vec<_>>();
        jobs.extend(self.stale_jobs.values().cloned());
        jobs.sort_by(|a, b| {
            job_status_rank(&a.status, a.stale)
                .cmp(&job_status_rank(&b.status, b.stale))
                .then_with(|| a.id.cmp(&b.id))
        });
        jobs
    }

    /// Remember a restart-stale job so the UI can show it instead of hiding it.
    #[allow(dead_code)]
    pub fn remember_stale_job(
        &mut self,
        id: impl Into<String>,
        command: impl Into<String>,
        cwd: PathBuf,
        linked_task_id: Option<String>,
    ) {
        let id = id.into();
        self.stale_jobs.insert(
            id.clone(),
            ShellJobSnapshot {
                id: id.clone(),
                job_id: id,
                command: command.into(),
                cwd,
                status: ShellStatus::Killed,
                exit_code: None,
                elapsed_ms: 0,
                stdout_tail: String::new(),
                stderr_tail: "Process is no longer attached to this session.".to_string(),
                stdout_len: 0,
                stderr_len: 0,
                stdin_available: false,
                stale: true,
                linked_task_id,
                foreground: false,
            },
        );
    }

    /// Clean up completed processes older than the given duration
    pub fn cleanup(&mut self, max_age: Duration) {
        self.cleanup_at(Instant::now(), max_age);
    }

    /// [`Self::cleanup`] against an explicit `now`. A test cannot build an
    /// `Instant` from before the monotonic clock's epoch (boot), so it moves
    /// `now` forward rather than a finish time backward.
    fn cleanup_at(&mut self, now: Instant, max_age: Duration) {
        self.processes.retain(|_, shell| {
            if shell.status == ShellStatus::Running {
                true
            } else {
                shell
                    .finished_at
                    .is_none_or(|t| now.saturating_duration_since(t) < max_age)
            }
        });
    }
}

fn take_delta_from_buffer(buffer: &Arc<Mutex<Vec<u8>>>, cursor: &mut usize) -> (Vec<u8>, usize) {
    let guard = buffer.lock().unwrap_or_else(|e| e.into_inner());
    let total = guard.len();
    let start = (*cursor).min(total);
    // Clone only the unread portion (the delta), not the entire accumulated buffer.
    // Long-running processes can produce megabytes of output; cloning the full
    // buffer on every poll held the ShellManager mutex for O(total_bytes) time.
    let mut end = total;
    // A multi-byte character cut in half at the buffer's end waits for its
    // other half: decoded alone, each half turns into U+FFFD.
    if let Err(err) = std::str::from_utf8(&guard[start..])
        && err.error_len().is_none()
    {
        end = start + err.valid_up_to();
    }
    let delta = guard[start..end].to_vec();
    *cursor = end;
    (delta, total)
}

/// Read only the tail of a byte buffer and return (total_len, tail_string).
///
/// Avoids cloning the full buffer when only a trailing excerpt is needed
/// (e.g. for the job-panel display).  `max_tail_chars` is in Unicode scalar
/// values; we read at most `max_tail_chars * 4` bytes from the end to account
/// for multi-byte UTF-8 sequences.
fn tail_from_buffer(buffer: &Arc<Mutex<Vec<u8>>>, max_tail_chars: usize) -> (usize, String) {
    let guard = buffer.lock().unwrap_or_else(|e| e.into_inner());
    let total = guard.len();
    // Over-estimate byte count (4 bytes per char worst case for UTF-8).
    let mut tail_start = total.saturating_sub(max_tail_chars.saturating_mul(4));
    // Snap forward to the next valid UTF-8 codepoint boundary so we don't
    // pass a slice beginning with continuation bytes (0x80–0xBF) to
    // from_utf8_lossy, which would emit a leading U+FFFD replacement char.
    while tail_start < total && (guard[tail_start] & 0xC0) == 0x80 {
        tail_start += 1;
    }
    let tail_str = String::from_utf8_lossy(&guard[tail_start..]).into_owned();
    (total, tail_text(&tail_str, max_tail_chars))
}

fn tail_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let tail = text
        .chars()
        .rev()
        .take(max_chars)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<String>();
    format!("...{tail}")
}

fn job_status_rank(status: &ShellStatus, stale: bool) -> u8 {
    if stale {
        return 4;
    }
    match status {
        ShellStatus::Running => 0,
        ShellStatus::Failed | ShellStatus::TimedOut => 1,
        ShellStatus::Killed => 2,
        ShellStatus::Completed => 3,
    }
}

/// Thread-safe wrapper for `ShellManager`
pub type SharedShellManager = Arc<Mutex<ShellManager>>;

/// Bridge [`SharedShellManager`] onto the portable
/// [`ShellManagerApi`] trait. A newtype is required (orphan rule); each
/// method locks the inner `std::sync::Mutex` synchronously and delegates to
/// the inherent [`ShellManager`] method — the pre-trait call sites did the
/// same under a single `.lock()` guard; the host mutex serializes concurrent
/// callers. The engine-core `ShellApi` impl (returning the reduced
/// `ShellExecResult`) lives in this module (`shell_manager`).
pub struct ShellManagerHost(pub SharedShellManager);

impl ShellManagerHost {
    /// Wait (up to the clamped `timeout_ms`) for `task_id` to leave the
    /// `Running` state, polling under a brief manager lock and sleeping with
    /// the lock released so concurrent `list_jobs` / `kill` / `write_stdin`
    /// callers are never serialized behind the wait.
    fn wait_until_settled(&self, task_id: &str, timeout_ms: u64) -> Result<()> {
        let timeout = Duration::from_millis(timeout_ms.clamp(1000, 600_000));
        let deadline = Instant::now() + timeout;
        loop {
            let running = {
                let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
                guard.poll_task_running(task_id)?
            };
            if !running || Instant::now() >= deadline {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Tool-facing rich shell surface. Delegates to the inherent
/// `ShellManager` methods (private ones like `get_output_delta` are visible
/// because this impl shares the module).
impl ShellManagerApi for ShellManagerHost {
    fn clear_foreground_background_request(&self) {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.clear_foreground_background_request();
    }

    fn set_sandbox_runtime(&self, runtime: SandboxRuntimeConfig) {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.set_sandbox_runtime(runtime);
    }

    fn sandbox_backend_id(&self) -> Option<String> {
        let guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.sandbox_backend_id()
    }

    fn execute_with_options_env(
        &self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: u64,
        background: bool,
        stdin_data: Option<&str>,
        tty: bool,
        policy_override: Option<ExecutionSandboxPolicy>,
        extra_env: HashMap<String, String>,
    ) -> anyhow::Result<ShellResult> {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.execute_with_options_env(
            command,
            working_dir,
            timeout_ms,
            background,
            stdin_data,
            tty,
            policy_override,
            extra_env,
        )
    }

    fn execute_interactive_with_policy_env(
        &self,
        command: &str,
        working_dir: Option<&str>,
        timeout_ms: u64,
        policy_override: Option<ExecutionSandboxPolicy>,
        extra_env: HashMap<String, String>,
    ) -> anyhow::Result<ShellResult> {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.execute_interactive_with_policy_env(
            command,
            working_dir,
            timeout_ms,
            policy_override,
            extra_env,
        )
    }

    fn write_stdin(&self, task_id: &str, input: &str, close: bool) -> anyhow::Result<()> {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.write_stdin(task_id, input, close)
    }

    fn kill(&self, task_id: &str) -> anyhow::Result<ShellResult> {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.kill(task_id)
    }

    fn kill_running(&self) -> anyhow::Result<Vec<ShellResult>> {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.kill_running()
    }

    fn take_foreground_background_request(&self) -> bool {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.take_foreground_background_request()
    }

    fn get_output(
        &self,
        task_id: &str,
        block: bool,
        timeout_ms: u64,
    ) -> anyhow::Result<ShellResult> {
        if block {
            self.wait_until_settled(task_id, timeout_ms)?;
        }
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.get_output(task_id, false, 0)
    }

    fn get_output_delta(
        &self,
        task_id: &str,
        wait: bool,
        timeout_ms: u64,
    ) -> anyhow::Result<ShellDeltaResult> {
        if wait {
            self.wait_until_settled(task_id, timeout_ms)?;
        }
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.get_output_delta(task_id, false, 0)
    }

    fn tag_linked_task(&self, task_id: &str, linked_task_id: Option<String>) -> anyhow::Result<()> {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.tag_linked_task(task_id, linked_task_id)
    }

    fn set_foreground_wait(&self, task_id: &str, foreground: bool) {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.set_foreground_wait(task_id, foreground)
    }

    fn list_jobs(&self) -> Vec<ShellJobSnapshot> {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.list_jobs()
    }

    fn inspect_job(&self, task_id: &str) -> anyhow::Result<ShellJobDetail> {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.inspect_job(task_id)
    }

    fn poll_delta(
        &self,
        task_id: &str,
        wait: bool,
        timeout_ms: u64,
    ) -> anyhow::Result<ShellDeltaResult> {
        self.get_output_delta(task_id, wait, timeout_ms)
    }

    fn request_foreground_background(&self) {
        let mut guard = self.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.request_foreground_background();
    }
}

/// Wrap a concrete [`SharedShellManager`] behind the portable
/// [`ShellManagerApi`] trait object. Used at the host→runtime boundary
/// (engine tool setup, `RuntimeToolServices` population, test contexts).
pub fn wrap_shell_manager(sm: SharedShellManager) -> Arc<dyn ShellManagerApi> {
    Arc::new(ShellManagerHost(sm))
}

/// Construct a new shared shell manager with default (no sandbox) policy and
/// the no-op terminal controller (raw mode is never enabled outside the CLI).
///
/// This is the portable default used by `ToolContext::new` in `spec.rs`. The
/// CLI overrides it with a crossterm-backed controller via
/// [`ShellManager::with_terminal_control`] wherever interactive raw-mode
/// save/restore around child spawn is required.
pub fn new_shared_shell_manager(workspace: PathBuf) -> SharedShellManager {
    Arc::new(Mutex::new(ShellManager::new(workspace)))
}

#[cfg(test)]
mod decide_sandbox_tests {
    use super::decide_sandbox;
    use codesmith_sandbox::runtime::{
        SandboxManager, SandboxPolicy as ExecutionSandboxPolicy, SandboxRuntimeConfig,
    };

    /// A policy that demands confinement, combined with a platform that
    /// cannot enforce any sandbox backend, must REFUSE execution
    /// (fail-closed) with a diagnosable `SANDBOX_UNAVAILABLE` reason that
    /// names the alternatives — never silently run the command unconfined.
    /// Regression guard: the pre-fix default (`fail_if_unavailable = false`)
    /// let exactly this case execute unconfined.
    #[test]
    fn sandbox_fail_closed_when_policy_requires_confinement_but_no_backend_enforces() {
        let mut manager = SandboxManager::new();
        manager.force_no_backend();
        let runtime = SandboxRuntimeConfig::default();

        let decision = decide_sandbox(
            &manager,
            &runtime,
            &ExecutionSandboxPolicy::ReadOnly,
            "ls -la",
            "ls",
        );

        assert!(
            decision.sandbox_requested,
            "read-only policy demands confinement"
        );
        assert!(!decision.sandbox_effective);
        assert!(
            decision.sandbox_fail_closed,
            "policy demands confinement + no enforcing backend must refuse, not fall back"
        );
        assert!(!decision.allows_execution());
        let reason = decision.sandbox_unavailable_reason.as_deref().unwrap_or("");
        assert!(
            reason.contains("SANDBOX_UNAVAILABLE"),
            "reason must be diagnosable as SANDBOX_UNAVAILABLE, got: {reason}"
        );
    }

    /// The documented degraded escape hatch: an explicit
    /// `fail_if_unavailable = false` keeps the run-unconfined fallback.
    #[test]
    fn sandbox_fail_open_only_with_explicit_opt_out() {
        let mut manager = SandboxManager::new();
        manager.force_no_backend();
        let runtime = SandboxRuntimeConfig {
            fail_if_unavailable: false,
            ..SandboxRuntimeConfig::default()
        };

        let decision = decide_sandbox(
            &manager,
            &runtime,
            &ExecutionSandboxPolicy::ReadOnly,
            "ls -la",
            "ls",
        );

        assert!(!decision.sandbox_effective);
        assert!(!decision.sandbox_fail_closed);
        assert!(decision.sandbox_fallback_allowed);
        assert!(decision.allows_execution());
    }
}

#[cfg(test)]
mod manager_tests {
    use super::*;
    use codesmith_sandbox::runtime::{
        SandboxFilesystemConfig, SandboxNetworkConfig, SandboxPolicy as ExecutionSandboxPolicy,
        SandboxRuntimeConfig,
    };

    fn temp_manager() -> (tempfile::TempDir, ShellManager) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let manager = ShellManager::new(tmp.path().to_path_buf());
        (tmp, manager)
    }

    /// Poll `task_id` (unlocked sleeps between polls) until it leaves the
    /// Running state, or panic after `deadline_ms`.
    #[cfg(unix)]
    fn settle(manager: &mut ShellManager, task_id: &str, deadline_ms: u64) {
        let deadline = Instant::now() + Duration::from_millis(deadline_ms);
        loop {
            let running = manager.poll_task_running(task_id).expect("poll task");
            if !running || Instant::now() >= deadline {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn noop_terminal_control_reports_no_raw_mode_and_toggles_nothing() {
        let control = NoopTerminalControl;
        assert!(!control.raw_mode_enabled());
        // The toggles are the no-op contract outside the CLI; calling them
        // must not panic or change the reported state.
        control.disable_raw_mode();
        control.enable_raw_mode();
        assert!(!control.raw_mode_enabled());
        assert!(
            !default_terminal_control().raw_mode_enabled(),
            "the default shared controller is the no-op"
        );
    }

    /// ESRCH tolerance: killing a group whose leader is long gone, a
    /// non-positive pgid, and `None` are all best-effort no-ops.
    #[cfg(unix)] // kill_process_group_of is unix-only; /usr/bin/true is not a
    // Windows path.
    #[test]
    fn kill_process_group_helpers_tolerate_missing_targets() {
        kill_process_group_of_opt(None);

        let mut child = Command::new("/usr/bin/true")
            .stdout(Stdio::null())
            .spawn()
            .expect("spawn true");
        let pid = child.id();
        let _ = child.wait();
        kill_process_group_of_opt(Some(pid));
        assert!(kill_process_group_of(pid).is_ok(), "ESRCH is tolerated");
        // u32::MAX as a pid_t is negative: the helper returns Ok without
        // signalling anything.
        assert!(kill_process_group_of(u32::MAX).is_ok());
    }

    /// A decision-level refusal renders as a failed, diagnosable result —
    /// never a silent unconfined run.
    #[test]
    fn sandbox_refusal_result_is_failed_and_denied() {
        let mut manager = codesmith_sandbox::runtime::SandboxManager::new();
        manager.force_no_backend();
        let decision = decide_sandbox(
            &manager,
            &SandboxRuntimeConfig::default(),
            &ExecutionSandboxPolicy::ReadOnly,
            "ls -la",
            "ls",
        );

        let result = sandbox_refusal_result(
            &decision,
            decision.sandbox_unavailable_reason.clone().expect("reason"),
        );

        assert_eq!(result.status, ShellStatus::Failed);
        assert!(result.sandbox_denied);
        assert!(
            result.sandbox_fail_closed,
            "the decision's refusal carries through"
        );
        assert!(
            result.stderr.contains("SANDBOX_UNAVAILABLE"),
            "{}",
            result.stderr
        );
        assert_eq!(result.stderr_len, result.stderr.len());
        assert!(result.task_id.is_none());
    }

    #[test]
    fn apply_runtime_filesystem_policy_maps_mode_strings_to_policies() {
        let mut runtime = SandboxRuntimeConfig::default();

        for (mode, expected) in [
            ("read-only", "read-only"),
            ("readonly", "read-only"),
            ("danger-full-access", "danger-full-access"),
            ("danger_full_access", "danger-full-access"),
            ("none", "danger-full-access"),
        ] {
            runtime.filesystem = SandboxFilesystemConfig {
                mode: Some(mode.to_string()),
                ..SandboxFilesystemConfig::default()
            };
            let mut policy = ExecutionSandboxPolicy::WorkspaceWrite {
                writable_roots: Vec::new(),
                network_access: false,
                exclude_tmpdir: true,
                exclude_slash_tmp: true,
            };
            apply_runtime_filesystem_policy(&mut policy, &runtime);
            assert_eq!(policy.name(), expected, "mode {mode:?}");
        }

        // external-sandbox carries the runtime's network switch.
        runtime.filesystem.mode = Some("external-sandbox".to_string());
        runtime.network = SandboxNetworkConfig {
            enabled: Some(false),
            ..SandboxNetworkConfig::default()
        };
        let mut policy = ExecutionSandboxPolicy::ReadOnly;
        apply_runtime_filesystem_policy(&mut policy, &runtime);
        assert_eq!(
            policy,
            ExecutionSandboxPolicy::ExternalSandbox {
                network_access: false
            },
            "network.enabled=false must reach the external policy"
        );

        // Unknown mode strings leave the caller's policy alone.
        runtime.filesystem.mode = Some("gibberish".to_string());
        let mut policy = ExecutionSandboxPolicy::ReadOnly;
        apply_runtime_filesystem_policy(&mut policy, &runtime);
        assert_eq!(policy, ExecutionSandboxPolicy::ReadOnly);
    }

    #[test]
    fn apply_runtime_filesystem_policy_merges_workspace_write_options() {
        let extra_root = PathBuf::from("/opt/extra");
        let runtime = SandboxRuntimeConfig {
            filesystem: SandboxFilesystemConfig {
                mode: Some("workspace-write".to_string()),
                writable_roots: vec![extra_root.clone()],
                allow_write: vec![PathBuf::from("/opt/allow")],
                exclude_tmpdir: Some(false),
                exclude_slash_tmp: Some(false),
                ..SandboxFilesystemConfig::default()
            },
            network: SandboxNetworkConfig {
                enabled: Some(true),
                allow_managed_domains_only: true,
                ..SandboxNetworkConfig::default()
            },
            ..SandboxRuntimeConfig::default()
        };
        let mut policy = ExecutionSandboxPolicy::WorkspaceWrite {
            writable_roots: vec![PathBuf::from("/ws")],
            network_access: false,
            exclude_tmpdir: true,
            exclude_slash_tmp: true,
        };
        apply_runtime_filesystem_policy(&mut policy, &runtime);

        let ExecutionSandboxPolicy::WorkspaceWrite {
            writable_roots,
            network_access,
            exclude_tmpdir,
            exclude_slash_tmp,
        } = policy
        else {
            panic!("workspace-write stays workspace-write");
        };
        assert!(writable_roots.contains(&PathBuf::from("/ws")));
        assert!(
            writable_roots.contains(&extra_root),
            "runtime roots are merged in"
        );
        assert!(writable_roots.contains(&PathBuf::from("/opt/allow")));
        assert!(
            !network_access,
            "allow_managed_domains_only must keep local backends network-restricted"
        );
        assert!(!exclude_tmpdir);
        assert!(!exclude_slash_tmp);
    }

    #[test]
    fn debug_and_accessors_report_manager_state() {
        let (tmp, mut manager) = temp_manager();
        manager.request_foreground_background();
        assert!(manager.take_foreground_background_request());
        assert!(!manager.take_foreground_background_request());
        manager.clear_foreground_background_request();

        manager.set_sandbox_policy(ExecutionSandboxPolicy::ReadOnly);
        assert_eq!(manager.sandbox_policy().name(), "read-only");
        assert_eq!(manager.default_workspace(), tmp.path());
        let _ = manager.is_sandbox_available(); // platform probe must not panic

        let debugged = format!("{manager:?}");
        assert!(debugged.contains("ShellManager"), "{debugged}");
        assert!(debugged.contains("default_workspace"), "{debugged}");

        // The alternate constructors wire the same surface.
        let sandboxed =
            ShellManager::with_sandbox(tmp.path().to_path_buf(), ExecutionSandboxPolicy::ReadOnly);
        assert_eq!(sandboxed.sandbox_policy().name(), "read-only");
        let runtime = SandboxRuntimeConfig {
            prefer_bwrap: true,
            ..SandboxRuntimeConfig::default()
        };
        let mut via_terminal = ShellManager::with_terminal_control(
            tmp.path().to_path_buf(),
            default_terminal_control(),
        );
        via_terminal.set_sandbox_runtime(runtime);
        assert_eq!(via_terminal.default_workspace(), tmp.path());
    }

    #[cfg(unix)] // spawns /bin/echo
    #[test]
    fn sync_execution_runs_a_short_command_and_reports_completion() {
        let (_tmp, mut manager) = temp_manager();

        let result = manager
            .execute("/bin/echo hello-from-sync", None, 5000, false)
            .expect("execute");

        assert_eq!(result.status, ShellStatus::Completed, "{result:?}");
        assert!(result.stdout.contains("hello-from-sync"));
        assert!(result.task_id.is_none(), "sync runs have no job id");
    }

    #[cfg(unix)] // cat / sleep under the platform shell
    #[test]
    fn sync_execution_feeds_stdin_and_clamps_timeouts() {
        let (_tmp, mut manager) = temp_manager();

        // stdin round-trip through `cat`.
        let result = manager
            .execute_with_options(
                "cat",
                None,
                5000,
                false,
                Some("piped-stdin-payload\n"),
                false,
                None,
            )
            .expect("execute with stdin");
        assert_eq!(result.status, ShellStatus::Completed);
        assert!(result.stdout.contains("piped-stdin-payload"), "{result:?}");

        // A timeout below the 1s clamp floor still fires: `sleep 30` with a
        // 1 ms request is clamped to 1000 ms and then killed.
        let started = Instant::now();
        let result = manager
            .execute("sleep 30", None, 1, false)
            .expect("execute");
        assert_eq!(result.status, ShellStatus::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "the timeout must not wait for the child"
        );
        // The other side of the clamp: the kill never comes before the
        // clamped deadline, and sleeping only ever over-waits.
        assert!(
            started.elapsed() >= Duration::from_millis(1000),
            "a 1 ms request is clamped up to the 1 s floor"
        );
    }

    #[cfg(unix)] // unix command string
    #[test]
    fn tty_sync_execution_is_rejected_with_the_remedy() {
        let (_tmp, mut manager) = temp_manager();

        let err = manager
            .execute_with_options("/bin/echo x", None, 5000, false, None, true, None)
            .expect_err("tty without background is a usage error");
        assert!(
            err.to_string().contains("TTY mode requires background"),
            "got: {err:#}"
        );
    }

    /// A grandchild that keeps the pipes open must not cost the child its own
    /// output: the readers publish as they read, not at EOF.
    #[cfg(unix)] // unix command string
    #[test]
    fn sync_output_survives_a_grandchild_holding_the_pipes() {
        let (_tmp, mut manager) = temp_manager();
        let result = manager
            .execute("echo parent-output; sleep 5 &", None, 10_000, false)
            .expect("execute");
        assert_eq!(result.status, ShellStatus::Completed, "{result:?}");
        assert!(result.stdout.contains("parent-output"), "{result:?}");
    }

    /// Interactive execution inherits the test process's stdio — a command
    /// that produces no output and exits 0 is observable through the result.
    #[cfg(unix)] // spawns /usr/bin/true
    #[test]
    fn interactive_execution_runs_to_completion_through_all_wrappers() {
        let (_tmp, mut manager) = temp_manager();
        let mut env = HashMap::new();
        env.insert("CODESMITH_TEST_MARKER".to_string(), "present".to_string());

        let direct = manager
            .execute_interactive("/usr/bin/true", None, 5000)
            .expect("execute_interactive");
        assert_eq!(direct.status, ShellStatus::Completed, "{direct:?}");

        let with_policy = manager
            .execute_interactive_with_policy("/usr/bin/true", None, 5000, None)
            .expect("with_policy");
        assert_eq!(with_policy.status, ShellStatus::Completed);

        let with_env = manager
            .execute_interactive_with_policy_env("/usr/bin/true", None, 5000, None, env)
            .expect("with_policy_env");
        assert_eq!(with_env.status, ShellStatus::Completed);
        assert!(with_env.duration_ms > 0);
    }

    #[cfg(unix)] // spawns /bin/echo
    #[test]
    fn background_job_lifecycle_covers_poll_output_delta_and_listing() {
        let (_tmp, mut manager) = temp_manager();

        let result = manager
            .execute("/bin/echo lifecycle-output", None, 10_000, true)
            .expect("spawn background");
        let task_id = result.task_id.expect("background run has an id");

        // A tagged link survives in the snapshot.
        manager
            .tag_linked_task(&task_id, Some("task-42".to_string()))
            .expect("tag");

        settle(&mut manager, &task_id, 10_000);

        let output = manager.get_output(&task_id, false, 0).expect("get_output");
        assert_eq!(output.status, ShellStatus::Completed);
        assert!(output.stdout.contains("lifecycle-output"), "{output:?}");

        // The first delta carries the body; a second read has nothing new.
        let first = manager.get_output_delta(&task_id, false, 0).expect("delta");
        assert!(first.result.stdout.contains("lifecycle-output"));
        let second = manager
            .get_output_delta(&task_id, false, 0)
            .expect("delta again");
        assert!(second.result.stdout.is_empty(), "the delta cursor advanced");
        assert_eq!(second.stdout_total_len, first.stdout_total_len);

        let detail = manager.inspect_job(&task_id).expect("inspect");
        assert_eq!(detail.snapshot.status, ShellStatus::Completed);
        assert_eq!(detail.snapshot.linked_task_id.as_deref(), Some("task-42"));
        assert!(detail.stdout.contains("lifecycle-output"));

        let jobs = manager.list_jobs();
        let job = jobs
            .iter()
            .find(|job| job.id == task_id)
            .expect("the finished job stays listed until cleanup");
        assert!(!job.stdin_available, "a finished job takes no stdin");

        let err = manager
            .inspect_job("shell_nope")
            .expect_err("unknown id must fail loud");
        assert!(err.to_string().contains("not found"), "{err:#}");
    }

    /// `list_jobs` is the host UI's poll, and where a completed job older
    /// than an hour is evicted. The sweep's `now` is moved forward instead of
    /// the finish time backward: an `Instant` from before the monotonic
    /// clock's epoch (boot) cannot be built, so a back-dated finish time
    /// needs a host that has been up for an hour. The job keeps its real one.
    #[cfg(unix)] // spawns /bin/echo; `settle` is unix-only
    #[test]
    fn list_jobs_evicts_a_completed_job_older_than_an_hour() {
        let (_tmp, mut manager) = temp_manager();

        let started = manager
            .execute("/bin/echo finished-long-ago", None, 10_000, true)
            .expect("spawn background");
        let task_id = started.task_id.expect("background run has an id");
        settle(&mut manager, &task_id, 10_000);

        // Just finished: still listed.
        assert!(
            manager.list_jobs().iter().any(|job| job.id == task_id),
            "a job that has just finished is still listed"
        );
        assert!(
            manager
                .processes
                .get(&task_id)
                .and_then(|shell| shell.finished_at)
                .is_some(),
            "a finished job carries its finish time"
        );
        let hour = Duration::from_secs(3600);
        let just_inside = Instant::now() + hour - Duration::from_secs(1);
        assert!(
            manager
                .list_jobs_at(just_inside)
                .iter()
                .any(|job| job.id == task_id),
            "an hour minus one second is still inside the retention"
        );
        assert!(
            manager
                .list_jobs_at(just_inside + Duration::from_secs(2))
                .is_empty(),
            "a completed job older than an hour is evicted by the list_jobs sweep"
        );
    }

    #[cfg(unix)] // spawns cat
    #[test]
    fn write_stdin_streams_into_a_running_job_and_kill_stops_it() {
        let (_tmp, mut manager) = temp_manager();

        let result = manager
            .execute("cat", None, 30_000, true)
            .expect("spawn cat");
        let task_id = result.task_id.expect("id");

        manager
            .write_stdin(&task_id, "abc", false)
            .expect("write stdin");
        // `cat` echoes a partial read at once. The job is Running until its
        // stdin closes, so "still running" says nothing about the write:
        // poll the deltas, bounded, until the written bytes come back.
        let mut echoed = false;
        for _ in 0..250 {
            let delta = manager.get_output_delta(&task_id, false, 0).expect("delta");
            if delta.result.stdout.contains("abc") {
                echoed = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(echoed, "the stdin write must reach the job and come back");

        let err = manager
            .write_stdin("shell_missing", "x", false)
            .expect_err("unknown id");
        assert!(err.to_string().contains("not found"));

        let killed = manager.kill(&task_id).expect("kill");
        assert_eq!(killed.status, ShellStatus::Killed);

        // kill_running on an empty table is an empty vec; unknown kill ids
        // fail loud.
        assert!(manager.kill_running().expect("kill_running").is_empty());
        assert!(manager.kill("shell_missing").is_err());
    }

    /// A running job is killed wholesale and reported.
    #[cfg(unix)] // spawns sleep 30
    #[test]
    fn kill_running_takes_out_every_running_job() {
        let (_tmp, mut manager) = temp_manager();

        let first = manager
            .execute("sleep 30", None, 30_000, true)
            .expect("spawn")
            .task_id
            .expect("id");
        let second = manager
            .execute("sleep 30", None, 30_000, true)
            .expect("spawn")
            .task_id
            .expect("id");

        let results = manager.kill_running().expect("kill_running");
        assert_eq!(results.len(), 2, "both running jobs are killed");
        assert!(results.iter().all(|r| r.status == ShellStatus::Killed));
        let _ = (first, second);
    }

    /// Output beyond the truncation threshold is head+tail with the
    /// omission accounting filled in.
    #[cfg(unix)] // yes | head pipeline
    #[test]
    fn oversized_output_is_truncated_with_metadata() {
        let (_tmp, mut manager) = temp_manager();

        let result = manager
            .execute("yes hello-truncation | head -c 200000", None, 10_000, false)
            .expect("execute");

        assert_eq!(result.status, ShellStatus::Completed);
        assert!(
            result.stdout_truncated,
            "200 KiB must be truncated: {result:?}"
        );
        assert!(result.stdout.len() < result.stdout_len);
        assert!(result.stdout_omitted > 0);
        assert!(
            result.stdout.contains("Output truncated"),
            "{}",
            result.stdout
        );
        assert!(result.stdout.contains("hello-truncation"));
    }

    #[test]
    fn delta_and_tail_helpers_read_char_boundaries() {
        // Delta: two reads advance the cursor.
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(b"abcdef".to_vec()));
        let mut cursor = 0;
        let (delta, total) = take_delta_from_buffer(&buffer, &mut cursor);
        assert_eq!(String::from_utf8_lossy(&delta), "abcdef");
        assert_eq!(total, 6);
        buffer.lock().unwrap().extend_from_slice(b"gh");
        let (delta, total) = take_delta_from_buffer(&buffer, &mut cursor);
        assert_eq!(String::from_utf8_lossy(&delta), "gh");
        assert_eq!(total, 8);

        // A multi-byte character cut in half waits for its other half: the
        // first delta stops before it, the next starts with it.
        let han = "汉".as_bytes();
        let split: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(b"ab".to_vec()));
        split.lock().unwrap().extend_from_slice(&han[..2]);
        let mut split_cursor = 0;
        let (delta, _) = take_delta_from_buffer(&split, &mut split_cursor);
        assert_eq!(String::from_utf8_lossy(&delta), "ab");
        assert_eq!(split_cursor, 2);
        split.lock().unwrap().extend_from_slice(&han[2..]);
        let (delta, _) = take_delta_from_buffer(&split, &mut split_cursor);
        assert_eq!(String::from_utf8_lossy(&delta), "汉");

        // A cursor past the end clamps instead of panicking.
        let mut over = 100;
        let (delta, total) = take_delta_from_buffer(&buffer, &mut over);
        assert!(delta.is_empty());
        assert_eq!(total, 8);

        // Tail: a cut in the middle of a multi-byte sequence snaps forward,
        // so no leading replacement character appears.
        let text = format!("{}{}", "z".repeat(40), "汉字".repeat(40));
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(text.clone().into_bytes()));
        let (total, tail) = tail_from_buffer(&buffer, 10);
        assert_eq!(total, text.len());
        assert!(tail.starts_with("..."), "long tails are capped: {tail:?}");
        assert!(
            !tail.contains('\u{fffd}'),
            "boundary must snap to a char: {tail:?}"
        );
        assert!(tail.chars().count() <= 14, "cap plus ellipsis: {tail:?}");

        // Short buffers come back whole.
        let buffer: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new("short".as_bytes().to_vec()));
        let (_, tail) = tail_from_buffer(&buffer, 100);
        assert_eq!(tail, "short");

        // An empty stderr-shaped slot is an empty tail.
        let empty: Arc<Mutex<Vec<u8>>> = Arc::new(Mutex::new(Vec::new()));
        assert_eq!(tail_from_buffer(&empty, 10), (0, String::new()));
    }

    /// The host bridge covers the same surface hosts call: blocking waits
    /// settle through `wait_until_settled`, and every delegating method
    /// round-trips.
    #[cfg(unix)] // spawns /bin/echo and /usr/bin/true
    #[test]
    fn shell_manager_host_bridge_delegates_the_whole_surface() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let shared: SharedShellManager =
            Arc::new(Mutex::new(ShellManager::new(tmp.path().to_path_buf())));
        let host = wrap_shell_manager(Arc::clone(&shared));

        host.request_foreground_background();
        assert!(host.take_foreground_background_request());
        host.clear_foreground_background_request();
        host.set_sandbox_runtime(SandboxRuntimeConfig::default());

        let spawned = host
            .execute_with_options_env(
                "/bin/echo bridged",
                None,
                10_000,
                true,
                None,
                false,
                None,
                HashMap::new(),
            )
            .expect("spawn via bridge");
        let task_id = spawned.task_id.expect("id");

        // The blocking read settles (the echo job finishes on its own).
        let output = host.get_output(&task_id, true, 5000).expect("blocked read");
        assert_eq!(output.status, ShellStatus::Completed);
        assert!(output.stdout.contains("bridged"));

        let delta = host
            .get_output_delta(&task_id, false, 0)
            .expect("delta via bridge");
        assert!(delta.command.contains("echo bridged"));

        host.tag_linked_task(&task_id, None)
            .expect("tag via bridge");
        assert!(host.list_jobs().iter().any(|job| job.id == task_id));
        assert!(
            host.inspect_job(&task_id)
                .expect("inspect via bridge")
                .snapshot
                .id
                == task_id
        );
        assert_eq!(
            host.poll_delta(&task_id, false, 0)
                .expect("poll_delta")
                .result
                .status,
            ShellStatus::Completed
        );

        let killed = host.kill(&task_id).expect("kill via bridge");
        assert_eq!(killed.status, ShellStatus::Killed);
        assert!(host.kill_running().expect("kill_running").is_empty());

        host.write_stdin("shell_none", "x", false)
            .expect_err("unknown id fails through the bridge too");

        // The interactive wrapper also crosses the bridge.
        let interactive = host
            .execute_interactive_with_policy_env("/usr/bin/true", None, 5000, None, HashMap::new())
            .expect("interactive via bridge");
        assert_eq!(interactive.status, ShellStatus::Completed);

        // A blocking wait on an unknown id reports the missing task instead
        // of hanging: `wait_until_settled` propagates the error.
        let err = host
            .get_output("shell_missing", true, 1000)
            .expect_err("unknown id must surface");
        assert!(err.to_string().contains("not found"), "{err:#}");
    }
}

#[cfg(test)]
mod backend_task_tests {
    use super::*;
    use codesmith_sandbox::runtime::{
        FsIsolation, NetworkControl, SandboxBackendCapabilities, SandboxTaskSpawn,
    };

    /// In-memory task-plane backend for the lifecycle tests: `spawn` hands
    /// out a fixed output script; `status` stays `Running` until a task has
    /// been polled `exit_on_poll` times, then reports `Exited(0)` (or the
    /// configured exit code).
    #[derive(Debug)]
    struct StubPlaneBackend {
        state: std::sync::Mutex<StubState>,
        denial: bool,
    }

    #[derive(Debug, Default)]
    struct StubState {
        spawn_count: usize,
        polls: HashMap<String, usize>,
        killed: Vec<String>,
        cleaned: Vec<String>,
        last_policy: Option<String>,
        /// `usize::MAX` never exits (kill tests).
        exit_on_poll: usize,
        exit_code: i32,
    }

    impl StubPlaneBackend {
        fn exiting(exit_code: i32) -> Self {
            Self {
                state: std::sync::Mutex::new(StubState {
                    exit_on_poll: 1,
                    exit_code,
                    ..StubState::default()
                }),
                denial: false,
            }
        }
    }

    #[async_trait::async_trait]
    impl SandboxBackend for StubPlaneBackend {
        fn id(&self) -> &'static str {
            "stub-plane"
        }

        fn capabilities(&self) -> SandboxBackendCapabilities {
            SandboxBackendCapabilities {
                fs_isolation: FsIsolation::Container,
                network: NetworkControl::OnOff,
                requires_linux_host: false,
                interactive: false,
            }
        }

        fn classify_denial(&self, exit_code: i32, _output: &str) -> Option<String> {
            (self.denial && exit_code != 0).then(|| "stub policy denied".to_string())
        }

        fn task_plane(&self) -> Option<&dyn codesmith_sandbox::runtime::SandboxTaskPlane> {
            Some(self)
        }

        async fn exec(
            &self,
            _request: SandboxExecRequest,
        ) -> Result<codesmith_sandbox::runtime::SandboxOutput> {
            unimplemented!("stub plane routes through the task plane, not exec")
        }
    }

    impl codesmith_sandbox::runtime::SandboxTaskPlane for StubPlaneBackend {
        fn spawn(&self, request: SandboxExecRequest) -> Result<SandboxTaskSpawn> {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.spawn_count += 1;
            state.last_policy = Some(request.policy.name().to_string());
            let task = format!("stubtask-{}", state.spawn_count);
            Ok(SandboxTaskSpawn {
                task,
                stdout: Box::new(std::io::Cursor::new(b"stub output\n".to_vec())),
                stderr: None,
            })
        }

        fn status(&self, task: &str) -> Result<codesmith_sandbox::runtime::SandboxTaskStatus> {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let polls = state.polls.entry(task.to_string()).or_insert(0);
            *polls += 1;
            if *polls >= state.exit_on_poll {
                Ok(codesmith_sandbox::runtime::SandboxTaskStatus::Exited(
                    state.exit_code,
                ))
            } else {
                Ok(codesmith_sandbox::runtime::SandboxTaskStatus::Running)
            }
        }

        fn kill(&self, task: &str) -> Result<()> {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .killed
                .push(task.to_string());
            Ok(())
        }

        fn cleanup(&self, task: &str) -> Result<()> {
            self.state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .cleaned
                .push(task.to_string());
            Ok(())
        }
    }

    /// One-shot backend (no task plane) for the fail-closed refusal test.
    #[derive(Debug)]
    struct StubOneShotBackend;

    #[async_trait::async_trait]
    impl SandboxBackend for StubOneShotBackend {
        fn id(&self) -> &'static str {
            "stub-oneshot"
        }

        fn capabilities(&self) -> SandboxBackendCapabilities {
            SandboxBackendCapabilities {
                fs_isolation: FsIsolation::RemoteService,
                network: NetworkControl::OnOff,
                requires_linux_host: false,
                interactive: false,
            }
        }

        async fn exec(
            &self,
            _request: SandboxExecRequest,
        ) -> Result<codesmith_sandbox::runtime::SandboxOutput> {
            Err(anyhow!(
                "one-shot exec must not be reached from the manager"
            ))
        }
    }

    fn settle(manager: &mut ShellManager, task_id: &str) -> ShellResult {
        for _ in 0..100 {
            if !manager.poll_task_running(task_id).unwrap_or(false) {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        manager.get_output(task_id, false, 0).expect("settled")
    }

    #[test]
    fn backend_task_lifecycle_completes_and_cleans_up() {
        let backend = Arc::new(StubPlaneBackend::exiting(0));
        let mut manager = ShellManager::new(std::env::temp_dir());
        manager.set_sandbox_backend(Some(backend.clone()));

        let spawned = manager
            .execute_with_options_env(
                "echo hi",
                None,
                5_000,
                true,
                None,
                false,
                None,
                HashMap::new(),
            )
            .expect("spawn via backend");
        let task_id = spawned.task_id.expect("task id");
        assert_eq!(spawned.status, ShellStatus::Running);
        assert!(spawned.sandbox_effective, "backend enforcing decision");
        assert_eq!(spawned.sandbox_backend.as_deref(), Some("stub-plane"));
        // The decision's backend id is authoritative for both stamps.
        assert_eq!(spawned.sandbox_type.as_deref(), Some("stub-plane"));

        let settled = settle(&mut manager, &task_id);
        assert_eq!(settled.status, ShellStatus::Completed);
        assert_eq!(settled.exit_code, Some(0));
        assert!(settled.stdout.contains("stub output"), "{}", settled.stdout);
        assert!(!settled.sandbox_denied);

        let state = backend.state.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(state.spawn_count, 1, "exactly one backend task");
        assert_eq!(
            state.cleaned.len(),
            1,
            "finished task resources released (docker rm)"
        );
        assert!(state.killed.is_empty(), "completed task is not killed");
        assert_eq!(state.last_policy.as_deref(), Some("workspace-write"));
    }

    #[test]
    fn backend_foreground_waits_for_settlement() {
        let backend = Arc::new(StubPlaneBackend::exiting(0));
        let mut manager = ShellManager::new(std::env::temp_dir());
        manager.set_sandbox_backend(Some(backend));

        let result = manager
            .execute_with_options_env(
                "echo fg",
                None,
                5_000,
                false,
                None,
                false,
                None,
                HashMap::new(),
            )
            .expect("foreground via backend");
        assert_eq!(result.status, ShellStatus::Completed);
        assert_eq!(result.exit_code, Some(0));
        assert!(result.stdout.contains("stub output"));
    }

    #[test]
    fn backend_denial_classification_surfaces_on_the_result() {
        let mut stub = StubPlaneBackend::exiting(1);
        stub.denial = true;
        let backend = Arc::new(stub);
        let mut manager = ShellManager::new(std::env::temp_dir());
        manager.set_sandbox_backend(Some(backend));

        let spawned = manager
            .execute_with_options_env(
                "touch /etc/x",
                None,
                5_000,
                true,
                None,
                false,
                None,
                HashMap::new(),
            )
            .expect("spawn");
        let task_id = spawned.task_id.expect("task id");
        let settled = settle(&mut manager, &task_id);
        assert_eq!(settled.status, ShellStatus::Failed);
        assert_eq!(settled.exit_code, Some(1));
        assert!(
            settled.sandbox_denied,
            "backend-classified denial must reach the result"
        );
    }

    #[test]
    fn backend_kill_routes_through_the_plane() {
        let backend = Arc::new(StubPlaneBackend {
            state: std::sync::Mutex::new(StubState {
                exit_on_poll: usize::MAX,
                ..StubState::default()
            }),
            denial: false,
        });
        let mut manager = ShellManager::new(std::env::temp_dir());
        manager.set_sandbox_backend(Some(backend.clone()));

        let spawned = manager
            .execute_with_options_env(
                "sleep 60",
                None,
                60_000,
                true,
                None,
                false,
                None,
                HashMap::new(),
            )
            .expect("spawn");
        let task_id = spawned.task_id.expect("task id");
        let killed = manager.kill(&task_id).expect("kill");
        assert_eq!(killed.status, ShellStatus::Killed);
        let state = backend.state.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(state.killed.len(), 1, "kill delivered to the plane");
        assert_eq!(state.cleaned.len(), 1, "killed task cleaned up");
    }

    #[test]
    fn one_shot_backend_fails_closed_on_the_manager_path() {
        let backend = Arc::new(StubOneShotBackend);
        let mut manager = ShellManager::new(std::env::temp_dir());
        manager.set_sandbox_backend(Some(backend));

        let result = manager
            .execute_with_options_env(
                "echo hi",
                None,
                5_000,
                true,
                None,
                false,
                None,
                HashMap::new(),
            )
            .expect("refusal result, not an error");
        assert_eq!(result.status, ShellStatus::Failed);
        assert!(result.sandbox_fail_closed, "must fail closed");
        assert!(
            result.stderr.contains("no background-task plane"),
            "{}",
            result.stderr
        );
        assert!(result.task_id.is_none(), "nothing may spawn while refusing");
    }

    #[test]
    fn backend_excluded_command_runs_unconfined_in_the_backend() {
        let backend = Arc::new(StubPlaneBackend::exiting(0));
        let mut manager = ShellManager::new(std::env::temp_dir());
        manager.set_sandbox_backend(Some(backend.clone()));
        let runtime = SandboxRuntimeConfig {
            excluded_commands: vec!["echo".to_string()],
            ..SandboxRuntimeConfig::default()
        };
        manager.set_sandbox_runtime(runtime);

        let spawned = manager
            .execute_with_options_env(
                "echo hi",
                None,
                5_000,
                true,
                None,
                false,
                None,
                HashMap::new(),
            )
            .expect("spawn");
        let task_id = spawned.task_id.expect("still routed through the backend");
        assert!(
            !spawned.sandbox_effective,
            "exclusion drops the confinement claim"
        );
        // The decision reports the excluded *program* (the dispatcher's
        // shell path, e.g. `/bin/zsh`) — same shape as the local plane.
        assert!(
            spawned.sandbox_excluded_command.is_some(),
            "exclusion is reported"
        );
        let settled = settle(&mut manager, &task_id);
        assert_eq!(settled.status, ShellStatus::Completed);
        let state = backend.state.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            state.last_policy.as_deref(),
            Some("danger-full-access"),
            "exclusion drops confinement flags, not containerization"
        );
    }
}
