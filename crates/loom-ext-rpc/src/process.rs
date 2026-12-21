//! Child process lifecycle and JSON-RPC transport for an RPC extension.

use std::collections::BTreeMap;
use std::fmt;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use loom_core::{CancellationToken, ErrorKind, ErrorPhase, LoomError, ToolUpdateSender};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::connection::{ProgressGuard, RpcConnection};
use crate::protocol::DEFAULT_MAX_MESSAGE_BYTES;

/// Default time to wait for a child to exit after stdin closes before kill.
pub const DEFAULT_SHUTDOWN_GRACE: Duration = Duration::from_millis(1000);
/// Default cap for one buffered stderr line before excess bytes are discarded.
pub const DEFAULT_MAX_STDERR_LINE_BYTES: usize = 64 * 1024;
/// Brief window after `SIGTERM` before escalating to `SIGKILL` on Unix.
#[cfg(unix)]
const SIGTERM_GRACE: Duration = Duration::from_millis(100);

/// Launch configuration for one RPC extension process.
///
/// `env` is merged over the host's inherited environment; `cwd` is only set
/// when present. This is not a sandbox: the child runs with the same user
/// privileges as the host process.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcProcessConfig {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
}

impl RpcProcessConfig {
    pub fn new(command: impl Into<String>) -> Self {
        Self {
            command: command.into(),
            ..Self::default()
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), value.into());
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }
}

/// Transport limits for one RPC process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RpcLimits {
    pub max_message_bytes: usize,
    pub shutdown_grace: Duration,
    pub max_stderr_line_bytes: usize,
}

impl Default for RpcLimits {
    fn default() -> Self {
        Self {
            max_message_bytes: DEFAULT_MAX_MESSAGE_BYTES,
            shutdown_grace: DEFAULT_SHUTDOWN_GRACE,
            max_stderr_line_bytes: DEFAULT_MAX_STDERR_LINE_BYTES,
        }
    }
}

/// Observed child exit state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RpcExit {
    pub code: Option<i32>,
    pub success: bool,
}

struct ProcessShared {
    pid: u32,
    label: String,
    connection: RpcConnection,
    limits: RpcLimits,
    shutdown_requested: AtomicBool,
    input_closed: Arc<AtomicBool>,
    exit: Mutex<Option<RpcExit>>,
}

struct ProcessInner {
    shared: Arc<ProcessShared>,
    supervisor: Mutex<Option<JoinHandle<()>>>,
    stderr_thread: Mutex<Option<JoinHandle<()>>>,
    shutdown_lock: Mutex<()>,
}

/// Handle to one running JSON-RPC extension process. Cloning shares the child
/// and connection; dropping the last clone reaps the child.
#[derive(Clone)]
pub struct RpcProcess {
    inner: Arc<ProcessInner>,
}

impl fmt::Debug for RpcProcess {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RpcProcess")
            .field("pid", &self.pid())
            .field("exited", &self.has_exited())
            .finish()
    }
}

