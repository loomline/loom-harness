use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use loom_artifacts::BlobStore;
use loom_core::{CancellationToken, ErrorKind, ErrorPhase, LoomError};
use loom_protocol::jsonrpc::{Incoming, Notification, Request, RequestId, Response, RpcError};
use loom_protocol::methods;
use loom_protocol::results::{ModelSummary, SessionListEntry};
use loom_protocol::triggers::TriggerGroup;
use loom_session::{Session, SessionStore};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;

use crate::attachments::Upload;
use crate::backend::{BackendCapabilities, BackendFactory, MethodGate};
use crate::board::{ArtifactListProvider, BoardProvider};
use crate::extension_ui::{DEFAULT_EXTENSION_UI_TIMEOUT, ExtensionUiShared};
use crate::handlers::{self, MethodHandler, MethodOutcome};
use crate::ownership::SessionOwnershipRegistry;
use crate::runtime::SessionRuntime;

/// Source of model summaries for `model/list` when no session runtime is
/// selected.
pub type ModelListSource = Arc<dyn Fn() -> Vec<ModelSummary> + Send + Sync>;

/// Host hook that enriches `session/list` entries from stored session data.
/// Hosts use it to supply relationship or metadata fields (for example a
/// parent session id) without app-server knowing host record conventions.
pub type SessionListDecorator = Arc<dyn Fn(&Session, &mut SessionListEntry) + Send + Sync>;

/// Host hook that enriches `session/list` entries with live in-memory state
/// after stored session metadata and owned `SubsessionDescriptor`s are merged.
pub type LiveSessionDecorator = Arc<dyn Fn(&mut SessionListEntry) + Send + Sync>;

/// Host hook supplying trigger/mention completion groups for `trigger/list`.
/// Receives `(session_id, prefix, query)`.
pub type TriggerProvider =
    Arc<dyn Fn(&str, Option<&str>, Option<&str>) -> Vec<TriggerGroup> + Send + Sync>;

/// Server runtime configuration. Defaults are chosen for a single local
/// client; tests may override capacities and limits.
#[derive(Clone)]
pub struct ServerConfig {
    pub blob_store: Arc<dyn BlobStore>,
    pub max_frame_bytes: usize,
    pub outbound_capacity: usize,
    pub max_artifact_read_bytes: usize,
    pub max_journal_events: usize,
    pub server_name: String,
    pub server_version: String,
    /// When set, session event journals and epochs persist under this
    /// directory across server restarts.
    pub journal_dir: Option<PathBuf>,
    /// Store used by `session/list`, `session/set_name`, and `session/delete`
    /// when no registered runtime owns the session.
    pub store: Option<Arc<dyn SessionStore>>,
    /// Fallback model catalog for `model/list` without a session runtime.
    pub models: Option<ModelListSource>,
    /// Workspace metadata reported in the `initialize` result.
    pub workspace: Option<loom_protocol::WorkspaceInfo>,
    /// How long a backend wait blocks for an extension UI resolution before
    /// the server emits `extension/ui/close` and fails the waiter with a
    /// timeout error.
    pub extension_ui_timeout: Duration,
    /// Backend capabilities advertised during `initialize` and used to gate
    /// method dispatch. Defaults enable every capability.
    pub capabilities: BackendCapabilities,
    /// Additional method handlers registered by the embedding host. They are
    /// dispatched through the same registry as built-in methods; a custom
    /// handler with a built-in name replaces the built-in.
    pub method_handlers: HashMap<String, Arc<MethodHandler>>,
    /// Extra directory/file names skipped by workspace file search. Empty by
    /// default; hosts pass their workspace state directory name (for example
    /// `.loom`) so state files never show up in search results.
    pub ignored_search_names: Vec<String>,
    /// Optional host hook decorating `session/list` entries from stored
    /// sessions.
    pub session_list_decorator: Option<SessionListDecorator>,
    /// Optional host hook enriching `session/list` entries with live state.
    pub live_session_decorator: Option<LiveSessionDecorator>,
    /// Optional host provider supplying trigger/mention groups for `trigger/list`.
    pub trigger_provider: Option<TriggerProvider>,
    /// Optional host provider backing `board/list`, `board/read`, `board/post`,
    /// and `board/mark_read` when `capabilities.boards` is true.
    pub board_provider: Option<Arc<dyn BoardProvider>>,
    /// Optional host provider backing `artifact/list` when
    /// `capabilities.artifact_list` is true.
    pub artifact_list_provider: Option<Arc<dyn ArtifactListProvider>>,
    /// Capability gates registered together with custom method handlers.
    pub method_gates: std::collections::BTreeMap<String, MethodGate>,
    /// Server-level session ownership registry shared across connections.
    pub ownership: Arc<SessionOwnershipRegistry>,
    /// Optional timeout applied to pending approval and user-input interactions.
    pub interaction_timeout: Option<Duration>,
}

