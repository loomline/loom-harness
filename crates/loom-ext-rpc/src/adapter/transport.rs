//! Async Tokio bidirectional JSON-RPC 2.0 transport over child stdio.
//!
//! Uses a single writer task with a prioritized cancellation lane, a bounded
//! stderr-drain task, a stdout reader task that spawns bounded concurrent tasks
//! for incoming plugin -> host requests (`service/invoke`), and an event-driven
//! exit supervisor awaiting `child.wait()` without busy polling.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use loom_core::{CancellationToken, ErrorKind, ErrorPhase, LoomError, ToolUpdateSender};
use loom_ext::abi::{AbiExecutionScope, HostServiceRouter, ServiceCall, ServiceError};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::adapter::config::{RpcLaunchSpec, RpcLimitsConfig};
use crate::adapter::protocol::{ServiceInvokeParams, service_error_to_rpc};
use crate::adapter::transport_io::{
    configure_tokio_process_group, read_bounded_json_line, sanitize_nested_tool_params, stderr_loop,
};
use crate::codec::LfCodec;
use crate::process::RpcExit;
use crate::protocol::{
    IncomingMessage, ProgressParams, RpcErrorObject, RpcId, error_response_envelope,
    notification_envelope, parse_incoming, request_envelope, response_envelope,
};

const MAX_ABANDONED_IDS: usize = 1024;
const WRITER_QUEUE_CAPACITY: usize = 256;
const CANCEL_QUEUE_CAPACITY: usize = 256;
const MAX_INFLIGHT_INCOMING: usize = 64;
const SIGTERM_WAIT: Duration = Duration::from_millis(200);
const TASK_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

struct PendingRequest {
    method: String,
    sender: oneshot::Sender<Result<Value, LoomError>>,
}

#[derive(Default)]
struct AbandonedIds {
    order: VecDeque<RpcId>,
}

impl AbandonedIds {
    fn insert(&mut self, id: RpcId) {
        if self.order.contains(&id) {
            return;
        }
        while self.order.len() >= MAX_ABANDONED_IDS {
            self.order.pop_front();
        }
        self.order.push_back(id);
    }

    fn remove(&mut self, id: &RpcId) -> bool {
        if let Some(pos) = self.order.iter().position(|existing| existing == id) {
            self.order.remove(pos);
            true
        } else {
            false
        }
    }

    fn clear(&mut self) {
        self.order.clear();
    }
}

struct ScopeState {
    default_scope: AbiExecutionScope,
    active_scope: Option<AbiExecutionScope>,
    call_scopes: HashMap<String, AbiExecutionScope>,
    tool_call_depths: HashMap<String, usize>,
}

struct ConnState {
    closed: Option<LoomError>,
    pending: HashMap<u64, PendingRequest>,
    abandoned: AbandonedIds,
    progress: HashMap<String, (u64, ToolUpdateSender)>,
}

enum WriterCmd {
    Frame(Vec<u8>),
    Close,
}

/// Removes a registered progress sender when dropped.
pub(crate) struct AsyncProgressGuard {
    inner: Arc<TransportInner>,
    call_id: String,
    token: u64,
}

impl Drop for AsyncProgressGuard {
    fn drop(&mut self) {
        let mut state = self.inner.lock_state();
        if state
            .progress
            .get(&self.call_id)
            .is_some_and(|(token, _)| *token == self.token)
        {
            state.progress.remove(&self.call_id);
        }
    }
}

/// Removes an in-flight call's authoritative scope entry when dropped.
pub(crate) struct ScopeGuard {
    inner: Arc<TransportInner>,
    call_id: String,
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        let mut scopes = self.inner.lock_scopes();
        scopes.call_scopes.remove(&self.call_id);
        scopes.tool_call_depths.remove(&self.call_id);
    }
}

struct PendingGuard<'a> {
    inner: &'a TransportInner,
    id: u64,
    cancel_call_id: Option<&'a str>,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if self.inner.abandon_pending(self.id)
            && let Some(call_id) = self.cancel_call_id
        {
            self.inner.send_cancel_best_effort(call_id);
        }
    }
}