impl RpcProcess {
    /// Spawns the child with piped stdin/stdout/stderr and starts its reader,
    /// writer, stderr-drain, and supervisor threads.
    pub fn spawn(config: RpcProcessConfig, limits: RpcLimits) -> Result<Self, LoomError> {
        if config.command.trim().is_empty() {
            return Err(LoomError::config(
                "RPC extension process command must not be empty",
            ));
        }
        let mut command = Command::new(&config.command);
        command.args(&config.args);
        command.envs(&config.env);
        if let Some(cwd) = &config.cwd {
            command.current_dir(cwd);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        configure_process_group(&mut command);
        let mut child = command.spawn().map_err(|error| {
            LoomError::config(format!(
                "failed to spawn RPC extension command `{}`: {error}",
                config.command
            ))
        })?;
        let pid = child.id();
        let (stdin, stdout, stderr) =
            match take_child_pipes(child.stdin.take(), child.stdout.take(), child.stderr.take()) {
                Ok(pipes) => pipes,
                Err(error) => {
                    kill_and_reap(&mut child);
                    return Err(error);
                }
            };
        let label = config.command.clone();
        let input_closed = Arc::new(AtomicBool::new(false));
        let connection = match RpcConnection::new(
            Box::new(stdout),
            Box::new(stdin),
            label.clone(),
            limits.max_message_bytes,
            Some(Arc::clone(&input_closed)),
        ) {
            Ok(connection) => connection,
            Err(error) => {
                kill_and_reap(&mut child);
                return Err(error);
            }
        };
        let max_stderr_line_bytes = limits.max_stderr_line_bytes.max(1);
        let shared = Arc::new(ProcessShared {
            pid,
            label: label.clone(),
            connection,
            limits,
            shutdown_requested: AtomicBool::new(false),
            input_closed,
            exit: Mutex::new(None),
        });
        let stderr_label = label.clone();
        let stderr_handle = match thread::Builder::new()
            .name("loom-ext-rpc-stderr".to_string())
            .spawn(move || stderr_loop(stderr, stderr_label, max_stderr_line_bytes))
        {
            Ok(handle) => handle,
            Err(error) => {
                kill_and_reap(&mut child);
                let connection = shared.connection.clone();
                connection.fail_closed(LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to spawn extension stderr thread: {error}"),
                ));
                connection.close_input();
                connection.join_background();
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to spawn extension stderr thread: {error}"),
                ));
            }
        };
        let child_slot = Arc::new(Mutex::new(Some(child)));
        let supervisor_slot = Arc::clone(&child_slot);
        let supervisor_shared = Arc::clone(&shared);
        let supervisor_handle = match thread::Builder::new()
            .name("loom-ext-rpc-supervisor".to_string())
            .spawn(move || {
                let child = supervisor_slot
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take();
                if let Some(child) = child {
                    supervisor_loop(supervisor_shared, child);
                }
            }) {
            Ok(handle) => handle,
            Err(error) => {
                let child = child_slot
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .take();
                if let Some(mut child) = child {
                    kill_and_reap(&mut child);
                }
                let connection = shared.connection.clone();
                connection.fail_closed(LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to spawn extension supervisor thread: {error}"),
                ));
                connection.close_input();
                connection.join_background();
                let _ = stderr_handle.join();
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    format!("failed to spawn extension supervisor thread: {error}"),
                ));
            }
        };
        Ok(Self {
            inner: Arc::new(ProcessInner {
                shared,
                supervisor: Mutex::new(Some(supervisor_handle)),
                stderr_thread: Mutex::new(Some(stderr_handle)),
                shutdown_lock: Mutex::new(()),
            }),
        })
    }

    pub fn pid(&self) -> u32 {
        self.inner.shared.pid
    }

    pub fn has_exited(&self) -> bool {
        self.inner
            .shared
            .exit
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some()
    }

    pub fn exit_status(&self) -> Option<RpcExit> {
        *self
            .inner
            .shared
            .exit
            .lock()
            .unwrap_or_else(|error| error.into_inner())
    }

    pub fn exit_code(&self) -> Option<i32> {
        self.exit_status().and_then(|exit| exit.code)
    }

    /// Sends one JSON-RPC request and waits up to `timeout`.
    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, LoomError> {
        self.inner
            .shared
            .connection
            .request(method, params, timeout)
            .await
    }

    /// Sends one JSON-RPC notification.
    pub fn notify(&self, method: &str, params: Value) -> Result<(), LoomError> {
        self.inner.shared.connection.notify(method, params)
    }

    /// Closes stdin, waits the configured grace period, then kills and reaps
    /// the child. Idempotent and safe to call from `Drop`.
    pub fn shutdown(&self) {
        self.inner.shutdown_blocking();
    }

    pub(crate) async fn request_cancellable(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
        cancel_notification: Option<(&str, Value)>,
    ) -> Result<Value, LoomError> {
        self.inner
            .shared
            .connection
            .request_cancellable(method, params, timeout, cancel, cancel_notification)
            .await
    }

    pub(crate) fn register_progress(
        &self,
        call_id: impl Into<String>,
        sender: ToolUpdateSender,
    ) -> ProgressGuard {
        self.inner
            .shared
            .connection
            .register_progress(call_id, sender)
    }
}

impl ProcessInner {
    fn shutdown_blocking(&self) {
        let _guard = self
            .shutdown_lock
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        self.shared.shutdown_requested.store(true, Ordering::SeqCst);
        self.shared.connection.close_input();
        let supervisor = self
            .supervisor
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(handle) = supervisor {
            let _ = handle.join();
        }
        let has_exit = self
            .shared
            .exit
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some();
        if !has_exit {
            let mut exit = self.shared.exit.lock().unwrap_or_else(|e| e.into_inner());
            *exit = Some(RpcExit {
                code: None,
                success: false,
            });
            drop(exit);
            self.shared.connection.fail_closed(
                LoomError::new(
                    ErrorKind::Upstream,
                    format!(
                        "extension process exited: supervisor stopped for `{}`",
                        self.shared.label
                    ),
                )
                .with_phase(ErrorPhase::Transport),
            );
        } else {
            self.shared.connection.fail_closed(
                LoomError::new(
                    ErrorKind::Upstream,
                    format!("extension process exited for `{}`", self.shared.label),
                )
                .with_phase(ErrorPhase::Transport),
            );
        }
        let stderr = self
            .stderr_thread
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        if let Some(handle) = stderr {
            let _ = handle.join();
        }
        self.shared.connection.join_background();
    }
}

