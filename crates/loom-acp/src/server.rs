//! ACP connection server: reads ACP JSON-RPC lines, dispatches requests and
//! notifications concurrently, and streams `session/update` notifications.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_core::CancellationToken;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::backend::{AcpBackend, AcpEventSink};
use crate::error::AcpError;
use crate::protocol::{
    AcpEvent, AcpStopReason, AgentCapabilities, AuthenticateParams, EmptyResult, InitializeParams,
    InitializeResult, PROTOCOL_VERSION, PromptCapabilities, RequestPermissionOutcome,
    RequestPermissionParams, RequestPermissionResult, SessionCancelParams, SessionLoadParams,
    SessionNewParams, SessionNewResult, SessionPromptParams, SessionPromptResult, SessionUpdate,
    SessionUpdateParams, methods,
};
use crate::wire::{
    DEFAULT_MAX_FRAME_BYTES, FrameError, Incoming, Notification, Request, RequestId, Response,
    parse_frame_bytes, parse_incoming, read_frame, write_frame,
};

/// Server tunables.
#[derive(Debug, Clone)]
pub struct AcpServerConfig {
    /// Maximum payload bytes per line (excluding the line terminator).
    pub max_frame_bytes: usize,
    /// Time allowed for in-flight handlers to finish during shutdown and for
    /// the post-shutdown drain window.
    pub drain_timeout: Duration,
}

impl Default for AcpServerConfig {
    fn default() -> Self {
        Self {
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            drain_timeout: Duration::from_millis(250),
        }
    }
}

/// ACP server over one duplex byte stream.
pub struct AcpServer<B: AcpBackend> {
    backend: Arc<B>,
    config: AcpServerConfig,
}

impl<B: AcpBackend + 'static> AcpServer<B> {
    pub fn new(backend: Arc<B>) -> Self {
        Self {
            backend,
            config: AcpServerConfig::default(),
        }
    }

    pub fn with_config(mut self, config: AcpServerConfig) -> Self {
        self.config = config;
        self
    }

    /// Serve until the client closes its side of the stream.
    pub async fn serve<R, W>(self, reader: R, writer: W) -> io::Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        self.serve_with_shutdown(reader, writer, std::future::pending::<()>())
            .await
    }

    /// Serve until the client disconnects or `shutdown` resolves. Requests
    /// received after shutdown begins fail with `invalid_state`; active
    /// session work is cancelled.
    pub async fn serve_with_shutdown<R, W, F>(
        self,
        reader: R,
        writer: W,
        shutdown: F,
    ) -> io::Result<()>
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
        F: Future<Output = ()>,
    {
        let (outbound, mut lines) = mpsc::unbounded_channel::<String>();
        let mut writer_task = tokio::spawn(async move {
            let mut writer = writer;
            while let Some(line) = lines.recv().await {
                if write_frame(&mut writer, &line).await.is_err() {
                    break;
                }
            }
        });

        let state = Arc::new(ServerState::new(self.backend, self.config, outbound));
        let mut reader = BufReader::new(reader);
        let mut tasks: JoinSet<()> = JoinSet::new();
        let limit = state.config.max_frame_bytes;
        let mut shutdown = std::pin::pin!(shutdown);
        let mut explicit_shutdown = false;
        let mut reader_eof = false;

        loop {
            // Reap finished request handlers promptly so long-lived
            // connections do not accumulate completed task results.
            while tasks.try_join_next().is_some() {}
            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    state.begin_shutdown();
                    state.cancel_all_tokens();
                    state.spawn_cancels(&mut tasks);
                    explicit_shutdown = true;
                    break;
                }
                frame = read_frame(&mut reader, limit) => {
                    match frame {
                        Ok(Some(bytes)) => {
                            process_frame(&state, &mut tasks, &bytes, false).await;
                        }
                        Ok(None) => {
                            reader_eof = true;
                            break;
                        }
                        Err(FrameError::TooLarge { limit }) => {
                            state.send_response(
                                RequestId::Null,
                                Err(AcpError::invalid_request(format!(
                                    "frame exceeds maximum size of {limit} bytes"
                                ))),
                            );
                            reader_eof = true;
                            break;
                        }
                        Err(FrameError::Io(_)) | Err(FrameError::InvalidUtf8) => {
                            reader_eof = true;
                            break;
                        }
                    }
                }
            }
        }

        if explicit_shutdown {
            // Drain briefly so a client still connected observes invalid_state
            // for requests sent after shutdown instead of a silent EOF.
            let deadline = tokio::time::sleep(state.config.drain_timeout);
            tokio::pin!(deadline);
            loop {
                tokio::select! {
                    _ = &mut deadline => break,
                    frame = read_frame(&mut reader, limit) => {
                        match frame {
                            Ok(Some(bytes)) => {
                                process_frame_rejecting(&state, &bytes);
                            }
                            Ok(None) | Err(_) => break,
                        }
                    }
                }
            }
        }

        if reader_eof {
            // Cancel active turns so backends release resources after a
            // disconnected client, but let already-received fast handlers
            // finish and flush their responses.
            state.begin_shutdown();
            state.cancel_all_tokens();
            state.spawn_cancels(&mut tasks);
        }

        drain_tasks(&mut tasks, state.config.drain_timeout).await;
        let _ = state.backend.shutdown().await;
        let drain_timeout = state.config.drain_timeout;
        drop(state);
        // Bound writer shutdown so a stalled output pipe cannot hang server exit.
        if tokio::time::timeout(drain_timeout, &mut writer_task)
            .await
            .is_err()
        {
            writer_task.abort();
            let _ = writer_task.await;
        }
        Ok(())
    }
}