impl ServerConfig {
    pub fn new(blob_store: Arc<dyn BlobStore>) -> Self {
        Self {
            blob_store,
            max_frame_bytes: loom_protocol::DEFAULT_MAX_FRAME_BYTES,
            outbound_capacity: 1024,
            max_artifact_read_bytes: 1024 * 1024,
            max_journal_events: 4096,
            server_name: "loom-app-server".to_string(),
            server_version: env!("CARGO_PKG_VERSION").to_string(),
            journal_dir: None,
            store: None,
            models: None,
            workspace: None,
            extension_ui_timeout: DEFAULT_EXTENSION_UI_TIMEOUT,
            capabilities: BackendCapabilities::default(),
            method_handlers: HashMap::new(),
            ignored_search_names: Vec::new(),
            session_list_decorator: None,
            live_session_decorator: None,
            trigger_provider: None,
            board_provider: None,
            artifact_list_provider: None,
            method_gates: std::collections::BTreeMap::new(),
            ownership: Arc::new(SessionOwnershipRegistry::new()),
            interaction_timeout: None,
        }
    }

    /// Shares a server-level [`SessionOwnershipRegistry`] across connections.
    pub fn with_ownership(mut self, ownership: Arc<SessionOwnershipRegistry>) -> Self {
        self.ownership = ownership;
        self
    }

    /// Sets the deadline duration applied to newly created pending interactions.
    pub fn with_interaction_timeout(mut self, timeout: Duration) -> Self {
        self.interaction_timeout = Some(timeout);
        self
    }

    pub fn with_capabilities(mut self, capabilities: BackendCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Sets the extension host API version advertised by `initialize`.
    pub fn with_api_version(mut self, api_version: u32) -> Self {
        self.capabilities.api_version = api_version;
        self
    }

    /// Registers a custom JSON-RPC method handler on this server config.
    pub fn with_method<F, Fut>(mut self, name: impl Into<String>, handler: F) -> Self
    where
        F: Fn(Arc<ConnectionState>, Request) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<MethodOutcome, RpcError>> + Send + 'static,
    {
        self.method_handlers
            .insert(name.into(), Arc::new(MethodHandler::new(handler)));
        self
    }

    /// Registers a custom method gated by a host capability predicate or
    /// named gate.
    pub fn with_gated_method<F, Fut>(
        mut self,
        name: impl Into<String>,
        gate: MethodGate,
        handler: F,
    ) -> Self
    where
        F: Fn(Arc<ConnectionState>, Request) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<MethodOutcome, RpcError>> + Send + 'static,
    {
        let name = name.into();
        self.method_gates.insert(name.clone(), gate);
        self.method_handlers
            .insert(name, Arc::new(MethodHandler::new(handler)));
        self
    }

    /// Registers a custom method gated by a named host capability.
    pub fn with_method_capability<F, Fut>(
        self,
        name: impl Into<String>,
        capability: impl Into<String>,
        handler: F,
    ) -> Self
    where
        F: Fn(Arc<ConnectionState>, Request) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Result<MethodOutcome, RpcError>> + Send + 'static,
    {
        self.with_gated_method(name, MethodGate::capability(capability), handler)
    }

    /// Installs the host hook that decorates `session/list` entries.
    pub fn with_session_list_decorator(mut self, decorator: SessionListDecorator) -> Self {
        self.session_list_decorator = Some(decorator);
        self
    }

    /// Installs the host hook that enriches `session/list` entries with live state.
    pub fn with_live_session_decorator(mut self, decorator: LiveSessionDecorator) -> Self {
        self.live_session_decorator = Some(decorator);
        self
    }

    /// Installs the host provider backing `trigger/list`.
    pub fn with_trigger_provider(mut self, provider: TriggerProvider) -> Self {
        self.trigger_provider = Some(provider);
        self
    }

    /// Installs the host provider backing `board/*` RPCs.
    pub fn with_board_provider(mut self, provider: Arc<dyn BoardProvider>) -> Self {
        self.board_provider = Some(provider);
        self
    }

    /// Installs the host provider backing `artifact/list`.
    pub fn with_artifact_list_provider(mut self, provider: Arc<dyn ArtifactListProvider>) -> Self {
        self.artifact_list_provider = Some(provider);
        self
    }

    pub fn with_extension_ui_timeout(mut self, timeout: Duration) -> Self {
        self.extension_ui_timeout = timeout;
        self
    }

    pub fn with_journal_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.journal_dir = Some(dir.into());
        self
    }