impl Drop for ProcessInner {
    fn drop(&mut self) {
        self.shutdown_blocking();
    }
}

fn supervisor_loop(shared: Arc<ProcessShared>, mut child: Child) {
    let mut shutdown_started: Option<Instant> = None;
    let mut deadline: Option<Instant> = None;
    loop {
        let shutting_down = shared.shutdown_requested.load(Ordering::SeqCst);
        if shutting_down && deadline.is_none() {
            let started = *shutdown_started.get_or_insert_with(Instant::now);
            if shared.input_closed.load(Ordering::SeqCst) {
                // The grace period starts only once stdin is actually closed;
                // starting it when shutdown is requested lets a queued or
                // blocked writer burn the grace before the child sees EOF.
                deadline = Some(Instant::now() + shared.limits.shutdown_grace);
            } else if started.elapsed() >= shared.limits.shutdown_grace {
                // The writer never released stdin; kill rather than wait past
                // the grace period indefinitely.
                deadline = Some(Instant::now());
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                // Reap any orphaned grandchildren holding inherited stdio FDs.
                kill_process_group_force(shared.pid);
                finish_process(&shared, status, shutting_down);
                return;
            }
            Ok(None) => {}
            Err(error) => {
                terminate_child_group(&mut child, shared.pid);
                match child.wait() {
                    Ok(status) => finish_process(&shared, status, shutting_down),
                    Err(wait_error) => {
                        record_exit(
                            &shared,
                            RpcExit {
                                code: None,
                                success: false,
                            },
                        );
                        shared.connection.fail_closed(
                            LoomError::new(
                                ErrorKind::Upstream,
                                format!(
                                    "extension process exited: wait failed for `{}`: {wait_error} (initial error: {error})",
                                    shared.label
                                ),
                            )
                            .with_phase(ErrorPhase::Transport),
                        );
                    }
                }
                return;
            }
        }
        if let Some(deadline) = deadline
            && Instant::now() >= deadline
        {
            terminate_child_group(&mut child, shared.pid);
            match child.wait() {
                Ok(status) => finish_process(&shared, status, true),
                Err(error) => {
                    record_exit(
                        &shared,
                        RpcExit {
                            code: None,
                            success: false,
                        },
                    );
                    shared.connection.fail_closed(
                        LoomError::new(
                            ErrorKind::Upstream,
                            format!(
                                "extension process exited: failed to reap `{}`: {error}",
                                shared.label
                            ),
                        )
                        .with_phase(ErrorPhase::Transport),
                    );
                }
            }
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn finish_process(shared: &ProcessShared, status: ExitStatus, shutting_down: bool) {
    record_exit(
        shared,
        RpcExit {
            code: status.code(),
            success: status.success(),
        },
    );
    let message = if shutting_down {
        format!("extension process exited: {status}")
    } else {
        format!("extension process exited unexpectedly: {status}")
    };
    shared.connection.fail_closed(
        LoomError::new(ErrorKind::Upstream, message).with_phase(ErrorPhase::Transport),
    );
}

fn record_exit(shared: &ProcessShared, exit: RpcExit) {
    let mut slot = shared
        .exit
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    if slot.is_none() {
        *slot = Some(exit);
    }
}

fn stderr_loop(stderr: ChildStderr, label: String, max_line_bytes: usize) {
    let mut reader = BufReader::new(stderr);
    let mut buffer = Vec::new();
    loop {
        match read_bounded_stderr_line(&mut reader, &mut buffer, max_line_bytes) {
            Ok(Some(truncated)) => {
                let line = String::from_utf8_lossy(&buffer);
                tracing::debug!(
                    target: "loom_ext_rpc",
                    extension = %label,
                    truncated,
                    stderr = %line.trim_end(),
                    "extension stderr"
                );
            }
            Ok(None) => break,
            Err(_) => break,
        }
    }
}

/// Reads one stderr line into `buffer`, capping buffered bytes at `max_bytes`
/// and discarding the remainder until `\n` or EOF. Returns `Ok(Some(truncated))`
/// for a line, or `Ok(None)` on EOF with no buffered data.
pub(crate) fn read_bounded_stderr_line<R: BufRead>(
    reader: &mut R,
    buffer: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<bool>> {
    buffer.clear();
    let cap = max_bytes.max(1);
    let mut truncated = false;
    let mut saw_any = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if saw_any {
                Ok(Some(truncated))
            } else {
                Ok(None)
            };
        }
        saw_any = true;
        match available.iter().position(|byte| *byte == b'\n') {
            Some(pos) => {
                let segment = &available[..=pos];
                append_capped(buffer, segment, cap, &mut truncated);
                let consume = pos + 1;
                reader.consume(consume);
                return Ok(Some(truncated));
            }
            None => {
                append_capped(buffer, available, cap, &mut truncated);
                let consume = available.len();
                reader.consume(consume);
            }
        }
    }
}

pub(crate) fn append_capped(buffer: &mut Vec<u8>, chunk: &[u8], cap: usize, truncated: &mut bool) {
    let remaining = cap.saturating_sub(buffer.len());
    if remaining == 0 {
        if !chunk.is_empty() {
            *truncated = true;
        }
        return;
    }
    if chunk.len() <= remaining {
        buffer.extend_from_slice(chunk);
    } else {
        buffer.extend_from_slice(&chunk[..remaining]);
        *truncated = true;
    }
}

fn take_child_pipes(
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
) -> Result<(ChildStdin, ChildStdout, ChildStderr), LoomError> {
    let stdin = require_pipe(stdin, "stdin")?;
    let stdout = require_pipe(stdout, "stdout")?;
    let stderr = require_pipe(stderr, "stderr")?;
    Ok((stdin, stdout, stderr))
}

fn require_pipe<T>(pipe: Option<T>, name: &str) -> Result<T, LoomError> {
    pipe.ok_or_else(|| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to capture extension process {name}"),
        )
    })
}