/// Convenience entry point serving `backend` over `reader`/`writer`.
pub async fn serve_acp<R, W, B>(reader: R, writer: W, backend: Arc<B>) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
    B: AcpBackend + 'static,
{
    AcpServer::new(backend).serve(reader, writer).await
}

async fn drain_tasks(tasks: &mut JoinSet<()>, timeout_duration: Duration) {
    let drained = tokio::time::timeout(timeout_duration, async {
        while tasks.join_next().await.is_some() {}
    })
    .await;
    if drained.is_err() {
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
    }
}

async fn process_frame<B: AcpBackend + 'static>(
    state: &Arc<ServerState<B>>,
    tasks: &mut JoinSet<()>,
    bytes: &[u8],
    rejecting: bool,
) {
    let line = match parse_frame_bytes(bytes) {
        Ok(line) => line,
        Err(_) => {
            if !rejecting {
                state.send_response(
                    RequestId::Null,
                    Err(AcpError::parse_error("frame is not valid UTF-8")),
                );
            }
            return;
        }
    };
    match parse_incoming(line) {
        Incoming::Request(request) => {
            if rejecting {
                state.send_response(
                    request.id,
                    Err(AcpError::invalid_state("server is shutting down")),
                );
                return;
            }
            if request.method == methods::INITIALIZE {
                // Handle the handshake inline so pipelined requests see the
                // initialized state deterministically.
                let result = state
                    .clone()
                    .handle_request(methods::INITIALIZE, request.params, false)
                    .await;
                state.send_response(request.id, result);
                return;
            }
            let state = state.clone();
            tasks.spawn(async move {
                let result = state
                    .clone()
                    .handle_request(&request.method, request.params, false)
                    .await;
                state.send_response(request.id, result);
            });
        }
        Incoming::Notification(notification) => {
            if rejecting {
                return;
            }
            handle_notification(state, notification);
        }
        Incoming::Response(response) => {
            if rejecting {
                return;
            }
            let state = state.clone();
            tasks.spawn(async move {
                state.handle_client_response(response).await;
            });
        }
        Incoming::Invalid { id, error } => {
            if !rejecting {
                state.send_value(&Response::error(id.unwrap_or(RequestId::Null), error));
            }
        }
    }
}

fn process_frame_rejecting<B: AcpBackend + 'static>(state: &Arc<ServerState<B>>, bytes: &[u8]) {
    let line = match parse_frame_bytes(bytes) {
        Ok(line) => line,
        Err(_) => return,
    };
    match parse_incoming(line) {
        Incoming::Request(request) => {
            state.send_response(
                request.id,
                Err(AcpError::invalid_state("server is shutting down")),
            );
        }
        Incoming::Invalid { id, error } => {
            state.send_value(&Response::error(id.unwrap_or(RequestId::Null), error));
        }
        Incoming::Notification(_) | Incoming::Response(_) => {}
    }
}

