use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

use loom_artifacts::BlobStore;
use loom_core::{CancellationToken, ErrorKind, ErrorPhase, LoomError};
use loom_protocol::jsonrpc::{Incoming, Notification, Request, RequestId, Response, RpcError};
use loom_protocol::methods;
use loom_protocol::results::ModelSummary;
use loom_session::SessionStore;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::mpsc;

use crate::attachments::Upload;
use crate::backend::BackendFactory;
use crate::extension_ui::{DEFAULT_EXTENSION_UI_TIMEOUT, ExtensionUiShared};
use crate::handlers;
use crate::runtime::SessionRuntime;

/// Source of model summaries for `model/list` when no session runtime is
/// selected.
pub type ModelListSource = Arc<dyn Fn() -> Vec<ModelSummary> + Send + Sync>;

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
        }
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
    pub sessions: tokio::sync::Mutex<HashMap<String, Arc<SessionRuntime>>>,
    /// Session ids whose `session/delete` is in flight; reloads reject them
    /// until storage removal finishes.
    pub deleting_sessions: tokio::sync::Mutex<HashSet<String>>,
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
    /// Per-child forwarded-event sequence watermarks shared by all runtimes on
    /// this connection.
    pub(crate) child_event_seqs: Arc<std::sync::Mutex<HashMap<String, u64>>>,
    /// Serializes child-event persistence/forwarding with `session/history`
    /// snapshots so messages and forwarded-event cursors are observed together.
    pub(crate) child_event_sync: Arc<std::sync::Mutex<()>>,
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
        let extension_ui = Arc::new(ExtensionUiShared::new(
            outbound.clone(),
            outbound_close.clone(),
            config.extension_ui_timeout,
        ));
        Self {
            config,
            factory,
            outbound,
            sessions: tokio::sync::Mutex::new(HashMap::new()),
            deleting_sessions: tokio::sync::Mutex::new(HashSet::new()),
            uploads: tokio::sync::Mutex::new(HashMap::new()),
            searches: std::sync::Mutex::new(HashMap::new()),
            next_search_id: AtomicU64::new(0),
            extension_ui,
            child_event_seqs: Arc::new(std::sync::Mutex::new(HashMap::new())),
            child_event_sync: Arc::new(std::sync::Mutex::new(())),
            initialized: AtomicBool::new(false),
            outbound_close,
        }
    }

    pub fn is_initialized(&self) -> bool {
        self.initialized.load(Ordering::SeqCst)
    }

    pub fn mark_initialized(&self) {
        self.initialized.store(true, Ordering::SeqCst);
    }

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
    let outbound_capacity = config.outbound_capacity.max(1);
    let (outbound_tx, mut outbound_rx) = mpsc::channel::<Outbound>(outbound_capacity);
    let state = Arc::new(ConnectionState::new(config, factory, outbound_tx));
    let mut writer = writer;
    let mut writer_task = tokio::spawn(async move {
        while let Some(message) = outbound_rx.recv().await {
            let line = message.to_json();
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
    loop {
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
                            tokio::spawn(async move {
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
        match handlers::initialize(&state, &request).await {
            Ok(result) => state.send_result(id, result).await,
            Err(error) => state.send_error(id, error).await,
        }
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
    let runtimes: Vec<Arc<SessionRuntime>> =
        state.sessions.lock().await.values().cloned().collect();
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
    for runtime in runtimes {
        runtime.shared.mark_deleted();
        runtime.shared.close_journal();
    }
}