struct TransportInner {
    extension_id: String,
    generation: u64,
    pid: u32,
    codec: LfCodec,
    limits: RpcLimitsConfig,
    router: Arc<dyn HostServiceRouter>,
    state: Mutex<ConnState>,
    scopes: Mutex<ScopeState>,
    next_id: AtomicU64,
    frame_tx: Mutex<Option<mpsc::Sender<WriterCmd>>>,
    cancel_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    incoming_permits: Arc<Semaphore>,
    exited: AtomicBool,
    exit: Mutex<Option<RpcExit>>,
    exit_notify: Notify,
    kill_notify: Arc<Notify>,
    shutdown_started: AtomicBool,
    shutdown_lock: tokio::sync::Mutex<()>,
    tasks: Mutex<Vec<JoinHandle<()>>>,
    supervisor_task: Mutex<Option<JoinHandle<()>>>,
}

/// Cloneable handle to one running async bidirectional RPC extension process.
#[derive(Clone)]
pub(crate) struct RpcAsyncTransport {
    inner: Arc<TransportInner>,
}

impl Drop for TransportInner {
    fn drop(&mut self) {
        // Synchronous backstop in case the owner dropped the generation without
        // awaiting `shutdown()`. Only signals when the child has not exited so
        // we avoid signalling a recycled PID.
        if !self.exited.load(Ordering::SeqCst) {
            #[cfg(unix)]
            crate::process::kill_process_group(self.pid, libc::SIGKILL);
            self.kill_notify.notify_one();
            let _ = self.exited.swap(true, Ordering::SeqCst);
        }
        let tasks = {
            let mut guard = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        for handle in tasks {
            handle.abort();
        }
        // Leave `supervisor_task` running so it can reap the killed child via
        // `child.wait().await` instead of leaking a zombie.
        let _ = self
            .supervisor_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }
}

impl RpcAsyncTransport {
    /// Spawns the child in its own OS process group and starts async writer,
    /// stderr-drain, stdout-reader, and exit-supervisor tasks.
    pub(crate) fn spawn(
        extension_id: String,
        generation: u64,
        launch: &RpcLaunchSpec,
        root_dir: Option<&Path>,
        default_scope: AbiExecutionScope,
        router: Arc<dyn HostServiceRouter>,
    ) -> Result<Self, LoomError> {
        let mut command = Command::new(launch.program());
        command.args(launch.full_args());
        command.envs(&launch.env);
        if let Some(cwd) = launch.resolve_cwd(root_dir) {
            command.current_dir(cwd);
        }
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(false);
        configure_tokio_process_group(&mut command);

        let mut child = command.spawn().map_err(|error| {
            LoomError::config(format!(
                "failed to spawn RPC extension `{extension_id}` command `{}`: {error}",
                launch.program()
            ))
        })?;
        let pid = child.id().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Internal,
                format!("spawned RPC extension `{extension_id}` has no process id"),
            )
        })?;
        let (stdin, stdout, stderr) =
            match (child.stdin.take(), child.stdout.take(), child.stderr.take()) {
                (Some(i), Some(o), Some(e)) => (i, o, e),
                _ => {
                    #[cfg(unix)]
                    crate::process::kill_process_group(pid, libc::SIGKILL);
                    return Err(LoomError::new(
                        ErrorKind::Internal,
                        format!("failed to capture stdio pipes for RPC extension `{extension_id}`"),
                    ));
                }
            };

        let (frame_tx, frame_rx) = mpsc::channel::<WriterCmd>(WRITER_QUEUE_CAPACITY);
        let (cancel_tx, cancel_rx) = mpsc::channel::<Vec<u8>>(CANCEL_QUEUE_CAPACITY);
        let kill_notify = Arc::new(Notify::new());
        let inner = Arc::new(TransportInner {
            extension_id,
            generation,
            pid,
            codec: LfCodec::new(launch.limits.max_message_bytes),
            limits: launch.limits.clone(),
            router,
            state: Mutex::new(ConnState {
                closed: None,
                pending: HashMap::new(),
                abandoned: AbandonedIds::default(),
                progress: HashMap::new(),
            }),
            scopes: Mutex::new(ScopeState {
                default_scope,
                active_scope: None,
                call_scopes: HashMap::new(),
                tool_call_depths: HashMap::new(),
            }),
            next_id: AtomicU64::new(1),
            frame_tx: Mutex::new(Some(frame_tx)),
            cancel_tx: Mutex::new(Some(cancel_tx)),
            incoming_permits: Arc::new(Semaphore::new(MAX_INFLIGHT_INCOMING)),
            exited: AtomicBool::new(false),
            exit: Mutex::new(None),
            exit_notify: Notify::new(),
            kill_notify: Arc::clone(&kill_notify),
            shutdown_started: AtomicBool::new(false),
            shutdown_lock: tokio::sync::Mutex::new(()),
            tasks: Mutex::new(Vec::new()),
            supervisor_task: Mutex::new(None),
        });

        let writer_task = tokio::spawn(writer_loop(
            Arc::downgrade(&inner),
            inner.extension_id.clone(),
            stdin,
            frame_rx,
            cancel_rx,
        ));
        let stderr_task = tokio::spawn(stderr_loop(
            stderr,
            inner.extension_id.clone(),
            inner.limits.max_stderr_line_bytes,
        ));
        let reader_task = tokio::spawn(reader_loop(
            Arc::downgrade(&inner),
            inner.limits.max_message_bytes,
            stdout,
        ));
        let supervisor_task =
            tokio::spawn(supervisor_loop(Arc::downgrade(&inner), kill_notify, child));
        {
            let mut tasks = inner.tasks.lock().unwrap_or_else(|e| e.into_inner());
            tasks.extend([writer_task, stderr_task, reader_task]);
        }
        *inner
            .supervisor_task
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(supervisor_task);
        Ok(Self { inner })
    }

    pub(crate) fn request_timeout(&self) -> Duration {
        self.inner.limits.request_timeout()
    }

    pub(crate) fn startup_timeout(&self) -> Duration {
        self.inner.limits.startup_timeout()
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn pid(&self) -> u32 {
        self.inner.pid
    }

    pub(crate) fn set_active_scope(&self, scope: AbiExecutionScope) {
        self.inner
            .scopes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_scope = Some(scope);
    }

    pub(crate) fn current_scope(&self) -> AbiExecutionScope {
        self.inner.resolve_service_scope(None)
    }

    pub(crate) fn enter_call_scope(&self, call_id: &str, scope: &AbiExecutionScope) -> ScopeGuard {
        let mut scopes = self.inner.lock_scopes();
        scopes.active_scope = Some(scope.clone());
        scopes
            .call_scopes
            .insert(call_id.to_string(), scope.clone());
        ScopeGuard {
            inner: Arc::clone(&self.inner),
            call_id: call_id.to_string(),
        }
    }

    pub(crate) fn enter_tool_call_scope(
        &self,
        call_id: &str,
        scope: &AbiExecutionScope,
        nested_depth: usize,
    ) -> ScopeGuard {
        let mut scopes = self.inner.lock_scopes();
        scopes.active_scope = Some(scope.clone());
        scopes
            .call_scopes
            .insert(call_id.to_string(), scope.clone());
        scopes
            .tool_call_depths
            .insert(call_id.to_string(), nested_depth);
        ScopeGuard {
            inner: Arc::clone(&self.inner),
            call_id: call_id.to_string(),
        }
    }

    pub(crate) fn register_progress(
        &self,
        call_id: impl Into<String>,
        sender: ToolUpdateSender,
    ) -> AsyncProgressGuard {
        let call_id = call_id.into();
        let token = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        self.inner
            .lock_state()
            .progress
            .insert(call_id.clone(), (token, sender));
        AsyncProgressGuard {
            inner: Arc::clone(&self.inner),
            call_id,
            token,
        }
    }

    pub(crate) async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
        cancel_call_id: Option<&str>,
    ) -> Result<Value, LoomError> {
        self.inner
            .request(method, params, timeout, cancel, cancel_call_id)
            .await
    }

    pub(crate) async fn notify(&self, method: &str, params: Value) -> Result<(), LoomError> {
        let envelope = notification_envelope(method, params);
        self.inner.send_value(&envelope).await
    }

    /// Gracefully notifies the plugin, closes stdin, waits up to `grace` for
    /// exit, then terminates the entire OS process group so orphaned
    /// grandchildren cannot keep stdio FDs open and deadlock shutdown.
    pub(crate) async fn shutdown(&self, grace: Duration) -> Result<(), LoomError> {
        let _guard = self.inner.shutdown_lock.lock().await;
        if self.inner.shutdown_started.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let notify_env = notification_envelope("shutdown", json!({ "reason": "host_shutdown" }));
        let _ = self.inner.send_value(&notify_env).await;
        self.inner.close_writer();

        let exited_gracefully = self.inner.wait_for_exit(grace).await;

        if !exited_gracefully {
            #[cfg(unix)]
            {
                crate::process::kill_process_group(self.inner.pid, libc::SIGTERM);
                let _ = self.inner.wait_for_exit(SIGTERM_WAIT).await;
            }
            if !self.inner.exited.load(Ordering::SeqCst) {
                #[cfg(unix)]
                crate::process::kill_process_group(self.inner.pid, libc::SIGKILL);
                self.inner.kill_notify.notify_one();
                let _ = self.inner.wait_for_exit(TASK_JOIN_TIMEOUT).await;
            }
        } else {
            // Even when the direct child exited cleanly, terminate any
            // surviving grandchild in its process group holding inherited FDs.
            #[cfg(unix)]
            crate::process::kill_process_group(self.inner.pid, libc::SIGKILL);
        }

        self.inner.exited.store(true, Ordering::SeqCst);
        self.inner.exit_notify.notify_waiters();
        self.inner.fail_closed(
            LoomError::new(
                ErrorKind::Upstream,
                format!("extension process exited for `{}`", self.inner.extension_id),
            )
            .with_phase(ErrorPhase::Transport),
        );

        let mut tasks = {
            let mut guard = self.inner.tasks.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *guard)
        };
        if let Some(supervisor) = self
            .inner
            .supervisor_task
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            tasks.push(supervisor);
        }
        for mut handle in tasks {
            if tokio::time::timeout(TASK_JOIN_TIMEOUT, &mut handle)
                .await
                .is_err()
            {
                handle.abort();
            }
        }
        Ok(())
    }
}

