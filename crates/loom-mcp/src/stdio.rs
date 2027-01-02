//! MCP stdio transport: newline-delimited JSON-RPC over a child process.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::sync::mpsc::{Receiver, Sender, UnboundedReceiver, channel, unbounded_channel};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::transport::{
    DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, ServerNotification, Transport, dispatch_progress,
    handle_server_request, is_null_id_error, normalize_rpc_id, parse_response,
    parse_server_notification, progress_token, rpc_notification, rpc_request,
};

/// Default maximum number of buffered server-initiated notifications.
pub const DEFAULT_NOTIFICATION_CHANNEL_CAPACITY: usize = 256;
/// Default maximum size (bytes) of one newline-delimited JSON-RPC frame on stdout.
pub const DEFAULT_MAX_STDIO_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum number of recent stderr lines retained in the ring buffer.
pub const DEFAULT_STDERR_MAX_LINES: usize = 64;
/// Default maximum total bytes retained in the stderr ring buffer.
pub const DEFAULT_STDERR_MAX_BYTES: usize = 16 * 1024;
const STDERR_MAX_LINE_BYTES: usize = 1024;
const STDERR_READ_BUF_BYTES: usize = 4 * 1024;
const STDERR_FLUSH_GRACE: Duration = Duration::from_millis(50);

#[cfg(unix)]
const DEFAULT_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "TMPDIR",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TERM",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