    pub fn with_store(mut self, store: Arc<dyn SessionStore>) -> Self {
        self.store = Some(store);
        self
    }

    pub fn with_models(mut self, models: ModelListSource) -> Self {
        self.models = Some(models);
        self
    }

    pub fn with_workspace(mut self, workspace: loom_protocol::WorkspaceInfo) -> Self {
        self.workspace = Some(workspace);
        self
    }

    /// Sets directory/file names skipped by workspace file search in addition
    /// to the built-in `.git`, `node_modules`, and `target` skips.
    pub fn with_ignored_search_names<I, S>(mut self, names: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.ignored_search_names = names.into_iter().map(Into::into).collect();
        self
    }
}

/// One registered in-flight workspace file search.
#[derive(Debug, Clone)]
pub struct ActiveSearch {
    pub id: u64,
    pub token: CancellationToken,
}

/// One outbound JSON line. Responses and notifications share one ordered queue
/// so protocol ordering and backpressure apply uniformly.
#[derive(Debug, Clone)]
pub enum Outbound {
    Response(Response),
    Notification(Notification),
}

impl Outbound {
    pub fn to_json(&self) -> String {
        match self {
            Outbound::Response(response) => serde_json::to_string(response),
            Outbound::Notification(notification) => serde_json::to_string(notification),
        }
        .expect("outbound protocol messages are serializable")
    }
}

pub struct ConnectionState {
    pub config: ServerConfig,
    pub factory: BackendFactory,
    pub outbound: mpsc::Sender<Outbound>,
    /// Server-level session ownership registry shared across connections.
    pub ownership: Arc<SessionOwnershipRegistry>,
    /// Subscriber IDs registered by this connection (`session_id -> sub_id`).
    pub subscriptions: tokio::sync::Mutex<HashMap<String, u64>>,
    pub uploads: tokio::sync::Mutex<HashMap<String, Upload>>,
    /// Active workspace file searches keyed by client `search_id`. Removing an
    /// entry cancels its traversal token; `ActiveSearch::id` lets a finishing
    /// search clean up only its own registration after a cancel-and-reuse of
    /// the same id.
    pub searches: std::sync::Mutex<HashMap<String, ActiveSearch>>,
    pub(crate) next_search_id: AtomicU64,
    /// Client extension-UI capability and pending request registry shared by
    /// all runtimes on this connection.
    pub extension_ui: Arc<ExtensionUiShared>,
    /// Per-child forwarded-event sequence watermarks, shared server-wide via
    /// the ownership registry.
    pub(crate) child_event_seqs: Arc<std::sync::Mutex<HashMap<String, u64>>>,
    /// Serializes child-event persistence/forwarding with `session/history`
    /// snapshots so messages and forwarded-event cursors are observed
    /// together; shared server-wide via the ownership registry.
    pub(crate) child_event_sync: Arc<std::sync::Mutex<()>>,
    /// Registered JSON-RPC method handlers: built-ins plus host-provided
    /// custom registrations.
    method_handlers: HashMap<String, Arc<MethodHandler>>,
    initialized: AtomicBool,
    /// Cancelled when the connection stops reading so queued outbound sends
    /// release any runtime state locks they hold, letting shutdown cancel and
    /// clean up turns instead of deadlocking behind a blocked writer.
    outbound_close: CancellationToken,
}