impl TransportInner {
    fn lock_state(&self) -> MutexGuard<'_, ConnState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_scopes(&self) -> MutexGuard<'_, ScopeState> {
        self.scopes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn resolve_service_scope(&self, call_id: Option<&str>) -> AbiExecutionScope {
        let scopes = self.lock_scopes();
        if let Some(call_id) = call_id
            && let Some(scope) = scopes.call_scopes.get(call_id)
        {
            return scope.clone();
        }
        scopes
            .active_scope
            .clone()
            .unwrap_or_else(|| scopes.default_scope.clone())
    }

    fn resolve_nested_tool_caller(&self, call_id: Option<&str>) -> Option<String> {
        let scopes = self.lock_scopes();
        if let Some(id) = call_id
            && scopes.tool_call_depths.contains_key(id)
        {
            let prefix = format!("{id}:");
            return scopes
                .tool_call_depths
                .iter()
                .filter(|(k, _)| *k == id || k.starts_with(&prefix))
                .max_by_key(|(_, depth)| *depth)
                .map(|(k, _)| k.clone());
        }
        scopes
            .tool_call_depths
            .iter()
            .max_by_key(|(_, depth)| *depth)
            .map(|(id, _)| id.clone())
    }

    async fn send_value(&self, value: &Value) -> Result<(), LoomError> {
        let frame = self.codec.encode(value)?;
        let tx = {
            let guard = self.frame_tx.lock().unwrap_or_else(|e| e.into_inner());
            match guard.as_ref() {
                Some(tx) => tx.clone(),
                None => return Err(self.unavailable_error()),
            }
        };
        tx.send(WriterCmd::Frame(frame))
            .await
            .map_err(|_| self.unavailable_error())
    }

    fn send_cancel_best_effort(&self, call_id: &str) {
        let envelope = notification_envelope("$/cancel", json!({ "call_id": call_id }));
        let Ok(frame) = self.codec.encode(&envelope) else {
            return;
        };
        let tx = {
            let guard = self.cancel_tx.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        if let Some(tx) = tx
            && let Err(error) = tx.try_send(frame)
        {
            tracing::debug!(
                target: "loom_ext_rpc",
                extension = %self.extension_id,
                call_id = %call_id,
                error = %error,
                "priority cancel queue full or closed"
            );
        }
    }

    fn close_writer(&self) {
        let frame_tx = self
            .frame_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let _ = self
            .cancel_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(tx) = frame_tx {
            let _ = tx.try_send(WriterCmd::Close);
        }
    }

    fn unavailable_error(&self) -> LoomError {
        if let Some(error) = self.closed_error() {
            return error;
        }
        LoomError::new(
            ErrorKind::Upstream,
            format!(
                "extension process exited: input closed for `{}`",
                self.extension_id
            ),
        )
        .with_phase(ErrorPhase::Transport)
    }

    fn closed_error(&self) -> Option<LoomError> {
        self.lock_state().closed.clone()
    }

    async fn wait_for_exit(&self, timeout: Duration) -> bool {
        let notified = self.exit_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.exited.load(Ordering::SeqCst) {
            return true;
        }
        tokio::time::timeout(timeout, notified).await.is_ok() || self.exited.load(Ordering::SeqCst)
    }

    fn record_exit(&self, status: ExitStatus) {
        let mut guard = self.exit.lock().unwrap_or_else(|e| e.into_inner());
        if guard.is_none() {
            *guard = Some(RpcExit {
                code: status.code(),
                success: status.success(),
            });
        }
        self.exited.store(true, Ordering::SeqCst);
        self.exit_notify.notify_waiters();
    }

    fn fail_closed(&self, error: LoomError) {
        let pending: Vec<PendingRequest> = {
            let mut state = self.lock_state();
            if state.closed.is_some() {
                return;
            }
            state.closed = Some(error.clone());
            state.abandoned.clear();
            state.progress.clear();
            state.pending.drain().map(|(_, req)| req).collect()
        };
        self.close_writer();
        for req in pending {
            let _ = req.sender.send(Err(error.clone()));
        }
    }

    fn abandon_pending(&self, id: u64) -> bool {
        let mut state = self.lock_state();
        if state.pending.remove(&id).is_some() {
            state.abandoned.insert(RpcId::Number(id));
            true
        } else {
            false
        }
    }

    fn remove_pending(&self, id: u64) {
        self.lock_state().pending.remove(&id);
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
        cancel: Option<&CancellationToken>,
        cancel_call_id: Option<&str>,
    ) -> Result<Value, LoomError> {
        if cancel.is_some_and(CancellationToken::is_cancelled) {
            return Err(LoomError::cancel().with_details(json!({ "method": method })));
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.lock_state();
            if let Some(error) = &state.closed {
                return Err(error.clone());
            }
            state.pending.insert(
                id,
                PendingRequest {
                    method: method.to_string(),
                    sender: tx,
                },
            );
        }
        let envelope = request_envelope(id, method, params);
        if let Err(error) = self.send_value(&envelope).await {
            self.remove_pending(id);
            return Err(error);
        }
        let _guard = PendingGuard {
            inner: self,
            id,
            cancel_call_id,
        };
        let cancel_fut = async {
            match cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            result = rx => match result {
                Ok(outcome) => outcome,
                Err(_) => Err(self.closed_error().unwrap_or_else(|| {
                    LoomError::new(
                        ErrorKind::Internal,
                        format!("extension request `{method}` response channel closed"),
                    )
                })),
            },
            _ = tokio::time::sleep(timeout) => {
                if self.abandon_pending(id) && let Some(call_id) = cancel_call_id {
                    self.send_cancel_best_effort(call_id);
                }
                Err(LoomError::new(
                    ErrorKind::Timeout,
                    format!(
                        "extension request `{method}` timed out after {} ms",
                        timeout.as_millis()
                    ),
                )
                .with_phase(ErrorPhase::Protocol)
                .with_details(json!({
                    "method": method,
                    "timeout_ms": u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX),
                })))
            }
            _ = cancel_fut => {
                if self.abandon_pending(id) && let Some(call_id) = cancel_call_id {
                    self.send_cancel_best_effort(call_id);
                }
                Err(LoomError::cancel().with_details(json!({ "method": method })))
            }
        }
    }

    fn handle_response(&self, id: RpcId, outcome: Result<Value, RpcErrorObject>) {
        enum Lookup {
            Found(PendingRequest),
            Abandoned,
            Closed,
            Unknown,
        }
        let lookup = {
            let mut state = self.lock_state();
            let pending = match &id {
                RpcId::Number(number) => state.pending.remove(number),
                RpcId::String(_) => None,
            };
            if let Some(pending) = pending {
                Lookup::Found(pending)
            } else if state.abandoned.remove(&id) {
                Lookup::Abandoned
            } else if state.closed.is_some() {
                Lookup::Closed
            } else {
                Lookup::Unknown
            }
        };
        match lookup {
            Lookup::Found(pending) => {
                let result = match outcome {
                    Ok(value) => Ok(value),
                    Err(error) => Err(error.to_loom_error(&pending.method)),
                };
                let _ = pending.sender.send(result);
            }
            Lookup::Abandoned | Lookup::Closed => {}
            Lookup::Unknown => {
                // Unknown or evicted abandoned ids must not tear down a healthy
                // bidirectional connection.
                tracing::warn!(
                    target: "loom_ext_rpc",
                    extension = %self.extension_id,
                    response_id = %id,
                    "ignoring unknown or evicted JSON-RPC response id"
                );
            }
        }
    }

    fn handle_progress(&self, params: Value) -> Result<(), RpcErrorObject> {
        let params: ProgressParams = serde_json::from_value(params).map_err(|error| {
            RpcErrorObject::invalid_params(format!("invalid progress params: {error}"))
        })?;
        let sender = self
            .lock_state()
            .progress
            .get(&params.call_id)
            .map(|(_, sender)| sender.clone());
        if let Some(sender) = sender {
            let _ = sender.send(params.update);
        }
        Ok(())
    }

    async fn dispatch_incoming_request(self: Arc<Self>, id: Value, method: String, params: Value) {
        let outcome = match method.as_str() {
            "service/invoke" => self.handle_service_invoke(params).await,
            "tool/progress" | "progress" => self.handle_progress(params).map(|()| Value::Null),
            "log" | "notify" => {
                tracing::debug!(
                    target: "loom_ext_rpc",
                    extension = %self.extension_id,
                    method = %method,
                    "extension notification request"
                );
                Ok(Value::Null)
            }
            _ => Err(RpcErrorObject::method_not_found(&method)),
        };
        let envelope = match outcome {
            Ok(result) => response_envelope(&id, result),
            Err(error) => error_response_envelope(&id, &error),
        };
        if let Err(error) = self.send_value(&envelope).await {
            tracing::debug!(
                target: "loom_ext_rpc",
                extension = %self.extension_id,
                method = %method,
                error = %error.message,
                "failed to send response to plugin request"
            );
        }
    }

    async fn handle_service_invoke(&self, params: Value) -> Result<Value, RpcErrorObject> {
        let parsed: ServiceInvokeParams = serde_json::from_value(params).map_err(|error| {
            RpcErrorObject::invalid_params(format!("invalid service/invoke params: {error}"))
        })?;
        if parsed.service.trim().is_empty() || parsed.method.trim().is_empty() {
            return Err(RpcErrorObject::invalid_params(
                "service/invoke requires non-empty `service` and `method`",
            ));
        }
        if parsed.scope.is_some() {
            tracing::debug!(
                target: "loom_ext_rpc",
                extension = %self.extension_id,
                service = %parsed.service,
                method = %parsed.method,
                "ignoring plugin-supplied scope in service/invoke; using authoritative host scope"
            );
        }
        let scope = self.resolve_service_scope(parsed.call_id.as_deref());
        let mut service_params = parsed.params;
        if parsed.service == loom_ext::abi::SERVICE_NESTED_TOOL
            && matches!(parsed.method.as_str(), "execute" | "execute_tool")
        {
            let parent_call_id = self.resolve_nested_tool_caller(parsed.call_id.as_deref());
            sanitize_nested_tool_params(&mut service_params, parent_call_id.as_deref());
        }
        let call = ServiceCall {
            extension_id: self.extension_id.clone(),
            generation: self.generation,
            scope,
            cancel: CancellationToken::new(),
            service: parsed.service,
            method: parsed.method,
            params: service_params,
        };
        self.router
            .invoke(call)
            .await
            .map_err(|error: ServiceError| service_error_to_rpc(&error))
    }
}

async fn writer_loop(
    inner: Weak<TransportInner>,
    extension_id: String,
    mut stdin: ChildStdin,
    mut frame_rx: mpsc::Receiver<WriterCmd>,
    mut cancel_rx: mpsc::Receiver<Vec<u8>>,
) {
    loop {
        tokio::select! {
            biased;
            maybe_cancel = cancel_rx.recv() => {
                match maybe_cancel {
                    Some(bytes) => {
                        if let Err(error) = write_and_flush(&mut stdin, &bytes).await {
                            if let Some(inner) = inner.upgrade() {
                                inner.fail_closed(write_error(&extension_id, error));
                            }
                            break;
                        }
                    }
                    None => break,
                }
            }
            maybe_cmd = frame_rx.recv() => {
                match maybe_cmd {
                    Some(WriterCmd::Frame(bytes)) => {
                        if let Err(error) = write_and_flush(&mut stdin, &bytes).await {
                            if let Some(inner) = inner.upgrade() {
                                inner.fail_closed(write_error(&extension_id, error));
                            }
                            break;
                        }
                    }
                    Some(WriterCmd::Close) | None => break,
                }
            }
        }
    }
    let _ = stdin.shutdown().await;
    drop(stdin);
}

async fn write_and_flush(stdin: &mut ChildStdin, bytes: &[u8]) -> std::io::Result<()> {
    stdin.write_all(bytes).await?;
    stdin.flush().await
}

fn write_error(extension_id: &str, error: std::io::Error) -> LoomError {
    LoomError::new(
        ErrorKind::Upstream,
        format!("extension process exited: failed to write to `{extension_id}`: {error}"),
    )
    .with_phase(ErrorPhase::Transport)
}

async fn reader_loop(inner: Weak<TransportInner>, max_bytes: usize, stdout: ChildStdout) {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        match read_bounded_json_line(&mut reader, &mut line, max_bytes).await {
            Ok(Some(raw)) => {
                if raw.iter().all(|b| b.is_ascii_whitespace()) {
                    continue;
                }
                let Some(inner) = inner.upgrade() else {
                    break;
                };
                let value: Value = match serde_json::from_slice(raw) {
                    Ok(value) => value,
                    Err(error) => {
                        inner.fail_closed(
                            LoomError::new(
                                ErrorKind::Upstream,
                                format!("invalid JSON-RPC message: {error}"),
                            )
                            .with_phase(ErrorPhase::Protocol),
                        );
                        break;
                    }
                };
                match parse_incoming(value) {
                    Ok(IncomingMessage::Response { id, outcome }) => {
                        inner.handle_response(id, outcome);
                    }
                    Ok(IncomingMessage::Request { id, method, params }) => {
                        let permit = match Arc::clone(&inner.incoming_permits).try_acquire_owned() {
                            Ok(permit) => permit,
                            Err(_) => {
                                let error = RpcErrorObject::new(
                                    -32002,
                                    "too many concurrent incoming plugin requests",
                                );
                                let _ = inner
                                    .send_value(&error_response_envelope(&id, &error))
                                    .await;
                                continue;
                            }
                        };
                        let task_inner = Arc::clone(&inner);
                        tokio::spawn(async move {
                            let _permit = permit;
                            task_inner
                                .dispatch_incoming_request(id, method, params)
                                .await;
                        });
                    }
                    Ok(IncomingMessage::Notification { method, params }) => match method.as_str() {
                        "tool/progress" | "progress" => {
                            if let Err(error) = inner.handle_progress(params) {
                                tracing::debug!(
                                    target: "loom_ext_rpc",
                                    extension = %inner.extension_id,
                                    error = %error.message,
                                    "ignoring malformed progress notification"
                                );
                            }
                        }
                        "log" | "notify" => {
                            tracing::debug!(
                                target: "loom_ext_rpc",
                                extension = %inner.extension_id,
                                method = %method,
                                "extension log notification"
                            );
                        }
                        other => {
                            tracing::debug!(
                                target: "loom_ext_rpc",
                                extension = %inner.extension_id,
                                method = %other,
                                "ignoring unknown extension notification"
                            );
                        }
                    },
                    Err(error) => {
                        inner.fail_closed(error);
                        break;
                    }
                }
            }
            Ok(None) => {
                if let Some(inner) = inner.upgrade() {
                    inner.fail_closed(
                        LoomError::new(
                            ErrorKind::Upstream,
                            format!(
                                "extension process exited: stdout closed for `{}`",
                                inner.extension_id
                            ),
                        )
                        .with_phase(ErrorPhase::Transport),
                    );
                }
                break;
            }
            Err(error) => {
                if let Some(inner) = inner.upgrade() {
                    inner.fail_closed(error);
                }
                break;
            }
        }
    }
}