#[cfg(windows)]
const DEFAULT_ENV_ALLOWLIST: &[&str] = &[
    "PATH",
    "SYSTEMROOT",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "COMSPEC",
    "PATHEXT",
    "TEMP",
    "TMP",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdioConfig {
    pub command: String,
    pub args: Vec<String>,
    /// Optional working directory applied to the spawned child process.
    pub cwd: Option<PathBuf>,
    /// Extra parent environment variable names forwarded in addition to the
    /// platform safe defaults.
    pub env_allowlist: Vec<String>,
    /// Explicit environment variables applied after the allowlist (overrides
    /// inherited allowlisted values).
    pub env: Vec<(String, String)>,
    /// Per-request timeout applied by the client built from this config.
    pub request_timeout: Duration,
    /// Maximum size in bytes of a single JSON-RPC stdout line.
    pub max_line_bytes: usize,
    /// Maximum number of lines retained in the stderr diagnostic ring buffer.
    pub stderr_max_lines: usize,
    /// Maximum total bytes retained in the stderr diagnostic ring buffer.
    pub stderr_max_bytes: usize,
}

impl StdioConfig {
    pub fn new<S: Into<String>>(
        command: impl Into<String>,
        args: impl IntoIterator<Item = S>,
    ) -> Self {
        Self {
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
            cwd: None,
            env_allowlist: Vec::new(),
            env: Vec::new(),
            request_timeout: Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
            max_line_bytes: DEFAULT_MAX_STDIO_LINE_BYTES,
            stderr_max_lines: DEFAULT_STDERR_MAX_LINES,
            stderr_max_bytes: DEFAULT_STDERR_MAX_BYTES,
        }
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_env_allowlist(
        mut self,
        allowlist: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.env_allowlist = allowlist.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_max_line_bytes(mut self, max_line_bytes: usize) -> Self {
        self.max_line_bytes = max_line_bytes;
        self
    }

    pub fn with_stderr_limits(mut self, max_lines: usize, max_bytes: usize) -> Self {
        self.stderr_max_lines = max_lines;
        self.stderr_max_bytes = max_bytes;
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }
}

struct StderrRing {
    lines: VecDeque<String>,
    total_bytes: usize,
    max_lines: usize,
    max_bytes: usize,
}

impl StderrRing {
    fn new(max_lines: usize, max_bytes: usize) -> Self {
        Self {
            lines: VecDeque::new(),
            total_bytes: 0,
            max_lines,
            max_bytes,
        }
    }

    fn push(&mut self, mut line: String) {
        if self.max_lines == 0 || self.max_bytes == 0 {
            return;
        }
        let line_limit = self.max_bytes.min(STDERR_MAX_LINE_BYTES);
        if line.len() > line_limit {
            let mut end = line_limit;
            while end > 0 && !line.is_char_boundary(end) {
                end -= 1;
            }
            line.truncate(end);
        }
        let len = line.len();
        self.total_bytes += len;
        self.lines.push_back(line);
        while self.lines.len() > self.max_lines || self.total_bytes > self.max_bytes {
            let Some(dropped) = self.lines.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(dropped.len());
        }
    }

    fn excerpt(&self) -> Option<String> {
        if self.lines.is_empty() {
            return None;
        }
        Some(
            self.lines
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join("\n"),
        )
    }
}

fn lock_stderr(ring: &StdMutex<StderrRing>) -> std::sync::MutexGuard<'_, StderrRing> {
    ring.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn attach_stderr(mut error: LoomError, stderr: &StdMutex<StderrRing>) -> LoomError {
    if let Some(excerpt) = lock_stderr(stderr).excerpt() {
        error.message = format!("{}\nrecent stderr:\n{excerpt}", error.message);
    }
    error
}

fn append_capped(buffer: &mut Vec<u8>, chunk: &[u8], cap: usize) {
    let remaining = cap.saturating_sub(buffer.len());
    if remaining == 0 {
        return;
    }
    let take = remaining.min(chunk.len());
    buffer.extend_from_slice(&chunk[..take]);
}

async fn drain_stderr(
    stderr: ChildStderr,
    ring: Arc<StdMutex<StderrRing>>,
    done: watch::Sender<bool>,
) {
    let mut reader = BufReader::with_capacity(STDERR_READ_BUF_BYTES, stderr);
    let mut buffer = Vec::with_capacity(STDERR_MAX_LINE_BYTES.min(STDERR_READ_BUF_BYTES));
    let mut saw_any = false;
    while let Ok(available) = reader.fill_buf().await {
        if available.is_empty() {
            if saw_any {
                let text = String::from_utf8_lossy(&buffer);
                let trimmed = text.trim_end_matches(['\r', '\n']);
                if !trimmed.is_empty() {
                    lock_stderr(&ring).push(trimmed.to_string());
                }
            }
            break;
        }
        saw_any = true;
        if let Some(pos) = available.iter().position(|byte| *byte == b'\n') {
            append_capped(&mut buffer, &available[..pos], STDERR_MAX_LINE_BYTES);
            reader.consume(pos + 1);
            let text = String::from_utf8_lossy(&buffer);
            let trimmed = text.trim_end_matches(['\r', '\n']);
            if !trimmed.is_empty() {
                lock_stderr(&ring).push(trimmed.to_string());
            }
            buffer.clear();
            saw_any = false;
        } else {
            append_capped(&mut buffer, available, STDERR_MAX_LINE_BYTES);
            let len = available.len();
            reader.consume(len);
        }
    }
    let _ = done.send(true);
}

async fn read_bounded_json_line<'a>(
    reader: &mut BufReader<ChildStdout>,
    buffer: &'a mut Vec<u8>,
    max_bytes: usize,
) -> Result<Option<&'a [u8]>, LoomError> {
    buffer.clear();
    let cap = max_bytes.max(1);
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|error| transport_error(format!("mcp stdio read failed: {error}")))?;
        if available.is_empty() {
            return if buffer.is_empty() {
                Ok(None)
            } else {
                Ok(Some(buffer.as_slice()))
            };
        }
        match available.iter().position(|byte| *byte == b'\n') {
            Some(pos) => {
                if buffer.len() + pos > cap {
                    return Err(LoomError::new(
                        ErrorKind::Upstream,
                        format!("MCP stdio line exceeded maximum size of {cap} bytes"),
                    )
                    .with_phase(ErrorPhase::Protocol));
                }
                buffer.extend_from_slice(&available[..pos]);
                reader.consume(pos + 1);
                return Ok(Some(buffer.as_slice()));
            }
            None => {
                if buffer.len() + available.len() > cap {
                    return Err(LoomError::new(
                        ErrorKind::Upstream,
                        format!("MCP stdio line exceeded maximum size of {cap} bytes"),
                    )
                    .with_phase(ErrorPhase::Protocol));
                }
                buffer.extend_from_slice(available);
                let len = available.len();
                reader.consume(len);
            }
        }
    }
}

fn configure_child_env(command: &mut Command, config: &StdioConfig) {
    command.env_clear();
    for key in DEFAULT_ENV_ALLOWLIST {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for key in &config.env_allowlist {
        if let Some(value) = std::env::var_os(key) {
            command.env(key, value);
        }
    }
    for (key, value) in &config.env {
        command.env(key, value);
    }
}

fn transport_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Network, message).with_phase(ErrorPhase::Transport)
}