fn kill_and_reap(child: &mut Child) {
    terminate_child_group(child, child.id());
    let _ = child.wait();
}

#[cfg(unix)]
pub(crate) fn configure_process_group(command: &mut Command) {
    use std::os::unix::process::CommandExt;
    // SAFETY: setpgid(0, 0) is async-signal-safe and isolates the child and its
    // descendants in a dedicated process group for clean teardown.
    unsafe {
        command.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[cfg(not(unix))]
pub(crate) fn configure_process_group(_command: &mut Command) {}

#[cfg(unix)]
pub(crate) fn kill_process_group(pgid: u32, signal: libc::c_int) {
    if let Ok(pgid) = libc::pid_t::try_from(pgid)
        && pgid > 0
    {
        // SAFETY: pgid is the positive process group id created via setpgid(0, 0).
        unsafe {
            libc::killpg(pgid, signal);
        }
    }
}

#[cfg(unix)]
fn kill_process_group_force(pgid: u32) {
    kill_process_group(pgid, libc::SIGKILL);
}

#[cfg(not(unix))]
fn kill_process_group_force(_pgid: u32) {}

#[cfg(unix)]
fn terminate_child_group(child: &mut Child, pgid: u32) {
    kill_process_group(pgid, libc::SIGTERM);
    let wait_deadline = Instant::now() + SIGTERM_GRACE;
    while Instant::now() < wait_deadline {
        if matches!(child.try_wait(), Ok(Some(_))) {
            // Kill any surviving grandchildren holding inherited FDs.
            kill_process_group(pgid, libc::SIGKILL);
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    kill_process_group(pgid, libc::SIGKILL);
    let _ = child.kill();
}

#[cfg(not(unix))]
fn terminate_child_group(child: &mut Child, _pgid: u32) {
    let _ = child.kill();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_pipe_reports_missing_pipe_name() {
        let error = require_pipe(None::<ChildStdin>, "stdin").unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(error.message.contains("stdin"), "{}", error.message);

        let error = take_child_pipes(None, None, None).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Internal);
        assert!(error.message.contains("stdin"), "{}", error.message);
    }

    #[cfg(unix)]
    #[test]
    fn kill_and_reap_terminates_and_reaps_running_child() {
        let mut child = Command::new("sleep")
            .arg("30")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        kill_and_reap(&mut child);
        let status = child.try_wait().unwrap().expect("child was not reaped");
        assert!(!status.success());
    }

    #[test]
    fn read_bounded_stderr_line_caps_newline_free_flood_and_preserves_next_line() {
        let mut data = vec![b'A'; 100];
        data.push(b'\n');
        data.extend_from_slice(b"next\n");
        let mut reader = BufReader::new(std::io::Cursor::new(data));
        let mut buf = Vec::new();
        let truncated = read_bounded_stderr_line(&mut reader, &mut buf, 16)
            .unwrap()
            .expect("first line");
        assert!(truncated);
        assert_eq!(buf.len(), 16);
        assert!(buf.iter().all(|b| *b == b'A'));

        let truncated = read_bounded_stderr_line(&mut reader, &mut buf, 16)
            .unwrap()
            .expect("second line");
        assert!(!truncated);
        assert_eq!(buf, b"next\n");

        assert!(
            read_bounded_stderr_line(&mut reader, &mut buf, 16)
                .unwrap()
                .is_none()
        );
    }
}