async fn supervisor_loop(inner: Weak<TransportInner>, kill_notify: Arc<Notify>, mut child: Child) {
    let status = tokio::select! {
        status = child.wait() => status,
        _ = kill_notify.notified() => {
            let _ = child.start_kill();
            match tokio::time::timeout(TASK_JOIN_TIMEOUT, child.wait()).await {
                Ok(status) => status,
                Err(_) => {
                    if let Some(inner) = inner.upgrade() {
                        inner.exited.store(true, Ordering::SeqCst);
                        inner.exit_notify.notify_waiters();
                        inner.fail_closed(
                            LoomError::new(
                                ErrorKind::Upstream,
                                format!(
                                    "extension process exited: timed out reaping `{}`",
                                    inner.extension_id
                                ),
                            )
                            .with_phase(ErrorPhase::Transport),
                        );
                    }
                    return;
                }
            }
        }
    };
    let Some(inner) = inner.upgrade() else {
        return;
    };
    match status {
        Ok(status) => {
            inner.record_exit(status);
            let shutting_down = inner.shutdown_started.load(Ordering::SeqCst);
            let message = if shutting_down {
                format!("extension process exited: {status}")
            } else {
                format!("extension process exited unexpectedly: {status}")
            };
            inner.fail_closed(
                LoomError::new(ErrorKind::Upstream, message).with_phase(ErrorPhase::Transport),
            );
        }
        Err(error) => {
            inner.exited.store(true, Ordering::SeqCst);
            inner.exit_notify.notify_waiters();
            inner.fail_closed(
                LoomError::new(
                    ErrorKind::Upstream,
                    format!(
                        "extension process exited: wait failed for `{}`: {error}",
                        inner.extension_id
                    ),
                )
                .with_phase(ErrorPhase::Transport),
            );
        }
    }
}
