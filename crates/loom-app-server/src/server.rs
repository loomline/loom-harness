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

use crate::attachment_processor::{AttachmentProcessor, DefaultAttachmentProcessor};
use crate::attachments::Upload;
use crate::authorizer::ActionAuthorizer;
use crate::backend::{AsyncBackendFactory, BackendCapabilities, BackendFactory, MethodGate};
use crate::board::{ArtifactListProvider, BoardProvider};
use crate::extension_ui::{DEFAULT_EXTENSION_UI_TIMEOUT, ExtensionUiShared};
use crate::handlers::{self, MethodHandler, MethodOutcome};
use crate::ownership::SessionOwnershipRegistry;
pub use crate::ownership_timers::{DEFAULT_IDLE_RUNTIME_TTL, SessionDetachPolicy};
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
    /// Injectable validation/normalization hook called during `attachment/commit`.
    pub attachment_processor: Arc<dyn AttachmentProcessor>,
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
    /// Optional policy gate invoked before executing non-tool privileged
    /// commands (`command/run`) or custom extension RPCs (`ext/*`). Defaults
    /// to `None` (disabled / pass-through).
    pub action_authorizer: Option<Arc<dyn ActionAuthorizer>>,
    /// Policy governing runtime lifetime when the last subscriber disconnects.
    pub detach_policy: SessionDetachPolicy,
    /// Optional idle TTL for runtimes cold-loaded via `load_or_get` with zero
    /// subscribers (for example `task/list`, `model/list`, or `ext/*`).
    pub idle_runtime_ttl: Option<Duration>,
}

impl ServerConfig {
    pub fn new(blob_store: Arc<dyn BlobStore>) -> Self {
        Self {
            blob_store,
            attachment_processor: Arc::new(DefaultAttachmentProcessor::new()),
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
            action_authorizer: None,
            detach_policy: SessionDetachPolicy::default(),
            idle_runtime_ttl: Some(DEFAULT_IDLE_RUNTIME_TTL),
        }
    }

    /// Sets the policy governing runtime lifetime when its last subscriber disconnects.
    pub fn with_detach_policy(mut self, policy: SessionDetachPolicy) -> Self {
        self.detach_policy = policy;
        self
    }