struct PendingRequest {
    token: Option<Value>,
    sink: Option<ProgressSink>,
    responder: oneshot::Sender<Result<Value, LoomError>>,
    method: String,
    sent: bool,
}

#[derive(Default)]
struct ReaderState {
    pending: HashMap<u64, PendingRequest>,
    closed: Option<LoomError>,
}

impl ReaderState {
    fn fail_all(&mut self, error: LoomError) {
        if self.closed.is_none() {
            self.closed = Some(error.clone());
        }
        for (_, pending) in std::mem::take(&mut self.pending) {
            let _ = pending.responder.send(Err(error.clone()));
        }
    }
}

/// Removes the pending entry if the request is cancelled or times out while
/// waiting for the background reader. If the request had already reached the
/// server, tell the server to stop working on it unless an explicit
/// cancellation notification was sent instead.
struct PendingGuard {
    state: Arc<StdMutex<ReaderState>>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    id: u64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let pending = lock_state(&self.state).pending.remove(&self.id);
        let Some(pending) = pending else {
            return;
        };
        if !pending.sent || pending.method == "initialize" {
            return;
        }
        let message = rpc_notification(
            "notifications/cancelled",
            Some(json!({"requestId": self.id, "reason": "Request cancelled"})),
        );
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let stdin = self.stdin.clone();
            handle.spawn(async move {
                let _ = write_message(&stdin, &message).await;
            });
        }
    }
}

fn lock_state(state: &StdMutex<ReaderState>) -> std::sync::MutexGuard<'_, ReaderState> {
    state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn fail_reader(state: &StdMutex<ReaderState>, error: LoomError) {
    lock_state(state).fail_all(error);
}

async fn dispatch_reader_message(
    state: &StdMutex<ReaderState>,
    notifications: &Sender<ServerNotification>,
    stdin: &Mutex<Option<ChildStdin>>,
    value: Value,
) {
    if let Some(response) = handle_server_request(&value) {
        let _ = write_message(stdin, &response).await;
        return;
    }
    if value.get("method").and_then(Value::as_str).is_none() && value.get("id").is_some() {
        if is_null_id_error(&value) {
            // A null-id error cannot be correlated with one request; fail
            // every pending request instead of leaving callers waiting for a
            // response that will never match their id.
            let pending = std::mem::take(&mut lock_state(state).pending);
            for (id, pending) in pending {
                let result = parse_response(id, value.clone());
                let _ = pending.responder.send(result);
            }
            return;
        }
        if let Some(id) = value.get("id").and_then(normalize_rpc_id) {
            let pending = lock_state(state).pending.remove(&id);
            if let Some(pending) = pending {
                let result = parse_response(id, value);
                let _ = pending.responder.send(result);
            }
        }
        // Responses to unknown or already-cancelled ids are ignored.
        return;
    }
    let progress_targets: Vec<(Option<Value>, Option<ProgressSink>)> = {
        let guard = lock_state(state);
        guard
            .pending
            .values()
            .map(|pending| (pending.token.clone(), pending.sink.clone()))
            .collect()
    };
    let mut handled = false;
    for (token, sink) in &progress_targets {
        if dispatch_progress(&value, token.as_ref(), sink.as_ref()) {
            handled = true;
        }
    }
    if handled {
        return;
    }
    if let Some(notification) = parse_server_notification(&value)
        && notification.method != "notifications/progress"
        && let Err(err) = notifications.try_send(notification)
    {
        match err {
            tokio::sync::mpsc::error::TrySendError::Full(dropped) => {
                tracing::warn!(
                    method = %dropped.method,
                    capacity = DEFAULT_NOTIFICATION_CHANNEL_CAPACITY,
                    "mcp stdio notification channel full; dropping notification"
                );
            }
            tokio::sync::mpsc::error::TrySendError::Closed(_) => {}
        }
    }
}

async fn write_message(stdin: &Mutex<Option<ChildStdin>>, value: &Value) -> Result<(), LoomError> {
    let mut line = serde_json::to_string(value).map_err(|e| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to serialize mcp message: {e}"),
        )
        .with_phase(ErrorPhase::Protocol)
    })?;
    line.push('\n');
    let mut stdin = stdin.lock().await;
    let Some(stdin) = stdin.as_mut() else {
        return Err(transport_error("mcp stdio server stdin is closed"));
    };
    stdin
        .write_all(line.as_bytes())
        .await
        .map_err(|e| transport_error(format!("mcp stdio write failed: {e}")))?;
    stdin
        .flush()
        .await
        .map_err(|e| transport_error(format!("mcp stdio flush failed: {e}")))
}

