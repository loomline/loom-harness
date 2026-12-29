//! Async Tokio bidirectional JSON-RPC 2.0 transport over child stdio.
//!
//! Uses a single writer task with a prioritized cancellation lane, a bounded
//! stderr-drain task, a stdout reader task that spawns bounded concurrent tasks
//! for incoming plugin -> host requests (`service/invoke`), and an event-driven
//! exit supervisor awaiting `child.wait()` without busy polling.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use futures::channel::mpsc::UnboundedSender;
use loom_core::{
    CancellationToken, ErrorKind, ErrorPhase, LoomError, ModelEvent, ToolUpdateSender,
};
use loom_ext::abi::{AbiExecutionScope, HostServiceRouter};
use serde_json::{Value, json};
use tokio::process::Command;
use tokio::sync::{Notify, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::adapter::config::{RpcLaunchSpec, RpcLimitsConfig};
use crate::adapter::transport_io::{configure_tokio_process_group, stderr_loop};
use crate::adapter::transport_loops::{reader_loop, supervisor_loop, writer_loop};
use crate::codec::LfCodec;
use crate::process::RpcExit;
use crate::protocol::{RpcId, notification_envelope, request_envelope};

const MAX_ABANDONED_IDS: usize = 1024;
const MAX_RECENT_NOTIFY_SCOPES: usize = 256;
const WRITER_QUEUE_CAPACITY: usize = 256;
const CANCEL_QUEUE_CAPACITY: usize = 256;
const MAX_INFLIGHT_INCOMING: usize = 64;
const SIGTERM_WAIT: Duration = Duration::from_millis(200);
pub(super) const TASK_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) struct PendingRequest {
    pub(super) method: String,
    pub(super) sender: oneshot::Sender<Result<Value, LoomError>>,
}

#[derive(Default)]
pub(super) struct AbandonedIds {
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

    pub(super) fn remove(&mut self, id: &RpcId) -> bool {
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
    call_scopes: HashMap<String, (u64, AbiExecutionScope)>,
    call_cancels: HashMap<String, (u64, CancellationToken)>,
    tool_call_depths: HashMap<String, (u64, String, String, usize)>,
    recent_notify_scopes: HashMap<String, AbiExecutionScope>,
    recent_notify_cancels: HashMap<String, CancellationToken>,
    recent_notify_order: VecDeque<String>,
}

pub(super) type ProviderStreamEntry = (u64, UnboundedSender<ModelEvent>, Arc<AtomicUsize>);

pub(super) struct ConnState {
    pub(super) closed: Option<LoomError>,
    pub(super) pending: HashMap<u64, PendingRequest>,
    pub(super) abandoned: AbandonedIds,
    pub(super) progress: HashMap<String, (u64, ToolUpdateSender)>,
    pub(super) provider_streams: HashMap<String, ProviderStreamEntry>,
}

pub(super) enum WriterCmd {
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

/// Removes a registered provider stream sender when dropped.
pub(crate) struct ProviderStreamGuard {
    inner: Arc<TransportInner>,
    call_id: String,
    token: u64,
}

impl Drop for ProviderStreamGuard {
    fn drop(&mut self) {
        let mut state = self.inner.lock_state();
        if state
            .provider_streams
            .get(&self.call_id)
            .is_some_and(|(token, _, _)| *token == self.token)
        {
            state.provider_streams.remove(&self.call_id);
        }
    }
}

/// Removes an in-flight call's authoritative scope entry when dropped, unless
/// a newer call has replaced the same `call_id` slot.
pub(crate) struct ScopeGuard {
    inner: Arc<TransportInner>,
    call_id: String,
    token: u64,
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        let mut scopes = self.inner.lock_scopes();
        if scopes
            .call_scopes
            .get(&self.call_id)
            .is_some_and(|(token, _)| *token == self.token)
        {
            scopes.call_scopes.remove(&self.call_id);
        }
        if scopes
            .tool_call_depths
            .get(&self.call_id)
            .is_some_and(|(token, _, _, _)| *token == self.token)
        {
            scopes.tool_call_depths.remove(&self.call_id);
        }
    }
}

struct PendingGuard<'a> {
    inner: &'a TransportInner,
    id: u64,
    cancel_call_id: Option<&'a str>,
    cancel_token: Option<u64>,
    req_cancel: &'a CancellationToken,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        if let (Some(call_id), Some(token)) = (self.cancel_call_id, self.cancel_token) {
            let mut scopes = self.inner.lock_scopes();
            if scopes
                .call_cancels
                .get(call_id)
                .is_some_and(|(existing, _)| *existing == token)
            {
                scopes.call_cancels.remove(call_id);
            }
        }
        if self.inner.abandon_pending(self.id) {
            self.req_cancel.cancel();
            if let Some(call_id) = self.cancel_call_id {
                self.inner.send_cancel_best_effort(call_id);
            }
        }
    }
}