impl ConnectionState {
    pub fn new(
        config: ServerConfig,
        factory: BackendFactory,
        outbound: mpsc::Sender<Outbound>,
    ) -> Self {
        let outbound_close = CancellationToken::new();
        let ownership = config.ownership.clone();
        let child_event_seqs = ownership.child_event_seqs();
        let child_event_sync = ownership.child_event_sync();
        let extension_ui = Arc::new(
            ExtensionUiShared::new(
                outbound.clone(),
                outbound_close.clone(),
                config.extension_ui_timeout,
            )
            .with_ownership(ownership.clone()),
        );
        let method_handlers = handlers::build_registry(&config.method_handlers);
        Self {
            config,
            factory,
            outbound,
            ownership,
            subscriptions: tokio::sync::Mutex::new(HashMap::new()),
            uploads: tokio::sync::Mutex::new(HashMap::new()),
            searches: std::sync::Mutex::new(HashMap::new()),
            next_search_id: AtomicU64::new(0),
            extension_ui,
            child_event_seqs,
            child_event_sync,
            method_handlers,
            initialized: AtomicBool::new(false),
            outbound_close,
        }
    }

    /// Ensures this connection has exactly one subscriber registered for
    /// `session_id` in the server-level ownership registry.
    pub async fn ensure_subscribed(&self, session_id: &str) {
        let mut subs = self.subscriptions.lock().await;
        if subs.contains_key(session_id) {
            return;
        }
        let id = self.ownership.add_subscriber(
            session_id,
            self.outbound.clone(),
            self.outbound_close.clone(),
        );
        subs.insert(session_id.to_string(), id);
    }

    /// Detaches this connection's subscriber from `session_id`, returning the
    /// number of other subscribers still attached.
    pub async fn detach_subscriber(&self, session_id: &str) -> usize {
        let sub_id = self.subscriptions.lock().await.remove(session_id);
        match sub_id {
            Some(id) => self.ownership.remove_subscriber(session_id, id),
            None => self.ownership.subscriber_count(session_id),
        }
    }

    pub(crate) fn method_handler(&self, method: &str) -> Option<Arc<MethodHandler>> {
        self.method_handlers.get(method).cloned()
    }

    /// Whether `method` is enabled by host capabilities and configuration.
    pub(crate) fn supports_method(&self, method: &str) -> bool {
        if !self.config.capabilities.supports_method(method) {
            return false;
        }
        if matches!(method, methods::FILES_SEARCH | methods::FILES_SEARCH_CANCEL)
            && self.config.workspace.is_none()
        {
            return false;
        }
        if matches!(
            method,
            methods::BOARD_LIST
                | methods::BOARD_READ
                | methods::BOARD_POST
                | methods::BOARD_MARK_READ
        ) && self.config.board_provider.is_none()
        {
            return false;
        }
        if method == methods::ARTIFACT_LIST && self.config.artifact_list_provider.is_none() {
            return false;
        }
        if let Some(gate) = self.config.method_gates.get(method) {
            return gate.allows(&self.config.capabilities);
        }
        true
    }