fn handle_notification<B: AcpBackend + 'static>(
    state: &Arc<ServerState<B>>,
    notification: Notification,
) {
    if notification.method != methods::SESSION_CANCEL {
        return;
    }
    let Ok(params) =
        serde_json::from_value::<SessionCancelParams>(notification.params.unwrap_or(Value::Null))
    else {
        return;
    };
    if params.session_id.trim().is_empty() {
        return;
    }
    let Some(session) = state.session(&params.session_id) else {
        return;
    };
    let Some(token) = session.active_token() else {
        return;
    };
    token.cancel();
    let backend = state.backend.clone();
    let session_id = params.session_id;
    tokio::spawn(async move {
        let _ = backend.cancel(&session_id).await;
    });
}

struct ServerState<B: AcpBackend> {
    backend: Arc<B>,
    config: AcpServerConfig,
    outbound: mpsc::UnboundedSender<String>,
    sessions: Mutex<HashMap<String, Arc<SessionState>>>,
    initialized: AtomicBool,
    shutting_down: AtomicBool,
    next_outbound_id: AtomicI64,
    pending_permissions: Mutex<HashMap<i64, PendingPermission>>,
}

struct PendingPermission {
    interaction_id: String,
    session_id: String,
}

struct SessionState {
    prompt_lock: tokio::sync::Mutex<()>,
    active: Mutex<Option<CancellationToken>>,
}

impl SessionState {
    fn new() -> Self {
        Self {
            prompt_lock: tokio::sync::Mutex::new(()),
            active: Mutex::new(None),
        }
    }

    fn active_token(&self) -> Option<CancellationToken> {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

struct ActiveGuard {
    session: Arc<SessionState>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        *self
            .session
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
    }
}

impl<B: AcpBackend + 'static> ServerState<B> {
    fn new(
        backend: Arc<B>,
        config: AcpServerConfig,
        outbound: mpsc::UnboundedSender<String>,
    ) -> Self {
        Self {
            backend,
            config,
            outbound,
            sessions: Mutex::new(HashMap::new()),
            initialized: AtomicBool::new(false),
            shutting_down: AtomicBool::new(false),
            next_outbound_id: AtomicI64::new(1),
            pending_permissions: Mutex::new(HashMap::new()),
        }
    }

    fn send_value<T: Serialize>(&self, value: &T) -> bool {
        match serde_json::to_string(value) {
            Ok(line) => self.outbound.send(line).is_ok(),
            Err(_) => false,
        }
    }

    fn send_response(&self, id: RequestId, result: Result<Value, AcpError>) {
        match result {
            Ok(value) => {
                self.send_value(&Response::success(id, value));
            }
            Err(error) => {
                self.send_value(&Response::error(id, error.to_rpc_error()));
            }
        }
    }

    fn send_notification<T: Serialize>(&self, method: &str, params: T) {
        let Ok(value) = serde_json::to_value(params) else {
            return;
        };
        self.send_value(&Notification::new(method).with_params(value));
    }