pub(super) struct TransportInner {
    pub(super) extension_id: String,
    pub(super) generation: u64,
    pid: u32,
    codec: LfCodec,
    limits: RpcLimitsConfig,
    pub(super) router: Arc<dyn HostServiceRouter>,
    state: Mutex<ConnState>,
    scopes: Mutex<ScopeState>,
    next_id: AtomicU64,
    frame_tx: Mutex<Option<mpsc::Sender<WriterCmd>>>,
    cancel_tx: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    pub(super) incoming_permits: Arc<Semaphore>,
    pub(super) exited: AtomicBool,
    exit: Mutex<Option<RpcExit>>,
    pub(super) exit_notify: Notify,
    kill_notify: Arc<Notify>,
    pub(super) transport_cancel: CancellationToken,
    pub(super) shutdown_started: AtomicBool,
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
        self.transport_cancel.cancel();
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
                provider_streams: HashMap::new(),
            }),
            scopes: Mutex::new(ScopeState {
                default_scope,
                active_scope: None,
                call_scopes: HashMap::new(),
                call_cancels: HashMap::new(),
                tool_call_depths: HashMap::new(),
                recent_notify_scopes: HashMap::new(),
                recent_notify_cancels: HashMap::new(),
                recent_notify_order: VecDeque::new(),
            }),
            next_id: AtomicU64::new(1),
            frame_tx: Mutex::new(Some(frame_tx)),
            cancel_tx: Mutex::new(Some(cancel_tx)),
            incoming_permits: Arc::new(Semaphore::new(MAX_INFLIGHT_INCOMING)),
            exited: AtomicBool::new(false),
            exit: Mutex::new(None),
            exit_notify: Notify::new(),
            kill_notify: Arc::clone(&kill_notify),
            transport_cancel: CancellationToken::new(),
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

    pub(crate) fn extension_id(&self) -> &str {
        &self.inner.extension_id
    }

    pub(crate) fn generation(&self) -> u64 {
        self.inner.generation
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

    pub(crate) fn next_call_id(&self) -> u64 {
        self.inner.next_id.fetch_add(1, Ordering::SeqCst)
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

    /// Retains a bounded mapping for one-way notification callbacks
    /// (`lifecycle/notify`, `bus/deliver`) so an asynchronous `service/invoke`
    /// emitted by the child after `notify().await` resolves the notification's
    /// authoritative scope and cancellation token without clobbering
    /// `active_scope`.
    pub(crate) fn record_notify_scope(&self, call_id: &str, scope: &AbiExecutionScope) {
        let mut scopes = self.inner.lock_scopes();
        if let Some(pos) = scopes
            .recent_notify_order
            .iter()
            .position(|existing| existing == call_id)
        {
            scopes.recent_notify_order.remove(pos);
        }
        scopes
            .recent_notify_scopes
            .insert(call_id.to_string(), scope.clone());
        scopes.recent_notify_cancels.insert(
            call_id.to_string(),
            self.inner.transport_cancel.child_token(),
        );
        scopes.recent_notify_order.push_back(call_id.to_string());
        while scopes.recent_notify_order.len() > MAX_RECENT_NOTIFY_SCOPES {
            if let Some(evicted) = scopes.recent_notify_order.pop_front() {
                scopes.recent_notify_scopes.remove(&evicted);
                scopes.recent_notify_cancels.remove(&evicted);
            }
        }
    }

    pub(crate) fn enter_call_scope(&self, call_id: &str, scope: &AbiExecutionScope) -> ScopeGuard {
        let token = self.next_call_id();
        let mut scopes = self.inner.lock_scopes();
        scopes.active_scope = Some(scope.clone());
        scopes
            .call_scopes
            .insert(call_id.to_string(), (token, scope.clone()));
        ScopeGuard {
            inner: Arc::clone(&self.inner),
            call_id: call_id.to_string(),
            token,
        }
    }

    pub(crate) fn enter_tool_call_scope(
        &self,
        call_id: &str,
        host_call_id: &str,
        scope: &AbiExecutionScope,
        nested_depth: usize,
    ) -> ScopeGuard {
        let token = self.next_call_id();
        let mut scopes = self.inner.lock_scopes();
        scopes.active_scope = Some(scope.clone());
        scopes
            .call_scopes
            .insert(call_id.to_string(), (token, scope.clone()));
        scopes.tool_call_depths.insert(
            call_id.to_string(),
            (
                token,
                host_call_id.to_string(),
                scope.session_id.clone(),
                nested_depth,
            ),
        );
        ScopeGuard {
            inner: Arc::clone(&self.inner),
            call_id: call_id.to_string(),
            token,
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

    pub(crate) fn register_provider_stream(
        &self,
        call_id: impl Into<String>,
        sender: UnboundedSender<ModelEvent>,
        emitted: Arc<AtomicUsize>,
    ) -> ProviderStreamGuard {
        let call_id = call_id.into();
        let token = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        self.inner
            .lock_state()
            .provider_streams
            .insert(call_id.clone(), (token, sender, emitted));
        ProviderStreamGuard {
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
        self.inner.transport_cancel.cancel();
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
    pub(super) fn lock_state(&self) -> MutexGuard<'_, ConnState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn lock_scopes(&self) -> MutexGuard<'_, ScopeState> {
        self.scopes.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn resolve_service_scope(&self, call_id: Option<&str>) -> AbiExecutionScope {
        let scopes = self.lock_scopes();
        if let Some(call_id) = call_id {
            if let Some((_, scope)) = scopes.call_scopes.get(call_id) {
                return scope.clone();
            }
            if let Some(scope) = scopes.recent_notify_scopes.get(call_id) {
                return scope.clone();
            }
        }
        scopes
            .active_scope
            .clone()
            .unwrap_or_else(|| scopes.default_scope.clone())
    }

    pub(super) fn resolve_service_cancel(&self, call_id: Option<&str>) -> CancellationToken {
        let scopes = self.lock_scopes();
        if let Some(call_id) = call_id {
            if let Some((_, token)) = scopes.call_cancels.get(call_id) {
                return token.child_token();
            }
            if let Some(token) = scopes.recent_notify_cancels.get(call_id) {
                return token.child_token();
            }
        }
        self.transport_cancel.child_token()
    }

    pub(super) fn resolve_nested_tool_caller(
        &self,
        call_id: Option<&str>,
        session_id: &str,
    ) -> Option<String> {
        let scopes = self.lock_scopes();
        resolve_nested_tool_caller_in_map(&scopes.tool_call_depths, call_id, session_id)
    }

    pub(super) async fn send_value(&self, value: &Value) -> Result<(), LoomError> {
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

    pub(super) fn record_exit(&self, status: ExitStatus) {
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

    pub(super) fn fail_closed(&self, error: LoomError) {
        self.transport_cancel.cancel();
        let pending: Vec<PendingRequest> = {
            let mut state = self.lock_state();
            if state.closed.is_some() {
                return;
            }
            state.closed = Some(error.clone());
            state.abandoned.clear();
            state.progress.clear();
            state.provider_streams.clear();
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
        let req_cancel = self.transport_cancel.child_token();
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let cancel_token = cancel_call_id.map(|call_id| {
            self.lock_scopes()
                .call_cancels
                .insert(call_id.to_string(), (id, req_cancel.clone()));
            id
        });
        let remove_cancel = |call_id: &str, token: u64| {
            let mut scopes = self.lock_scopes();
            if scopes
                .call_cancels
                .get(call_id)
                .is_some_and(|(existing, _)| *existing == token)
            {
                scopes.call_cancels.remove(call_id);
            }
        };
        let (tx, rx) = oneshot::channel();
        {
            let mut state = self.lock_state();
            if let Some(error) = state.closed.clone() {
                drop(state);
                if let (Some(call_id), Some(token)) = (cancel_call_id, cancel_token) {
                    remove_cancel(call_id, token);
                }
                return Err(error);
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
            req_cancel.cancel();
            if let (Some(call_id), Some(token)) = (cancel_call_id, cancel_token) {
                remove_cancel(call_id, token);
            }
            return Err(error);
        }
        let _guard = PendingGuard {
            inner: self,
            id,
            cancel_call_id,
            cancel_token,
            req_cancel: &req_cancel,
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
                Err(_) => {
                    req_cancel.cancel();
                    Err(self.closed_error().unwrap_or_else(|| {
                        LoomError::new(
                            ErrorKind::Internal,
                            format!("extension request `{method}` response channel closed"),
                        )
                    }))
                }
            },
            _ = tokio::time::sleep(timeout) => {
                req_cancel.cancel();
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
                req_cancel.cancel();
                if self.abandon_pending(id) && let Some(call_id) = cancel_call_id {
                    self.send_cancel_best_effort(call_id);
                }
                Err(LoomError::cancel().with_details(json!({ "method": method })))
            }
        }
    }
}

fn resolve_nested_tool_caller_in_map(
    tool_call_depths: &HashMap<String, (u64, String, String, usize)>,
    call_id: Option<&str>,
    session_id: &str,
) -> Option<String> {
    if let Some(id) = call_id {
        if let Some((_, host_id, entry_session, _)) = tool_call_depths.get(id)
            && entry_session == session_id
        {
            let prefix = format!("{host_id}:");
            return tool_call_depths
                .values()
                .filter(|(_, h, s, _)| s == session_id && (h == host_id || h.starts_with(&prefix)))
                .max_by_key(|(_, _, _, depth)| *depth)
                .map(|(_, h, _, _)| h.clone());
        }
        let prefix = format!("{id}:");
        if let Some(matched) = tool_call_depths
            .values()
            .filter(|(_, h, s, _)| s == session_id && (h == id || h.starts_with(&prefix)))
            .max_by_key(|(_, _, _, depth)| *depth)
            .map(|(_, h, _, _)| h.clone())
        {
            return Some(matched);
        }
    }
    tool_call_depths
        .values()
        .filter(|(_, _, s, _)| s == session_id)
        .max_by_key(|(_, _, _, depth)| *depth)
        .map(|(_, h, _, _)| h.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_nested_tool_caller_isolates_sessions_on_fallback_and_spoofed_ids() {
        let mut depths = HashMap::new();
        depths.insert(
            "a-1".to_string(),
            (1, "a".to_string(), "sess-a".to_string(), 0),
        );
        depths.insert(
            "b:nested-1-2".to_string(),
            (2, "b:nested-1".to_string(), "sess-b".to_string(), 1),
        );

        // Omitted, unknown, or cross-session call_id never leaks Session B's deeper entry.
        assert_eq!(
            resolve_nested_tool_caller_in_map(&depths, None, "sess-a").as_deref(),
            Some("a")
        );
        assert_eq!(
            resolve_nested_tool_caller_in_map(&depths, Some("unknown"), "sess-a").as_deref(),
            Some("a")
        );
        assert_eq!(
            resolve_nested_tool_caller_in_map(&depths, Some("b:nested-1-2"), "sess-a").as_deref(),
            Some("a")
        );
        assert_eq!(
            resolve_nested_tool_caller_in_map(&depths, None, "sess-empty"),
            None
        );

        // Same-session wire and raw host ancestor IDs both resolve to the deepest descendant.
        depths.insert(
            "a:nested-1-3".to_string(),
            (3, "a:nested-1".to_string(), "sess-a".to_string(), 1),
        );
        assert_eq!(
            resolve_nested_tool_caller_in_map(&depths, Some("a-1"), "sess-a").as_deref(),
            Some("a:nested-1")
        );
        assert_eq!(
            resolve_nested_tool_caller_in_map(&depths, Some("a"), "sess-a").as_deref(),
            Some("a:nested-1")
        );
    }
}