    /// Methods registered on this connection and enabled by capabilities:
    /// protocol methods in `methods::ALL` order followed by sorted custom
    /// method names.
    pub fn advertised_methods(&self) -> Vec<String> {
        let mut advertised: Vec<String> = methods::ALL
            .iter()
            .filter(|method| {
                self.method_handlers.contains_key(**method) && self.supports_method(method)
            })
            .map(|method| (*method).to_string())
            .collect();
        let mut custom: Vec<String> = self
            .method_handlers
            .keys()
            .filter(|name| !methods::ALL.contains(&name.as_str()) && self.supports_method(name))
            .cloned()
            .collect();
        custom.sort();
        advertised.extend(custom);
        advertised
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::SeqCst)
    }

    pub fn mark_initialized(&self) {
        self.initialized.store(true, Ordering::SeqCst);
    }

    #[allow(dead_code)]
    pub(crate) fn outbound_close_token(&self) -> CancellationToken {
        self.outbound_close.clone()
    }

    fn close_outbound(&self) {
        self.outbound_close.cancel();
    }

    pub async fn send_outbound(&self, message: Outbound) {
        if self.outbound_close.is_cancelled() {
            return;
        }
        tokio::select! {
            biased;
            _ = self.outbound_close.cancelled() => {}
            _ = self.outbound.send(message) => {}
        }
    }

    pub async fn send_result(&self, id: RequestId, result: Value) {
        self.send_outbound(Outbound::Response(Response::success(id, result)))
            .await;
    }

    pub async fn send_error(&self, id: RequestId, error: RpcError) {
        self.send_outbound(Outbound::Response(Response::error(id, error)))
            .await;
    }
}