/// How long a server gets to exit on its own after stdin closes before the
/// whole process group receives SIGTERM.
const STDIN_CLOSE_GRACE: Duration = Duration::from_millis(500);
/// How long the group gets after SIGTERM before SIGKILL escalation.
const SIGTERM_GRACE: Duration = Duration::from_millis(1000);
/// How long to wait for the leader to be reaped after SIGKILL.
const SIGKILL_GRACE: Duration = Duration::from_millis(500);

#[cfg(unix)]
fn signal_process_group(pid: u32, signal: i32) -> bool {
    if pid == 0 || pid > i32::MAX as u32 {
        return false;
    }
    // Negative pid targets the whole process group created at spawn, so
    // wrapper servers (npx/sh/python shims) cannot leave their real server
    // behind as an orphan.
    unsafe { libc::kill(-(pid as i32), signal) == 0 }
}

#[cfg_attr(unix, allow(dead_code))]
enum ChildSignal {
    Term,
    Kill,
}

async fn wait_for_child(
    mut child: Child,
    pid: u32,
    kill_rx: UnboundedReceiver<ChildSignal>,
    exited: watch::Sender<bool>,
) {
    #[cfg(unix)]
    {
        let _ = kill_rx;
        let _ = child.wait().await;
        // A leader that exited on its own (or on stdin close) may still have
        // descendants holding its pipes; signal any remaining group members.
        signal_process_group(pid, libc::SIGTERM);
        let _ = exited.send(true);
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        let mut kill_rx = kill_rx;
        let mut rx_open = true;
        loop {
            tokio::select! {
                _ = child.wait() => break,
                signal = kill_rx.recv(), if rx_open => match signal {
                    Some(ChildSignal::Term | ChildSignal::Kill) => {
                        let _ = child.start_kill();
                    }
                    None => rx_open = false,
                },
            }
        }
        let _ = exited.send(true);
    }
}

struct StdioInner {
    pid: u32,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    state: Arc<StdMutex<ReaderState>>,
    stderr: Arc<StdMutex<StderrRing>>,
    reader: StdMutex<Option<JoinHandle<()>>>,
    stderr_task: StdMutex<Option<JoinHandle<()>>>,
    exited: watch::Receiver<bool>,
    close_started: AtomicBool,
    notification_rx: StdMutex<Option<Receiver<ServerNotification>>>,
    #[cfg(not(unix))]
    kill_tx: UnboundedSender<ChildSignal>,
}

impl StdioInner {
    async fn wait_for_exit(&self, timeout: Duration) -> bool {
        if *self.exited.borrow() {
            return true;
        }
        let mut exited = self.exited.clone();
        tokio::time::timeout(timeout, async {
            loop {
                if *exited.borrow() {
                    return true;
                }
                if exited.changed().await.is_err() {
                    return *exited.borrow();
                }
            }
        })
        .await
        .unwrap_or(false)
    }

    fn signal_term(&self) {
        #[cfg(unix)]
        {
            signal_process_group(self.pid, libc::SIGTERM);
        }
        #[cfg(not(unix))]
        {
            let _ = self.kill_tx.send(ChildSignal::Term);
        }
    }

    fn signal_kill(&self) {
        #[cfg(unix)]
        {
            signal_process_group(self.pid, libc::SIGKILL);
        }
        #[cfg(not(unix))]
        {
            let _ = self.kill_tx.send(ChildSignal::Kill);
        }
    }

    fn abort_reader(&self) {
        if let Some(reader) = self
            .reader
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            reader.abort();
        }
        if let Some(stderr_task) = self
            .stderr_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            stderr_task.abort();
        }
    }

    /// Graceful shutdown: close stdin, wait briefly, SIGTERM the process
    /// group, then escalate to SIGKILL. The waiter task reaps the leader.
    async fn close(&self) {
        if self.close_started.swap(true, Ordering::SeqCst) {
            return;
        }
        fail_reader(&self.state, transport_error("mcp stdio transport closed"));
        {
            let mut stdin = self.stdin.lock().await;
            let _ = stdin.take();
        }
        if self.wait_for_exit(STDIN_CLOSE_GRACE).await {
            self.abort_reader();
            return;
        }
        self.signal_term();
        if self.wait_for_exit(SIGTERM_GRACE).await {
            self.abort_reader();
            return;
        }
        self.signal_kill();
        let _ = self.wait_for_exit(SIGKILL_GRACE).await;
        self.abort_reader();
    }
}