    /// Sets the idle reclamation TTL for cold-loaded unsubscribed runtimes.
    pub fn with_idle_runtime_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.idle_runtime_ttl = ttl;
        self
    }

    /// Installs a custom [`AttachmentProcessor`] invoked during `attachment/commit`.
    pub fn with_attachment_processor(mut self, processor: Arc<dyn AttachmentProcessor>) -> Self {
        self.attachment_processor = processor;
        self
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

    /// Installs an [`ActionAuthorizer`] gating `command/run` and custom
    /// extension RPC (`ext/*`) dispatch.
    pub fn with_action_authorizer(mut self, authorizer: Arc<dyn ActionAuthorizer>) -> Self {
        self.action_authorizer = Some(authorizer);
        self
    }

    /// Disables non-tool privileged action authorization (pass-through).
    pub fn without_action_authorizer(mut self) -> Self {
        self.action_authorizer = None;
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
    pub async_factory: Option<AsyncBackendFactory>,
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
            async_factory: None,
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

    /// Constructs connection state backed by an [`AsyncBackendFactory`].
    pub fn new_async(
        config: ServerConfig,
        factory: AsyncBackendFactory,
        outbound: mpsc::Sender<Outbound>,
    ) -> Self {
        let placeholder: BackendFactory = Arc::new(|_| {
            Err(LoomError::new(
                loom_core::ErrorKind::Internal,
                "sync backend factory called on async ConnectionState",
            ))
        });
        Self::new(config, placeholder, outbound).with_async_factory(factory)
    }

    /// Installs an [`AsyncBackendFactory`] used by [`Self::create_backend`].
    pub fn with_async_factory(mut self, factory: AsyncBackendFactory) -> Self {
        self.async_factory = Some(factory);
        self
    }

    /// Creates or resumes a backend using [`Self::async_factory`] when set, or
    /// the synchronous [`Self::factory`] otherwise.
    pub async fn create_backend(
        &self,
        request: crate::backend::BackendRequest,
    ) -> Result<Box<dyn crate::backend::SessionBackend>, LoomError> {
        if let Some(factory) = &self.async_factory {
            (factory)(request).await
        } else {
            (self.factory)(request)
        }
    }

    /// Ensures this connection has exactly one live subscriber registered for
    /// `session_id` in the server-level ownership registry and updates the
    /// runtime's effective extension UI capabilities.
    pub async fn ensure_subscribed(&self, session_id: &str) {
        if self.register_subscriber(session_id).await {
            self.ownership
                .sync_runtime_ui_capabilities(session_id)
                .await;
        }
    }

    /// Same as [`Self::ensure_subscribed`], but updates `runtime`'s UI
    /// capabilities directly without acquiring the `ownership.owners` lock.
    /// Returns `false` without subscribing when the runtime wrapper has
    /// already been detached or unsubscribed.
    /// Callers holding `runtime.shared.state` must use this to preserve the
    /// `owners -> state` lock ordering.
    pub async fn ensure_subscribed_for_runtime(&self, runtime: &SessionRuntime) -> bool {
        if runtime.is_detached() || runtime.shared.is_unsubscribed() {
            return false;
        }
        let session_id = runtime.shared.session_id.as_str();
        if self.register_subscriber(session_id).await {
            self.ownership
                .sync_runtime_ui_capabilities_for(session_id, runtime);
        }
        true
    }

    async fn register_subscriber(&self, session_id: &str) -> bool {
        let mut subs = self.subscriptions.lock().await;
        if let Some(&existing_id) = subs.get(session_id)
            && self.ownership.has_subscriber(session_id, existing_id)
        {
            return false;
        }
        let id = self.ownership.add_subscriber_with_ui(
            session_id,
            self.outbound.clone(),
            self.outbound_close.clone(),
            self.extension_ui.capabilities(),
        );
        subs.insert(session_id.to_string(), id);
        true
    }

    /// Detaches this connection's subscriber from `session_id`, refreshes the
    /// runtime's effective extension UI capabilities when others remain, and
    /// returns the number of other subscribers still attached.
    pub async fn detach_subscriber(&self, session_id: &str) -> usize {
        let sub_id = self.subscriptions.lock().await.remove(session_id);
        let remaining = match sub_id {
            Some(id) => self.ownership.remove_subscriber(session_id, id),
            None => self.ownership.subscriber_count(session_id),
        };
        if remaining > 0 {
            self.ownership
                .sync_runtime_ui_capabilities(session_id)
                .await;
        }
        remaining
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
    let outbound_capacity = config.outbound_capacity.max(1);
    let (outbound_tx, outbound_rx) = mpsc::channel::<Outbound>(outbound_capacity);
    let max_frame_bytes = config.max_frame_bytes;
    let state = Arc::new(ConnectionState::new(config, factory, outbound_tx));
    serve_with_state(reader, writer, state, outbound_rx, max_frame_bytes).await
}

/// Asynchronous counterpart to [`serve`] accepting an [`AsyncBackendFactory`].
pub async fn serve_async<R, W>(
    reader: R,
    writer: W,
    config: ServerConfig,
    factory: AsyncBackendFactory,
) -> Result<(), LoomError>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let outbound_capacity = config.outbound_capacity.max(1);
    let (outbound_tx, outbound_rx) = mpsc::channel::<Outbound>(outbound_capacity);
    let max_frame_bytes = config.max_frame_bytes;
    let state = Arc::new(ConnectionState::new_async(config, factory, outbound_tx));
    serve_with_state(reader, writer, state, outbound_rx, max_frame_bytes).await
}

async fn serve_with_state<R, W>(
    reader: R,
    writer: W,
    state: Arc<ConnectionState>,
    mut outbound_rx: mpsc::Receiver<Outbound>,
    max_frame_bytes: usize,
) -> Result<(), LoomError>
where
    R: AsyncRead + Unpin + Send,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut writer = writer;
    let mut writer_task = tokio::spawn(async move {
        while let Some(message) = outbound_rx.recv().await {
            let Some(line) = fit_outbound_frame(&message, max_frame_bytes) else {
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
        if remaining == 0 {
            match state.config.detach_policy {
                SessionDetachPolicy::Immediate => {
                    if let Some(runtime) = state.ownership.remove(&session_id).await {
                        runtimes.push(runtime);
                    }
                }
                SessionDetachPolicy::GracePeriod(duration) => {
                    state
                        .ownership
                        .schedule_grace_teardown(&session_id, duration);
                }
                SessionDetachPolicy::KeepAlive => {}
            }
        } else {
            state
                .ownership
                .sync_runtime_ui_capabilities(&session_id)
                .await;
        }
    }
    state.extension_ui.close_all("connection_closed").await;
    crate::ownership_timers::teardown_runtimes(runtimes).await;
}

fn truncate_utf8_prefix(text: &str, max_bytes: usize) -> &str {
    let mut end = max_bytes.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// Ensures no single outbound frame exceeds `max_frame_bytes`. Oversized
/// responses degrade to an internal error response, and oversized
/// `session/event` notifications degrade to an error event preserving the
/// envelope sequence (stripping optional metadata and truncating `event_id` and
/// `message` if needed) so clients do not disconnect or lose cursor continuity.
fn fit_outbound_frame(message: &Outbound, max_frame_bytes: usize) -> Option<String> {
    let line = message.to_json();
    if line.len() <= max_frame_bytes {
        return Some(line);
    }
    let orig_bytes = line.len();
    match message {
        Outbound::Response(response) => {
            let messages = [
                format!(
                    "outbound response frame exceeds maximum size of {max_frame_bytes} bytes ({orig_bytes} bytes)"
                ),
                "outbound response exceeded frame limit".to_string(),
                String::new(),
            ];
            for msg in messages {
                let candidate = Outbound::Response(Response::error(
                    response.id().clone(),
                    RpcError::internal_error(msg),
                ))
                .to_json();
                if candidate.len() <= max_frame_bytes {
                    return Some(candidate);
                }
            }
            None
        }
        Outbound::Notification(notification) if notification.method == methods::SESSION_EVENT => {
            let obj = notification.params.as_ref().and_then(Value::as_object)?;
            let build_event_line =
                |include_optional: bool, event_id: Option<&Value>, msg: &str| -> Option<String> {
                    let mut replacement = serde_json::Map::new();
                    for key in ["session_id", "log_epoch", "seq", "timestamp"] {
                        if let Some(value) = obj.get(key) {
                            replacement.insert(key.to_string(), value.clone());
                        }
                    }
                    if let Some(value) = event_id {
                        replacement.insert("event_id".to_string(), value.clone());
                    }
                    if include_optional {
                        for key in ["execution", "frame"] {
                            if let Some(value) = obj.get(key) {
                                replacement.insert(key.to_string(), value.clone());
                            }
                        }
                    }
                    let event = loom_protocol::SessionEvent::Error {
                        error: LoomError::new(ErrorKind::Internal, msg),
                        turn_id: None,
                    };
                    replacement.insert("event".to_string(), serde_json::to_value(event).ok()?);
                    let line = Outbound::Notification(
                        Notification::new(methods::SESSION_EVENT)
                            .with_params(Value::Object(replacement)),
                    )
                    .to_json();
                    (line.len() <= max_frame_bytes).then_some(line)
                };
            let full_msg = format!(
                "session event exceeded maximum frame size of {max_frame_bytes} bytes ({orig_bytes} bytes)"
            );
            let orig_event_id = obj.get("event_id");
            if let Some(line) = build_event_line(true, orig_event_id, &full_msg) {
                return Some(line);
            }
            for msg in [full_msg.as_str(), "event exceeded frame limit", ""] {
                if let Some(line) = build_event_line(false, orig_event_id, msg) {
                    return Some(line);
                }
            }
            let event_id_str = orig_event_id.and_then(Value::as_str).unwrap_or("");
            for max_id in [64usize, 32, 16, 0] {
                let truncated =
                    Value::String(truncate_utf8_prefix(event_id_str, max_id).to_string());
                for msg in ["event exceeded frame limit", ""] {
                    if let Some(line) = build_event_line(false, Some(&truncated), msg) {
                        return Some(line);
                    }
                }
            }
            None
        }
        Outbound::Notification(_) => None,
    }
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

    #[tokio::test]
    async fn fit_outbound_frame_strips_metadata_and_truncates_event_id_to_preserve_durable_seq() {
        let limit = 512usize;
        let oversized = Outbound::Notification(
            Notification::new(methods::SESSION_EVENT).with_params(json!({
                "session_id": "s-1",
                "log_epoch": 7,
                "seq": 99,
                "event_id": "e".repeat(2048),
                "timestamp": 1234,
                "execution": { "session_id": "s-1", "agent_id": "a", "invocation_id": "i".repeat(2048) },
                "frame": { "kind": "step", "index": 1, "extra": "f".repeat(2048) },
                "event": { "type": "custom", "data": { "blob": "x".repeat(2048) } }
            })),
        );
        let line = fit_outbound_frame(&oversized, limit)
            .expect("durable seq error fallback must not be dropped");
        assert!(
            line.len() <= limit,
            "fallback frame {} exceeded limit {limit}: {line}",
            line.len()
        );
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["params"]["session_id"], "s-1");
        assert_eq!(parsed["params"]["log_epoch"], 7);
        assert_eq!(parsed["params"]["seq"], 99);
        assert!(parsed["params"].get("execution").is_none());
        assert!(parsed["params"].get("frame").is_none());
        assert_eq!(parsed["params"]["event"]["type"], "error");
    }

    #[tokio::test]
    async fn configured_max_frame_bytes_below_default_limits_outbound_frames() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

        let dir = tempfile::tempdir().unwrap();
        let blob_store = Arc::new(loom_artifacts::FileBlobStore::for_dir(
            dir.path().join("blobs"),
        ));
        let limit = 4096usize;
        let mut config =
            ServerConfig::new(blob_store).with_method("custom/huge_reply", |_state, _req| async {
                Ok(MethodOutcome::Result(json!({
                    "payload": "x".repeat(16 * 1024)
                })))
            });
        config.max_frame_bytes = limit;
        let factory: crate::backend::BackendFactory =
            Arc::new(|_req| Err(LoomError::new(ErrorKind::Internal, "unused")));

        let (client_io, server_io) = tokio::io::duplex(64 * 1024);
        let (sr, sw) = tokio::io::split(server_io);
        let server = tokio::spawn(serve(sr, sw, config, factory));
        let (read, mut write) = tokio::io::split(client_io);
        let mut reader = BufReader::new(read);

        let init = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": methods::INITIALIZE,
            "params": { "client_info": { "name": "test", "version": "0.1.0" } }
        });
        write
            .write_all(format!("{init}\n").as_bytes())
            .await
            .unwrap();
        write.flush().await.unwrap();
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        assert!(line.len() <= limit);

        let huge_call = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "custom/huge_reply",
            "params": {}
        });
        write
            .write_all(format!("{huge_call}\n").as_bytes())
            .await
            .unwrap();
        write.flush().await.unwrap();
        line.clear();
        reader.read_line(&mut line).await.unwrap();
        assert!(
            line.len() <= limit,
            "outbound frame {} exceeded configured max_frame_bytes {limit}",
            line.len()
        );
        let parsed: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["id"], 2);
        assert!(
            parsed.get("error").is_some(),
            "expected degraded error: {parsed}"
        );

        drop(write);
        drop(reader);
        let _ = server.await;
    }
}