/// Serves one JSON-RPC connection until the reader reaches EOF or an oversize
/// frame forces a close. The writer task drains the bounded outbound queue;
/// producers await channel capacity so no event is dropped under a slow
/// client.
pub async fn serve<R, W>(
    reader: R,
    writer: W,
    config: ServerConfig,
    factory: BackendFactory,
) -> Result<(), LoomError>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let max_frame_bytes = config.max_frame_bytes;
    // Keep the outbound frame guard at least DEFAULT_MAX_FRAME_BYTES so small
    // inbound DoS limits (for example in handshake tests) do not break
    // `initialize` responses while default connections never exceed 4 MiB.
    let max_outbound_frame_bytes = max_frame_bytes.max(loom_protocol::DEFAULT_MAX_FRAME_BYTES);
    let outbound_capacity = config.outbound_capacity.max(1);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Outbound>(outbound_capacity);
    let state = Arc::new(ConnectionState::new(config, factory, outbound_tx));
    let mut writer = writer;
    let mut writer_task = tokio::spawn(async move {
        while let Some(message) = outbound_rx.recv().await {
            let Some(line) = fit_outbound_frame(&message, max_outbound_frame_bytes) else {
                continue;
            };
            if loom_protocol::write_frame(&mut writer, &line)
                .await
                .is_err()
            {
                break;
            }
        }
    });

    let mut reader = BufReader::new(reader);
    let mut read_error: Option<LoomError> = None;
    let mut request_tasks = tokio::task::JoinSet::new();
    loop {
        while request_tasks.try_join_next().is_some() {}
        match loom_protocol::read_frame(&mut reader, max_frame_bytes).await {
            Ok(None) => break,
            Ok(Some(frame)) => {
                let line = match std::str::from_utf8(&frame) {
                    Ok(line) => line,
                    Err(_) => {
                        state
                            .send_error(
                                RequestId::Null,
                                RpcError::parse_error("frame is not valid UTF-8"),
                            )
                            .await;
                        continue;
                    }
                };
                match loom_protocol::parse_incoming(line) {
                    Incoming::Request(request) => {
                        // Handshake requests (and anything before initialize)
                        // run inline so ordering against later requests is
                        // deterministic; everything after is concurrent.
                        if request.method == methods::INITIALIZE || !state.is_initialized() {
                            handle_incoming_request(state.clone(), request).await;
                        } else {
                            let state = state.clone();
                            request_tasks.spawn(async move {
                                handle_incoming_request(state, request).await;
                            });
                        }
                    }
                    Incoming::Notification(_) => {}
                    Incoming::Response(_) => {}
                    Incoming::Invalid { id, error } => {
                        state.send_error(id.unwrap_or(RequestId::Null), error).await;
                    }
                }
            }
            Err(loom_protocol::FrameError::InvalidUtf8) => {
                state
                    .send_error(
                        RequestId::Null,
                        RpcError::parse_error("frame is not valid UTF-8"),
                    )
                    .await;
            }
            Err(loom_protocol::FrameError::TooLarge { limit }) => {
                state
                    .send_error(
                        RequestId::Null,
                        RpcError::invalid_request(format!(
                            "frame exceeds maximum size of {limit} bytes"
                        )),
                    )
                    .await;
                break;
            }
            Err(loom_protocol::FrameError::Io(error)) => {
                read_error = Some(
                    LoomError::new(
                        ErrorKind::Internal,
                        format!("transport read error: {error}"),
                    )
                    .with_phase(ErrorPhase::Transport),
                );
                break;
            }
        }
    }
    // Stop accepting outbound frames before shutdown locks runtime state: a
    // producer blocked on the full queue while holding that lock would
    // otherwise deadlock the cancellation cleanup below.
    state.close_outbound();
    shutdown(&state).await;
    // Wait for in-flight request handlers to observe shutdown, then abort any
    // task still running so no request work outlives the connection.
    if tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while request_tasks.join_next().await.is_some() {}
    })
    .await
    .is_err()
    {
        request_tasks.abort_all();
        while request_tasks.join_next().await.is_some() {}
    }
    drop(state);
    // Give the writer task a bounded window to flush queued frames (e.g. the
    // oversize-frame error) before returning; a stuck writer must not keep
    // running in the background after the connection is gone.
    if tokio::time::timeout(std::time::Duration::from_secs(1), &mut writer_task)
        .await
        .is_err()
    {
        writer_task.abort();
        let _ = writer_task.await;
    }
    match read_error {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

async fn handle_incoming_request(state: Arc<ConnectionState>, request: Request) {
    let id = request.id.clone();
    if request.method == methods::INITIALIZE {
        handlers::dispatch(state, request).await;
        return;
    }
    if !state.is_initialized() {
        state.send_error(id, RpcError::not_initialized()).await;
        return;
    }
    handlers::dispatch(state, request).await;
}

async fn shutdown(state: &Arc<ConnectionState>) {
    // Stop in-flight workspace searches so blocking traversal threads release
    // promptly and cannot outlive the connection.
    {
        let mut searches = state
            .searches
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (_, active) in searches.drain() {
            active.token.cancel();
        }
    }
    let subscribed: Vec<(String, u64)> = state.subscriptions.lock().await.drain().collect();
    let mut runtimes: Vec<Arc<SessionRuntime>> = Vec::new();
    for (session_id, sub_id) in subscribed {
        let remaining = state.ownership.remove_subscriber(&session_id, sub_id);
        if remaining == 0
            && let Some(runtime) = state.ownership.remove(&session_id).await
        {
            runtimes.push(runtime);
        }
    }
    let mut tasks = Vec::new();
    for runtime in &runtimes {
        {
            let mut runtime_state = runtime.shared.state.lock().await;
            runtime_state.follow_ups.clear();
            if let Some(active) = runtime_state.active.as_mut() {
                active.cancel.cancel();
                active.accepting_steer = false;
                if let Some(task) = active.task.take() {
                    tasks.push(task);
                }
            }
            runtime.shared.sync_user_input_pending(&runtime_state);
        }
        if let Some(ui) = &runtime.extension_ui {
            ui.close_session(&runtime.shared.session_id, "connection_closed")
                .await;
        }
        let _ = crate::broker::resolve_all_pending(&runtime.shared, "cancelled").await;
    }
    state.extension_ui.close_all("connection_closed").await;
    // Await (bounded) or abort in-flight turn tasks so no background work
    // outlives the connection and keeps mutating storage after serve returns.
    for mut task in tasks {
        if tokio::time::timeout(std::time::Duration::from_secs(1), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
    let mut background = Vec::new();
    for runtime in runtimes {
        runtime.shared.mark_deleted();
        runtime.shared.close_journal();
        if let Ok(mut tasks) = runtime.background_tasks.lock() {
            background.append(&mut tasks);
        }
    }
    for task in background {
        task.abort();
        let _ = task.await;
    }
}

/// Ensures no single outbound frame exceeds `max_frame_bytes`. Oversized
/// responses degrade to an internal error response, and oversized
/// `session/event` notifications degrade to an error event preserving the
/// envelope sequence so clients do not disconnect or lose cursor continuity.
fn fit_outbound_frame(message: &Outbound, max_frame_bytes: usize) -> Option<String> {
    let line = message.to_json();
    if line.len() <= max_frame_bytes {
        return Some(line);
    }
    let orig_bytes = line.len();
    let fallback = match message {
        Outbound::Response(response) => Outbound::Response(Response::error(
            response.id().clone(),
            RpcError::internal_error(format!(
                "outbound response frame exceeds maximum size of {max_frame_bytes} bytes ({orig_bytes} bytes)"
            )),
        )),
        Outbound::Notification(notification) if notification.method == methods::SESSION_EVENT => {
            let obj = notification.params.as_ref().and_then(Value::as_object)?;
            let mut replacement = serde_json::Map::new();
            for key in [
                "session_id",
                "log_epoch",
                "seq",
                "event_id",
                "timestamp",
                "execution",
                "frame",
            ] {
                if let Some(value) = obj.get(key) {
                    replacement.insert(key.to_string(), value.clone());
                }
            }
            let event = loom_protocol::SessionEvent::Error {
                error: LoomError::new(
                    ErrorKind::Internal,
                    format!(
                        "session event exceeded maximum frame size of {max_frame_bytes} bytes ({orig_bytes} bytes)"
                    ),
                ),
                turn_id: None,
            };
            replacement.insert("event".to_string(), serde_json::to_value(event).ok()?);
            Outbound::Notification(
                Notification::new(methods::SESSION_EVENT).with_params(Value::Object(replacement)),
            )
        }
        Outbound::Notification(_) => return None,
    };
    let line = fallback.to_json();
    (line.len() <= max_frame_bytes).then_some(line)
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_protocol::{DEFAULT_MAX_FRAME_BYTES, read_frame};
    use serde_json::json;
    use tokio::io::BufReader;

    #[tokio::test]
    async fn oversized_outbound_frames_degrade_within_limit_and_read_cleanly() {
        let huge = "x".repeat(DEFAULT_MAX_FRAME_BYTES + 1024);

        let oversized_response = Outbound::Response(Response::success(
            RequestId::Number(7),
            json!({ "payload": huge }),
        ));
        let response_line = fit_outbound_frame(&oversized_response, DEFAULT_MAX_FRAME_BYTES)
            .expect("error fallback response fits");
        assert!(response_line.len() <= DEFAULT_MAX_FRAME_BYTES);
        let wire = format!("{response_line}\n");
        let mut reader = BufReader::new(wire.as_bytes());
        let frame = read_frame(&mut reader, DEFAULT_MAX_FRAME_BYTES)
            .await
            .expect("read_frame succeeds")
            .expect("frame present");
        let parsed: Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(parsed["id"], 7);
        assert!(parsed.get("error").is_some());

        let oversized_event = Outbound::Notification(
            Notification::new(methods::SESSION_EVENT).with_params(json!({
                "session_id": "s-1",
                "log_epoch": 3,
                "seq": 42,
                "event_id": "ev-42",
                "timestamp": 1234,
                "event": {
                    "type": "custom",
                    "data": { "blob": "y".repeat(DEFAULT_MAX_FRAME_BYTES + 1024) }
                }
            })),
        );
        let event_line = fit_outbound_frame(&oversized_event, DEFAULT_MAX_FRAME_BYTES)
            .expect("error fallback event fits");
        assert!(event_line.len() <= DEFAULT_MAX_FRAME_BYTES);
        let wire = format!("{event_line}\n");
        let mut reader = BufReader::new(wire.as_bytes());
        let frame = read_frame(&mut reader, DEFAULT_MAX_FRAME_BYTES)
            .await
            .expect("read_frame succeeds")
            .expect("frame present");
        let parsed: Value = serde_json::from_slice(&frame).unwrap();
        assert_eq!(parsed["params"]["session_id"], "s-1");
        assert_eq!(parsed["params"]["log_epoch"], 3);
        assert_eq!(parsed["params"]["seq"], 42);
        assert_eq!(parsed["params"]["event_id"], "ev-42");
        assert_eq!(parsed["params"]["event"]["type"], "error");
    }

    #[test]
    fn oversized_non_session_notification_is_dropped_when_above_limit() {
        let oversized = Outbound::Notification(
            Notification::new("custom/huge").with_params(json!({ "blob": "z".repeat(256) })),
        );
        assert!(fit_outbound_frame(&oversized, 64).is_none());
    }
}