    fn session(&self, session_id: &str) -> Option<Arc<SessionState>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
    }

    fn insert_session(&self, session_id: &str, session: Arc<SessionState>) -> bool {
        let mut sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if sessions.contains_key(session_id) {
            return false;
        }
        sessions.insert(session_id.to_string(), session);
        true
    }

    fn begin_shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
    }

    fn active_session_ids(&self) -> Vec<String> {
        let sessions = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        sessions
            .iter()
            .filter(|(_, session)| session.active_token().is_some())
            .map(|(id, _)| id.clone())
            .collect()
    }

    fn cancel_all_tokens(&self) {
        let sessions: Vec<Arc<SessionState>> = self
            .sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .values()
            .cloned()
            .collect();
        for session in sessions {
            if let Some(token) = session.active_token() {
                token.cancel();
            }
        }
    }

    fn spawn_cancels(&self, tasks: &mut JoinSet<()>) {
        for session_id in self.active_session_ids() {
            let backend = self.backend.clone();
            tasks.spawn(async move {
                let _ = backend.cancel(&session_id).await;
            });
        }
    }

    async fn handle_request(
        self: Arc<Self>,
        method: &str,
        params: Option<Value>,
        shutting_down_at_receipt: bool,
    ) -> Result<Value, AcpError> {
        if shutting_down_at_receipt {
            return Err(AcpError::invalid_state("server is shutting down"));
        }
        if method != methods::INITIALIZE && !self.initialized.load(Ordering::SeqCst) {
            return Err(AcpError::not_initialized());
        }
        match method {
            methods::INITIALIZE => self.handle_initialize(params),
            methods::AUTHENTICATE => {
                let params: AuthenticateParams = parse_params(params)?;
                let _ = params;
                Err(AcpError::unsupported("authenticate"))
            }
            methods::SESSION_NEW => self.handle_session_new(params).await,
            methods::SESSION_LOAD => self.handle_session_load(params).await,
            methods::SESSION_PROMPT => self.handle_session_prompt(params).await,
            other => Err(AcpError::method_not_found(other)),
        }
    }

    fn handle_initialize(&self, params: Option<Value>) -> Result<Value, AcpError> {
        let params: InitializeParams = parse_params(params)?;
        if params.protocol_version != PROTOCOL_VERSION {
            return Err(AcpError::invalid_params(format!(
                "unsupported protocolVersion {}; supported version is {PROTOCOL_VERSION}",
                params.protocol_version
            )));
        }
        self.initialized.store(true, Ordering::SeqCst);
        let result = InitializeResult {
            protocol_version: PROTOCOL_VERSION,
            agent_capabilities: AgentCapabilities {
                load_session: Some(self.backend.supports_load_session()),
                prompt_capabilities: Some(PromptCapabilities::default()),
            },
            auth_methods: Vec::new(),
        };
        to_value(result)
    }

    async fn handle_session_new(
        self: &Arc<Self>,
        params: Option<Value>,
    ) -> Result<Value, AcpError> {
        let params: SessionNewParams = parse_params(params)?;
        params.validate()?;
        let session_id = self.backend.create_session(&params.cwd).await?;
        if session_id.trim().is_empty() {
            return Err(AcpError::backend("backend returned an empty session id"));
        }
        if !self.insert_session(&session_id, Arc::new(SessionState::new())) {
            return Err(AcpError::backend(format!(
                "duplicate session id: {session_id}"
            )));
        }
        to_value(SessionNewResult { session_id })
    }

    async fn handle_session_load(
        self: &Arc<Self>,
        params: Option<Value>,
    ) -> Result<Value, AcpError> {
        let params: SessionLoadParams = parse_params(params)?;
        params.validate()?;
        if !self.backend.supports_load_session() {
            return Err(AcpError::unsupported("session/load"));
        }
        self.backend
            .load_session(&params.session_id, params.cwd.as_deref())
            .await?;
        self.insert_session(&params.session_id, Arc::new(SessionState::new()));
        to_value(EmptyResult {})
    }

    async fn handle_session_prompt(
        self: &Arc<Self>,
        params: Option<Value>,
    ) -> Result<Value, AcpError> {
        let params: SessionPromptParams = parse_params(params)?;
        let blocks = params.validate()?;
        let session = self
            .session(&params.session_id)
            .ok_or_else(|| AcpError::session_not_found(&params.session_id))?;
        let _prompt_guard = session.prompt_lock.lock().await;
        // Publish the active cancellation token before checking `shutting_down`
        // so concurrent `begin_shutdown()` + `cancel_all_tokens()` cannot miss
        // an admitted prompt.
        let token = CancellationToken::new();
        *session
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(token);
        let _active_guard = ActiveGuard {
            session: session.clone(),
        };
        if self.shutting_down.load(Ordering::SeqCst) {
            return Err(AcpError::invalid_state("server is shutting down"));
        }
        let sink: AcpEventSink = {
            let state = self.clone();
            let session_id = params.session_id.clone();
            Arc::new(move |event| {
                ServerState::emit_backend_event(&state, &session_id, event);
            })
        };
        let result = self.backend.prompt(&params.session_id, blocks, sink).await;
        drop(_active_guard);
        self.clear_pending_permissions(&params.session_id).await;
        let stop_reason: AcpStopReason = result?;
        to_value(SessionPromptResult { stop_reason })
    }

    fn emit_backend_event(state: &Arc<Self>, session_id: &str, event: AcpEvent) {
        match event {
            AcpEvent::Update(update) => {
                state.send_notification(
                    methods::SESSION_UPDATE,
                    SessionUpdateParams {
                        session_id: session_id.to_string(),
                        update,
                    },
                );
            }
            AcpEvent::PermissionRequest {
                interaction_id,
                tool_call,
                options,
            } => {
                if !state.backend.supports_permissions() {
                    let backend = state.backend.clone();
                    tokio::spawn(async move {
                        let _ = backend
                            .resolve_permission(
                                &interaction_id,
                                RequestPermissionOutcome::Cancelled,
                            )
                            .await;
                    });
                    return;
                }
                let request_id = state.next_outbound_id.fetch_add(1, Ordering::SeqCst);
                state
                    .pending_permissions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(
                        request_id,
                        PendingPermission {
                            interaction_id,
                            session_id: session_id.to_string(),
                        },
                    );
                let params = RequestPermissionParams {
                    session_id: session_id.to_string(),
                    tool_call,
                    options,
                };
                let sent = state.send_value(
                    &Request::new(request_id, methods::SESSION_REQUEST_PERMISSION)
                        .with_params(to_value(params).unwrap_or(Value::Null)),
                );
                if !sent {
                    let removed = state
                        .pending_permissions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&request_id);
                    if let Some(pending) = removed {
                        let backend = state.backend.clone();
                        tokio::spawn(async move {
                            let _ = backend
                                .resolve_permission(
                                    &pending.interaction_id,
                                    RequestPermissionOutcome::Cancelled,
                                )
                                .await;
                        });
                    }
                }
            }
        }
    }

    async fn handle_client_response(self: Arc<Self>, response: Response) {
        let id = match response.id() {
            RequestId::Number(id) => *id,
            _ => return,
        };
        let Some(pending) = self
            .pending_permissions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id)
        else {
            return;
        };
        let outcome = match response {
            Response::Success { result, .. } => {
                serde_json::from_value::<RequestPermissionResult>(result)
                    .map(|result| result.outcome)
                    .unwrap_or(RequestPermissionOutcome::Cancelled)
            }
            Response::Error { .. } => RequestPermissionOutcome::Cancelled,
        };
        if let Err(error) = self
            .backend
            .resolve_permission(&pending.interaction_id, outcome.clone())
            .await
        {
            // The pending ACP request is already removed. Surface the failure
            // and resolve the backend interaction as cancelled so the active
            // turn is not left blocked on a permission that can never settle.
            self.send_notification(
                methods::SESSION_UPDATE,
                SessionUpdateParams {
                    session_id: pending.session_id.clone(),
                    update: SessionUpdate::message_chunk(format!(
                        "permission resolution failed: {error}; request cancelled"
                    )),
                },
            );
            let cancelled = if matches!(outcome, RequestPermissionOutcome::Cancelled) {
                false
            } else {
                self.backend
                    .resolve_permission(
                        &pending.interaction_id,
                        RequestPermissionOutcome::Cancelled,
                    )
                    .await
                    .is_ok()
            };
            if !cancelled {
                let _ = self.backend.cancel(&pending.session_id).await;
            }
        }
    }

    async fn clear_pending_permissions(&self, session_id: &str) {
        let removed: Vec<PendingPermission> = {
            let mut pending = self
                .pending_permissions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let ids: Vec<i64> = pending
                .iter()
                .filter(|(_, entry)| entry.session_id == session_id)
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| pending.remove(&id))
                .collect()
        };
        for entry in removed {
            let _ = self
                .backend
                .resolve_permission(&entry.interaction_id, RequestPermissionOutcome::Cancelled)
                .await;
        }
    }
}

fn parse_params<T: DeserializeOwned>(params: Option<Value>) -> Result<T, AcpError> {
    let value = params.unwrap_or(Value::Null);
    serde_json::from_value(value).map_err(|error| AcpError::invalid_params(error.to_string()))
}

fn to_value<T: Serialize>(value: T) -> Result<Value, AcpError> {
    serde_json::to_value(value).map_err(|error| AcpError::internal(error.to_string()))
}

#[cfg(test)]
#[path = "server_tests.rs"]
mod tests;
