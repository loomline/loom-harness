//! MCP stdio transport: newline-delimited JSON-RPC over a child process.

use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::LoomError;
use loom_core::error::{ErrorKind, ErrorPhase};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::transport::{
    DEFAULT_REQUEST_TIMEOUT_MS, ProgressSink, ServerNotification, Transport, dispatch_progress,
    is_null_id_error, normalize_rpc_id, parse_response, parse_server_notification, progress_token,
    rpc_notification, rpc_request,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StdioConfig {
    pub command: String,
    pub args: Vec<String>,
    /// Extra environment variables merged into the child's inherited env.
    pub env: Vec<(String, String)>,
    /// Per-request timeout applied by the client built from this config.
    pub request_timeout: Duration,
}

impl StdioConfig {
    pub fn new<S: Into<String>>(
        command: impl Into<String>,
        args: impl IntoIterator<Item = S>,
    ) -> Self {
        Self {
            command: command.into(),
            args: args.into_iter().map(Into::into).collect(),
            env: Vec::new(),
            request_timeout: Duration::from_millis(DEFAULT_REQUEST_TIMEOUT_MS),
        }
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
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

fn server_request_response(value: &Value, id: Value) -> Value {
    match value.get("method").and_then(Value::as_str).unwrap_or("") {
        "ping" => json!({"jsonrpc": "2.0", "id": id, "result": {}}),
        "roots/list" => json!({"jsonrpc": "2.0", "id": id, "result": {"roots": []}}),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": -32601, "message": "Method not found"},
        }),
    }
}

async fn dispatch_reader_message(
    state: &StdMutex<ReaderState>,
    notifications: &UnboundedSender<ServerNotification>,
    stdin: &Mutex<Option<ChildStdin>>,
    value: Value,
) {
    if value.get("method").and_then(Value::as_str).is_some() {
        if let Some(id) = value.get("id").filter(|id| !id.is_null()).cloned() {
            let response = server_request_response(&value, id);
            let _ = write_message(stdin, &response).await;
            return;
        }
    } else if value.get("id").is_some() {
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
    {
        let _ = notifications.send(notification);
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
    reader: StdMutex<Option<JoinHandle<()>>>,
    exited: watch::Receiver<bool>,
    close_started: AtomicBool,
    notification_rx: StdMutex<Option<UnboundedReceiver<ServerNotification>>>,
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
            .envs(config.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // stderr is discarded: server logs must not block on an unread pipe.
            .stderr(Stdio::null())
            .kill_on_drop(true);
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
        let (notifications, notification_rx) = unbounded_channel();
        let (kill_tx, kill_rx) = unbounded_channel();
        let state = Arc::new(StdMutex::new(ReaderState::default()));
        let stdin = Arc::new(Mutex::new(Some(stdin)));
        let (exited_tx, exited_rx) = watch::channel(false);
        tokio::spawn(wait_for_child(child, pid, kill_rx, exited_tx));
        let reader_state = state.clone();
        let reader_stdin = stdin.clone();
        // `read_stdout` owns the sole notification sender so EOF or read error
        // closes `notification_rx` immediately.
        let reader = tokio::spawn(read_stdout(
            stdout,
            reader_state,
            notifications,
            reader_stdin,
        ));
        #[cfg(unix)]
        let _ = kill_tx;
        Ok(Self {
            inner: Arc::new(StdioInner {
                pid,
                stdin,
                state,
                reader: StdMutex::new(Some(reader)),
                exited: exited_rx,
                close_started: AtomicBool::new(false),
                notification_rx: StdMutex::new(Some(notification_rx)),
                #[cfg(not(unix))]
                kill_tx,
            }),
            next_id: AtomicU64::new(1),
        })
    }

    fn closed_error(&self) -> Option<LoomError> {
        lock_state(&self.inner.state).closed.clone()
    }
}

async fn read_stdout(
    stdout: ChildStdout,
    state: Arc<StdMutex<ReaderState>>,
    notifications: UnboundedSender<ServerNotification>,
    stdin: Arc<Mutex<Option<ChildStdin>>>,
) {
    let mut stdout = BufReader::new(stdout);
    let mut line = String::new();
    loop {
        line.clear();
        let read = match stdout.read_line(&mut line).await {
            Ok(read) => read,
            Err(error) => {
                fail_reader(
                    &state,
                    transport_error(format!("mcp stdio read failed: {error}")),
                );
                return;
            }
        };
        if read == 0 {
            fail_reader(&state, transport_error("mcp stdio server closed stdout"));
            return;
        }
        let trimmed = line.trim();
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

    fn take_notifications(&self) -> Option<UnboundedReceiver<ServerNotification>> {
        self.inner
            .notification_rx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
    }
}