pub struct StdioTransport {
    inner: Arc<StdioInner>,
    next_id: AtomicU64,
}

impl StdioTransport {
    pub async fn connect(config: StdioConfig) -> Result<Self, LoomError> {
        let mut command = Command::new(&config.command);
        command
            .args(&config.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(cwd) = &config.cwd {
            command.current_dir(cwd);
        }
        configure_child_env(&mut command, &config);
        #[cfg(unix)]
        command.process_group(0);
        let mut child = command.spawn().map_err(|e| {
            transport_error(format!(
                "failed to spawn mcp stdio server `{}`: {e}",
                config.command
            ))
        })?;
        let pid = child.id().unwrap_or(0);
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| transport_error("mcp stdio server has no stdin pipe"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| transport_error("mcp stdio server has no stdout pipe"))?;
        let stderr_pipe = child.stderr.take();
        let stderr = Arc::new(StdMutex::new(StderrRing::new(
            config.stderr_max_lines,
            config.stderr_max_bytes,
        )));
        let (stderr_done_tx, stderr_done_rx) = watch::channel(false);
        let stderr_task = if let Some(stderr_pipe) = stderr_pipe {
            Some(tokio::spawn(drain_stderr(
                stderr_pipe,
                stderr.clone(),
                stderr_done_tx,
            )))
        } else {
            let _ = stderr_done_tx.send(true);
            None
        };
        let (notifications, notification_rx) = channel(DEFAULT_NOTIFICATION_CHANNEL_CAPACITY);
        let (kill_tx, kill_rx) = unbounded_channel();
        let state = Arc::new(StdMutex::new(ReaderState::default()));
        let stdin = Arc::new(Mutex::new(Some(stdin)));
        let (exited_tx, exited_rx) = watch::channel(false);
        tokio::spawn(wait_for_child(child, pid, kill_rx, exited_tx));
        let reader_state = state.clone();
        let reader_stdin = stdin.clone();
        let reader_stderr = stderr.clone();
        let max_line_bytes = config.max_line_bytes;
        #[cfg(unix)]
        let kill_pid = pid;
        #[cfg(not(unix))]
        let kill_tx_reader = kill_tx.clone();
        // `read_stdout` owns the sole notification sender so EOF or read error
        // closes `notification_rx` immediately.
        let reader = tokio::spawn(async move {
            let oversized = read_stdout(
                stdout,
                reader_state,
                notifications,
                reader_stdin.clone(),
                reader_stderr,
                stderr_done_rx,
                max_line_bytes,
            )
            .await;
            if oversized {
                {
                    let mut guard = reader_stdin.lock().await;
                    let _ = guard.take();
                }
                #[cfg(unix)]
                {
                    signal_process_group(kill_pid, libc::SIGTERM);
                }
                #[cfg(not(unix))]
                {
                    let _ = kill_tx_reader.send(ChildSignal::Term);
                }
            }
        });
        #[cfg(unix)]
        let _ = kill_tx;
        Ok(Self {
            inner: Arc::new(StdioInner {
                pid,
                stdin,
                state,
                stderr,
                reader: StdMutex::new(Some(reader)),
                stderr_task: StdMutex::new(stderr_task),
                exited: exited_rx,
                close_started: AtomicBool::new(false),
                notification_rx: StdMutex::new(Some(notification_rx)),
                #[cfg(not(unix))]
                kill_tx,
            }),
            next_id: AtomicU64::new(1),
        })
    }

    /// Return recent bounded stderr output collected from the child process.
    pub fn recent_stderr(&self) -> Option<String> {
        lock_stderr(&self.inner.stderr).excerpt()
    }

    fn closed_error(&self) -> Option<LoomError> {
        lock_state(&self.inner.state).closed.clone()
    }
}

async fn wait_for_stderr_flush(mut done: watch::Receiver<bool>) {
    if *done.borrow() {
        return;
    }
    let _ = tokio::time::timeout(STDERR_FLUSH_GRACE, async {
        while !*done.borrow() {
            if done.changed().await.is_err() {
                break;
            }
        }
    })
    .await;
}

/// Returns `true` when the reader stopped because a stdout frame exceeded
/// `max_line_bytes` and the caller should tear down the child process.
async fn read_stdout(
    stdout: ChildStdout,
    state: Arc<StdMutex<ReaderState>>,
    notifications: Sender<ServerNotification>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
    stderr: Arc<StdMutex<StderrRing>>,
    stderr_done: watch::Receiver<bool>,
    max_line_bytes: usize,
) -> bool {
    let mut stdout = BufReader::new(stdout);
    let mut buffer = Vec::new();
    loop {
        let raw = match read_bounded_json_line(&mut stdout, &mut buffer, max_line_bytes).await {
            Ok(Some(raw)) => raw,
            Ok(None) => {
                wait_for_stderr_flush(stderr_done).await;
                let error = attach_stderr(
                    transport_error("mcp stdio server closed stdout"),
                    stderr.as_ref(),
                );
                fail_reader(&state, error);
                return false;
            }
            Err(error) => {
                let oversized = error.phase == Some(ErrorPhase::Protocol);
                wait_for_stderr_flush(stderr_done).await;
                let error = attach_stderr(error, stderr.as_ref());
                fail_reader(&state, error);
                return oversized;
            }
        };
        let Ok(text) = std::str::from_utf8(raw) else {
            // Servers sometimes write non-UTF-8 noise to stdout; ignore unparseable
            // lines instead of tearing down an otherwise healthy transport.
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(value) = serde_json::from_str::<Value>(trimmed) else {
            // Servers sometimes write log noise to stdout; ignore unparseable
            // lines instead of tearing down an otherwise healthy transport.
            continue;
        };
        dispatch_reader_message(&state, &notifications, &stdin, value).await;
    }
}

impl Drop for StdioTransport {
    fn drop(&mut self) {
        // Callers that drop without `close()` still need their server
        // descendants cleaned up. Closing stdin is synchronous; the rest of the
        // escalation runs in a bounded background task when a runtime exists.
        if let Ok(mut stdin) = self.inner.stdin.try_lock() {
            let _ = stdin.take();
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let inner = self.inner.clone();
            handle.spawn(async move { inner.close().await });
        } else {
            self.inner.signal_term();
            self.inner.abort_reader();
        }
    }
}

#[async_trait]
impl Transport for StdioTransport {
    async fn request(&self, method: &str, params: Value) -> Result<Value, LoomError> {
        self.request_with_progress(method, params, None).await
    }

    async fn request_with_progress(
        &self,
        method: &str,
        params: Value,
        sink: Option<ProgressSink>,
    ) -> Result<Value, LoomError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let token = progress_token(&params);
        let message = rpc_request(id, method, params);
        let (responder, receiver) = oneshot::channel();
        {
            let mut state = lock_state(&self.inner.state);
            if let Some(error) = &state.closed {
                return Err(error.clone());
            }
            state.pending.insert(
                id,
                PendingRequest {
                    token,
                    sink,
                    responder,
                    method: method.to_string(),
                    sent: false,
                },
            );
        }
        let _guard = PendingGuard {
            state: self.inner.state.clone(),
            stdin: self.inner.stdin.clone(),
            id,
        };
        write_message(&self.inner.stdin, &message).await?;
        if let Some(pending) = lock_state(&self.inner.state).pending.get_mut(&id) {
            pending.sent = true;
        }
        match receiver.await {
            Ok(result) => result,
            Err(_) => Err(self
                .closed_error()
                .unwrap_or_else(|| transport_error("mcp stdio response channel closed"))),
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), LoomError> {
        let message = rpc_notification(method, params);
        write_message(&self.inner.stdin, &message).await
    }

    async fn close(&self) {
        self.inner.close().await;
    }

    fn is_closed(&self) -> bool {
        self.closed_error().is_some()
            || self.inner.close_started.load(Ordering::SeqCst)
            || *self.inner.exited.borrow()
    }

    fn take_notifications(&self) -> Option<Receiver<ServerNotification>> {
        self.inner
            .notification_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }

    fn recent_diagnostics(&self) -> Option<String> {
        self.recent_stderr()
    }
}
