use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_core::{CancellationToken, InteractionResolution};
use loom_protocol::jsonrpc::{Incoming, Request, RequestId, Response, RpcError};
use loom_protocol::methods;
use loom_protocol::params::{
    ArtifactReadParams, AttachmentAbortParams, AttachmentBeginParams, AttachmentChunkParams,
    AttachmentCommitParams, ClientInfo, CommandListParams, CommandRunParams, ExtensionListParams,
    ExtensionReloadParams, FileSearchCancelParams, FileSearchParams, InitializeParams,
    InitializeResult, InteractionResolveParams, ModelListParams, PromptContent,
    SessionCancelParams, SessionCompactParams, SessionCreateParams, SessionDeleteParams,
    SessionForkParams, SessionHistoryParams, SessionLoadParams, SessionPlanParams,
    SessionPromptParams, SessionSetModelParams, SessionSetNameParams,
    SessionSetPermissionModeParams, SessionSetThinkingParams, SessionSubscribeParams,
    SessionSwitchLeafParams, SessionTreeParams, SessionUnsubscribeParams, StreamingBehavior,
};
use loom_protocol::results::{
    ArtifactReadResult, AttachmentAbortResult, AttachmentBeginResult, AttachmentBeginState,
    AttachmentChunkResult, AttachmentCommitResult, CommandListResult, CommandRunResult,
    ExtensionListResult, ExtensionReloadResult, FileSearchCancelResult, FileSearchResult,
    InteractionResolveResult, ModelListResult, SessionCancelResult, SessionCompactResult,
    SessionDeleteResult, SessionForkResult, SessionHistoryResult, SessionIdResult,
    SessionListResult, SessionLoadResult, SessionPlanResult, SessionPromptResult,
    SessionSetModelResult, SessionSetNameResult, SessionSetPermissionModeResult,
    SessionSetThinkingResult, SessionSubscribeResult, SessionSwitchLeafResult, SessionTreeResult,
    SessionUnsubscribeResult,
};
use loom_protocol::ui::{ExtensionUiAction, ExtensionUiResolveParams, ExtensionUiResolveResult};
use loom_protocol::ui_descriptors::UiCapabilitySlot;
use loom_protocol::{
    DEFAULT_MAX_FRAME_BYTES, FrameError, PROTOCOL_VERSION, parse_frame_bytes, parse_incoming,
    read_frame, write_frame,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncWrite, BufReader};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::cursor::SessionCursor;
use crate::error::ClientError;
use crate::events::{ClientEvent, EventStream};

/// Maximum accepted attachment size, matching the app-server limit.
pub const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
/// Maximum bytes carried by one attachment chunk, matching the app-server.
pub const MAX_ATTACHMENT_CHUNK_BYTES: usize = 512 * 1024;
/// Maximum number of chunks in one attachment upload, matching the app-server.
pub const MAX_ATTACHMENT_CHUNKS: usize = 64;

/// Configuration for a client connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientConfig {
    pub client_info: ClientInfo,
    pub protocol_version: u32,
    pub max_frame_bytes: usize,
    /// Advertises the `extension_ui` initialize capability when true. Off by
    /// default so existing clients keep their handshake unchanged.
    pub extension_ui: bool,
    /// Descriptor/render capability slots advertised when `extension_ui` is
    /// enabled. Defaults to every slot.
    pub ui_slots: Vec<UiCapabilitySlot>,
    /// Advertises the optional rich UI document surface (`rich_ui`).
    pub ui_rich_documents: bool,
    /// Advertises optional `ui://` resource declarations (`ui_resources`).
    pub ui_resources: bool,
}

impl ClientConfig {
    /// Creates a config with the current protocol version and frame limit.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            client_info: ClientInfo {
                name: name.into(),
                version: version.into(),
            },
            protocol_version: PROTOCOL_VERSION,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
            extension_ui: false,
            ui_slots: UiCapabilitySlot::ALL.to_vec(),
            ui_rich_documents: false,
            ui_resources: false,
        }
    }

    /// Enables advertising the `extension_ui` initialize capability.
    pub fn with_extension_ui(mut self, enabled: bool) -> Self {
        self.extension_ui = enabled;
        self
    }

    /// Restricts the advertised descriptor/render capability slots and enables
    /// the `extension_ui` capability.
    pub fn with_ui_slots<I>(mut self, slots: I) -> Self
    where
        I: IntoIterator<Item = UiCapabilitySlot>,
    {
        self.ui_slots = slots.into_iter().collect();
        self.ui_slots.sort();
        self.ui_slots.dedup();
        self.extension_ui = true;
        self
    }

    /// Enables advertising the optional rich UI document capability.
    pub fn with_rich_ui(mut self, enabled: bool) -> Self {
        self.ui_rich_documents = enabled;
        if enabled {
            self.extension_ui = true;
        }
        self
    }

    /// Enables advertising optional `ui://` resource support.
    pub fn with_ui_resources(mut self, enabled: bool) -> Self {
        self.ui_resources = enabled;
        if enabled {
            self.extension_ui = true;
        }
        self
    }

    /// Builds the `initialize` capabilities payload, preserving the legacy
    /// `extension_ui: true` form when every default slot is enabled without
    /// rich flags.
    fn initialize_capabilities(&self) -> Option<Value> {
        if !self.extension_ui {
            return None;
        }
        if self.ui_slots == UiCapabilitySlot::ALL.to_vec()
            && !self.ui_rich_documents
            && !self.ui_resources
        {
            return Some(serde_json::json!({"extension_ui": true}));
        }
        Some(serde_json::json!({
            "extension_ui": {
                "slots": self
                    .ui_slots
                    .iter()
                    .map(|slot| slot.as_str())
                    .collect::<Vec<_>>(),
                "rich_ui": self.ui_rich_documents,
                "ui_resources": self.ui_resources,
            }
        }))
    }
}

struct State {
    next_id: i64,
    pending: HashMap<i64, oneshot::Sender<Result<Value, ClientError>>>,
    writer_tx: Option<mpsc::UnboundedSender<String>>,
    disconnected: bool,
    server_capabilities: Option<loom_protocol::ServerCapabilities>,
}

pub(crate) struct Inner {
    config: ClientConfig,
    state: Mutex<State>,
    shutdown: CancellationToken,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

fn lock_state(mutex: &Mutex<State>) -> MutexGuard<'_, State> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Inner {
    fn is_connected(&self) -> bool {
        !lock_state(&self.state).disconnected
    }

    fn finish_request(&self, id: i64, outcome: Result<Value, ClientError>) {
        let sender = lock_state(&self.state).pending.remove(&id);
        if let Some(sender) = sender {
            let _ = sender.send(outcome);
        }
    }

    fn resolve_response(&self, response: Response) {
        match response {
            Response::Success {
                id: RequestId::Number(id),
                result,
            } => self.finish_request(id, Ok(result)),
            Response::Error {
                id: RequestId::Number(id),
                error,
            } => self.finish_request(id, Err(ClientError::Rpc(error))),
            // Responses for dropped requests or with unknown ids are ignored.
            _ => {}
        }
    }

    fn shutdown(&self, events_tx: &mpsc::UnboundedSender<ClientEvent>, detail: Option<String>) {
        let (pending, writer_tx) = {
            let mut state = lock_state(&self.state);
            if state.disconnected {
                return;
            }
            state.disconnected = true;
            (std::mem::take(&mut state.pending), state.writer_tx.take())
        };
        drop(writer_tx);
        for (_, sender) in pending {
            let _ = sender.send(Err(ClientError::Disconnected));
        }
        let _ = events_tx.send(ClientEvent::Disconnected(detail));
        self.shutdown.cancel();
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let handles: Vec<_> = self
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .drain(..)
            .collect();
        for handle in handles {
            handle.abort();
        }
    }
}

struct PendingGuard {
    inner: Arc<Inner>,
    id: i64,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        lock_state(&self.inner.state).pending.remove(&self.id);
    }
}

/// JSON-RPC client for a loom app-server connection.
///
/// Cloning shares one connection; requests from all clones are multiplexed and
/// resolved by id. Dropping every client and [`EventStream`] handle stops the
/// background reader and writer tasks.
#[derive(Clone)]
pub struct AppClient {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for AppClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppClient")
            .field("connected", &self.is_connected())
            .finish()
    }
}

impl AppClient {
    /// True until the connection is closed or the transport fails.
    pub fn is_connected(&self) -> bool {
        self.inner.is_connected()
    }

    /// Performs the `initialize` handshake with the configured client info and
    /// protocol version. Connecting does not call this automatically.
    pub async fn initialize(&self) -> Result<InitializeResult, ClientError> {
        let capabilities = self.inner.config.initialize_capabilities();
        let params = InitializeParams {
            client_info: self.inner.config.client_info.clone(),
            protocol_version: self.inner.config.protocol_version,
            capabilities,
        };
        let result: InitializeResult = self
            .request_typed(methods::INITIALIZE, Some(&params))
            .await?;
        lock_state(&self.inner.state).server_capabilities = Some(result.capabilities.clone());
        Ok(result)
    }

    /// Negotiated server capabilities cached from the last successful
    /// `initialize`, or `None` before initialization.
    pub fn server_capabilities(&self) -> Option<loom_protocol::ServerCapabilities> {
        lock_state(&self.inner.state).server_capabilities.clone()
    }

    /// Sends an arbitrary request and returns the raw JSON result.
    pub async fn request_raw(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, ClientError> {
        let (id, rx) = {
            let mut state = lock_state(&self.inner.state);
            if state.disconnected {
                return Err(ClientError::Disconnected);
            }
            let Some(writer_tx) = state.writer_tx.clone() else {
                return Err(ClientError::Disconnected);
            };
            let id = state.next_id;
            let next_id = id
                .checked_add(1)
                .ok_or_else(|| ClientError::Protocol("request id overflow".to_string()))?;
            state.next_id = next_id;
            let mut request = Request::new(id, method);
            if let Some(params) = params {
                request = request.with_params(params);
            }
            let line = serde_json::to_string(&request).map_err(|error| {
                ClientError::Protocol(format!("failed to serialize request for {method}: {error}"))
            })?;
            let (tx, rx) = oneshot::channel();
            state.pending.insert(id, tx);
            if writer_tx.send(line).is_err() {
                state.pending.remove(&id);
                return Err(ClientError::Disconnected);
            }
            (id, rx)
        };
        let _guard = PendingGuard {
            inner: self.inner.clone(),
            id,
        };
        rx.await.unwrap_or(Err(ClientError::Disconnected))
    }

    async fn request_typed<P: Serialize + ?Sized, R: DeserializeOwned>(
        &self,
        method: &str,
        params: Option<&P>,
    ) -> Result<R, ClientError> {
        let params_value = match params {
            Some(params) => Some(serde_json::to_value(params).map_err(|error| {
                ClientError::Protocol(format!("failed to serialize params for {method}: {error}"))
            })?),
            None => None,
        };
        let result = self.request_raw(method, params_value).await?;
        serde_json::from_value(result)
            .map_err(|error| ClientError::Protocol(format!("invalid result for {method}: {error}")))
    }

    pub async fn model_list(
        &self,
        session_id: Option<&str>,
    ) -> Result<ModelListResult, ClientError> {
        match session_id {
            Some(session_id) => {
                self.request_typed(
                    methods::MODEL_LIST,
                    Some(&ModelListParams {
                        session_id: Some(session_id.to_string()),
                    }),
                )
                .await
            }
            None => {
                self.request_typed::<ModelListParams, ModelListResult>(methods::MODEL_LIST, None)
                    .await
            }
        }
    }

    pub async fn session_create(
        &self,
        model: Option<String>,
    ) -> Result<SessionIdResult, ClientError> {
        match model {
            Some(model) => {
                self.request_typed(
                    methods::SESSION_CREATE,
                    Some(&SessionCreateParams {
                        model: Some(model),
                        cwd: None,
                    }),
                )
                .await
            }
            None => {
                self.request_typed::<SessionCreateParams, SessionIdResult>(
                    methods::SESSION_CREATE,
                    None,
                )
                .await
            }
        }
    }

    /// Create a session scoped to an explicit workspace directory.
    pub async fn session_create_in_cwd(
        &self,
        model: Option<String>,
        cwd: Option<&str>,
    ) -> Result<SessionIdResult, ClientError> {
        self.request_typed(
            methods::SESSION_CREATE,
            Some(&SessionCreateParams {
                model,
                cwd: cwd.map(str::to_string),
            }),
        )
        .await
    }

    pub async fn session_load(&self, session_id: &str) -> Result<SessionLoadResult, ClientError> {
        self.request_typed(
            methods::SESSION_LOAD,
            Some(&SessionLoadParams {
                session_id: session_id.to_string(),
                cwd: None,
            }),
        )
        .await
    }

    /// Load a session with an optional expected workspace directory.
    pub async fn session_load_in_cwd(
        &self,
        session_id: &str,
        cwd: Option<&str>,
    ) -> Result<SessionLoadResult, ClientError> {
        self.request_typed(
            methods::SESSION_LOAD,
            Some(&SessionLoadParams {
                session_id: session_id.to_string(),
                cwd: cwd.map(str::to_string),
            }),
        )
        .await
    }

    pub async fn session_subscribe(
        &self,
        session_id: &str,
        after: Option<&SessionCursor>,
    ) -> Result<SessionSubscribeResult, ClientError> {
        let params = SessionSubscribeParams {
            session_id: session_id.to_string(),
            after_seq: after.map(|cursor| cursor.seq),
            log_epoch: after.map(|cursor| cursor.log_epoch),
        };
        self.request_typed(methods::SESSION_SUBSCRIBE, Some(&params))
            .await
    }

    pub async fn session_unsubscribe(
        &self,
        session_id: &str,
    ) -> Result<SessionUnsubscribeResult, ClientError> {
        self.request_typed(
            methods::SESSION_UNSUBSCRIBE,
            Some(&SessionUnsubscribeParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn session_resume(
        &self,
        cursor: &SessionCursor,
    ) -> Result<SessionSubscribeResult, ClientError> {
        self.request_typed(methods::SESSION_RESUME, Some(&cursor.resume()))
            .await
    }

    pub async fn session_prompt(
        &self,
        session_id: &str,
        content: Vec<PromptContent>,
        streaming_behavior: StreamingBehavior,
    ) -> Result<SessionPromptResult, ClientError> {
        let params = SessionPromptParams {
            session_id: session_id.to_string(),
            content,
            streaming_behavior,
        };
        self.request_typed(methods::SESSION_PROMPT, Some(&params))
            .await
    }

    pub async fn session_cancel(
        &self,
        session_id: &str,
    ) -> Result<SessionCancelResult, ClientError> {
        self.request_typed(
            methods::SESSION_CANCEL,
            Some(&SessionCancelParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn session_compact(
        &self,
        session_id: &str,
    ) -> Result<SessionCompactResult, ClientError> {
        self.request_typed(
            methods::SESSION_COMPACT,
            Some(&SessionCompactParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn session_list(&self) -> Result<SessionListResult, ClientError> {
        self.request_typed::<(), SessionListResult>(methods::SESSION_LIST, None)
            .await
    }

    pub async fn session_set_model(
        &self,
        session_id: &str,
        model: &str,
    ) -> Result<SessionSetModelResult, ClientError> {
        self.request_typed(
            methods::SESSION_SET_MODEL,
            Some(&SessionSetModelParams {
                session_id: session_id.to_string(),
                model: model.to_string(),
            }),
        )
        .await
    }

    pub async fn session_set_permission_mode(
        &self,
        session_id: &str,
        mode: &str,
    ) -> Result<SessionSetPermissionModeResult, ClientError> {
        self.request_typed(
            methods::SESSION_SET_PERMISSION_MODE,
            Some(&SessionSetPermissionModeParams {
                session_id: session_id.to_string(),
                mode: mode.to_string(),
            }),
        )
        .await
    }

    pub async fn session_set_thinking(
        &self,
        session_id: &str,
        level: &str,
    ) -> Result<SessionSetThinkingResult, ClientError> {
        self.request_typed(
            methods::SESSION_SET_THINKING,
            Some(&SessionSetThinkingParams {
                session_id: session_id.to_string(),
                level: level.to_string(),
            }),
        )
        .await
    }

    pub async fn session_fork(
        &self,
        session_id: &str,
        from_entry_id: Option<&str>,
    ) -> Result<SessionForkResult, ClientError> {
        let params = SessionForkParams {
            session_id: session_id.to_string(),
            from_entry_id: from_entry_id.map(str::to_string),
        };
        self.request_typed(methods::SESSION_FORK, Some(&params))
            .await
    }

    pub async fn session_tree(&self, session_id: &str) -> Result<SessionTreeResult, ClientError> {
        let params = SessionTreeParams {
            session_id: session_id.to_string(),
        };
        self.request_typed(methods::SESSION_TREE, Some(&params))
            .await
    }

    pub async fn session_history(
        &self,
        session_id: &str,
        before_entry_id: Option<&str>,
        limit: Option<u32>,
    ) -> Result<SessionHistoryResult, ClientError> {
        let params = SessionHistoryParams {
            session_id: session_id.to_string(),
            before_entry_id: before_entry_id.map(str::to_string),
            limit,
        };
        self.request_typed(methods::SESSION_HISTORY, Some(&params))
            .await
    }

    pub async fn session_switch_leaf(
        &self,
        session_id: &str,
        entry_id: &str,
        summarize: bool,
    ) -> Result<SessionSwitchLeafResult, ClientError> {
        let params = SessionSwitchLeafParams {
            session_id: session_id.to_string(),
            entry_id: entry_id.to_string(),
            summarize,
        };
        self.request_typed(methods::SESSION_SWITCH_LEAF, Some(&params))
            .await
    }

    pub async fn session_plan(
        &self,
        session_id: &str,
        active: Option<bool>,
    ) -> Result<SessionPlanResult, ClientError> {
        let params = SessionPlanParams {
            session_id: session_id.to_string(),
            active,
        };
        self.request_typed(methods::SESSION_PLAN, Some(&params))
            .await
    }

    pub async fn session_set_name(
        &self,
        session_id: &str,
        name: &str,
    ) -> Result<SessionSetNameResult, ClientError> {
        self.request_typed(
            methods::SESSION_SET_NAME,
            Some(&SessionSetNameParams {
                session_id: session_id.to_string(),
                name: name.to_string(),
            }),
        )
        .await
    }

    pub async fn session_delete(
        &self,
        session_id: &str,
    ) -> Result<SessionDeleteResult, ClientError> {
        self.request_typed(
            methods::SESSION_DELETE,
            Some(&SessionDeleteParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn interaction_resolve(
        &self,
        interaction_id: &str,
        resolution: InteractionResolution,
    ) -> Result<InteractionResolveResult, ClientError> {
        self.request_typed(
            methods::INTERACTION_RESOLVE,
            Some(&InteractionResolveParams {
                interaction_id: interaction_id.to_string(),
                resolution,
            }),
        )
        .await
    }

    pub async fn attachment_begin(
        &self,
        params: AttachmentBeginParams,
    ) -> Result<AttachmentBeginResult, ClientError> {
        self.request_typed(methods::ATTACHMENT_BEGIN, Some(&params))
            .await
    }

    pub async fn attachment_chunk(
        &self,
        params: AttachmentChunkParams,
    ) -> Result<AttachmentChunkResult, ClientError> {
        self.request_typed(methods::ATTACHMENT_CHUNK, Some(&params))
            .await
    }

    pub async fn attachment_commit(
        &self,
        upload_id: &str,
    ) -> Result<AttachmentCommitResult, ClientError> {
        self.request_typed(
            methods::ATTACHMENT_COMMIT,
            Some(&AttachmentCommitParams {
                upload_id: upload_id.to_string(),
            }),
        )
        .await
    }

    pub async fn attachment_abort(
        &self,
        upload_id: &str,
    ) -> Result<AttachmentAbortResult, ClientError> {
        self.request_typed(
            methods::ATTACHMENT_ABORT,
            Some(&AttachmentAbortParams {
                upload_id: upload_id.to_string(),
            }),
        )
        .await
    }

    pub async fn artifact_read(
        &self,
        params: ArtifactReadParams,
    ) -> Result<ArtifactReadResult, ClientError> {
        self.request_typed(methods::ARTIFACT_READ, Some(&params))
            .await
    }

    pub async fn command_list(&self, session_id: &str) -> Result<CommandListResult, ClientError> {
        self.request_typed(
            methods::COMMAND_LIST,
            Some(&CommandListParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn command_run(
        &self,
        session_id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<CommandRunResult, ClientError> {
        self.request_typed(
            methods::COMMAND_RUN,
            Some(&CommandRunParams {
                session_id: session_id.to_string(),
                name: name.to_string(),
                arguments: arguments.to_string(),
            }),
        )
        .await
    }

    pub async fn extension_list(
        &self,
        session_id: &str,
    ) -> Result<ExtensionListResult, ClientError> {
        self.request_typed(
            methods::EXTENSION_LIST,
            Some(&ExtensionListParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    pub async fn extension_reload(
        &self,
        session_id: &str,
    ) -> Result<ExtensionReloadResult, ClientError> {
        self.request_typed(
            methods::EXTENSION_RELOAD,
            Some(&ExtensionReloadParams {
                session_id: session_id.to_string(),
            }),
        )
        .await
    }

    /// Resolves a pending server-initiated extension UI request. Returns
    /// `resolved: false` for unknown, already-resolved, or wrong-session ids.
    pub async fn extension_ui_resolve(
        &self,
        session_id: &str,
        request_id: &str,
        action: ExtensionUiAction,
        values: BTreeMap<String, Value>,
    ) -> Result<ExtensionUiResolveResult, ClientError> {
        let params = ExtensionUiResolveParams {
            session_id: session_id.to_string(),
            request_id: request_id.to_string(),
            action,
            values,
        };
        self.request_typed(methods::EXTENSION_UI_RESOLVE, Some(&params))
            .await
    }

    /// Searches workspace file paths for `query` under `search_id`. The server
    /// returns ranked workspace-relative matches bounded by `limit` (default
    /// 50, maximum 200).
    pub async fn files_search(
        &self,
        search_id: &str,
        query: &str,
        limit: Option<u32>,
    ) -> Result<FileSearchResult, ClientError> {
        let params = FileSearchParams {
            search_id: search_id.to_string(),
            query: query.to_string(),
            limit,
        };
        self.request_typed(methods::FILES_SEARCH, Some(&params))
            .await
    }

    /// Cancels an in-flight `files/search`; returns `cancelled: false` when
    /// the id is unknown or already finished.
    pub async fn files_search_cancel(
        &self,
        search_id: &str,
    ) -> Result<FileSearchCancelResult, ClientError> {
        self.request_typed(
            methods::FILES_SEARCH_CANCEL,
            Some(&FileSearchCancelParams {
                search_id: search_id.to_string(),
            }),
        )
        .await
    }

    /// Uploads an attachment through `attachment/begin`, `attachment/chunk`,
    /// and `attachment/commit`. On a mid-upload error it sends a best-effort
    /// `attachment/abort` before returning the original error.
    pub async fn upload_attachment(
        &self,
        session_id: &str,
        name: &str,
        mime: &str,
        bytes: &[u8],
    ) -> Result<AttachmentCommitResult, ClientError> {
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            return Err(ClientError::Protocol(format!(
                "attachment exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes"
            )));
        }
        let total_chunks = bytes.len().div_ceil(MAX_ATTACHMENT_CHUNK_BYTES).max(1);
        if total_chunks > MAX_ATTACHMENT_CHUNKS {
            return Err(ClientError::Protocol(format!(
                "attachment requires {total_chunks} chunks; maximum is {MAX_ATTACHMENT_CHUNKS}"
            )));
        }
        let begin = self
            .attachment_begin(AttachmentBeginParams {
                upload_id: Uuid::new_v4().simple().to_string(),
                session_id: session_id.to_string(),
                name: name.to_string(),
                mime: mime.to_string(),
                total_bytes: bytes.len(),
                total_chunks,
                sha256: sha256_hex(bytes),
            })
            .await?;
        let upload_id = begin.upload_id;
        if begin.state == AttachmentBeginState::Committed {
            return match begin.attachment_ref {
                Some(attachment_ref) => Ok(AttachmentCommitResult { attachment_ref }),
                None => Err(ClientError::Protocol(
                    "server returned committed upload without attachment ref".to_string(),
                )),
            };
        }
        let first_chunk = begin.next_chunk_index.unwrap_or(0);
        let upload = async {
            for chunk_index in first_chunk..total_chunks {
                let start = (chunk_index * MAX_ATTACHMENT_CHUNK_BYTES).min(bytes.len());
                let end = (start.saturating_add(MAX_ATTACHMENT_CHUNK_BYTES)).min(bytes.len());
                let data_base64 = STANDARD.encode(&bytes[start..end]);
                self.attachment_chunk(AttachmentChunkParams {
                    upload_id: upload_id.clone(),
                    chunk_index,
                    data_base64,
                })
                .await?;
            }
            self.attachment_commit(&upload_id).await
        }
        .await;
        match upload {
            Ok(result) => Ok(result),
            Err(error) => {
                let _ = self.attachment_abort(&upload_id).await;
                Err(error)
            }
        }
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Connects a client to a server over separate read and write halves.
///
/// The handshake is not sent automatically; call [`AppClient::initialize`]
/// after connecting.
pub async fn connect<R, W>(
    reader: R,
    writer: W,
    config: ClientConfig,
) -> Result<(AppClient, EventStream), ClientError>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (writer_tx, writer_rx) = mpsc::unbounded_channel::<String>();
    let (events_tx, events_rx) = mpsc::unbounded_channel::<ClientEvent>();
    let max_frame_bytes = config.max_frame_bytes;
    let inner = Arc::new(Inner {
        config,
        state: Mutex::new(State {
            next_id: 1,
            pending: HashMap::new(),
            writer_tx: Some(writer_tx),
            disconnected: false,
            server_capabilities: None,
        }),
        shutdown: CancellationToken::new(),
        tasks: Mutex::new(Vec::new()),
    });
    let reader_handle = tokio::spawn(reader_task(
        BufReader::new(reader),
        Arc::downgrade(&inner),
        max_frame_bytes,
        events_tx.clone(),
        inner.shutdown.clone(),
    ));
    let writer_handle = tokio::spawn(writer_task(
        writer,
        writer_rx,
        Arc::downgrade(&inner),
        events_tx.clone(),
        inner.shutdown.clone(),
    ));
    drop(events_tx);
    {
        let mut tasks = inner
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.push(reader_handle);
        tasks.push(writer_handle);
    }
    let client = AppClient {
        inner: inner.clone(),
    };
    let stream = EventStream::new(events_rx, inner);
    Ok((client, stream))
}

/// Connects a client over a single bidirectional stream.
pub async fn connect_stream<S>(
    stream: S,
    config: ClientConfig,
) -> Result<(AppClient, EventStream), ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (reader, writer) = tokio::io::split(stream);
    connect(reader, writer, config).await
}

async fn reader_task<R>(
    reader: R,
    inner: Weak<Inner>,
    max_frame_bytes: usize,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    shutdown: CancellationToken,
) where
    R: AsyncRead + Unpin,
{
    let mut reader = BufReader::new(reader);
    loop {
        let frame = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            frame = read_frame(&mut reader, max_frame_bytes) => frame,
        };
        match frame {
            Ok(None) => {
                if let Some(inner) = inner.upgrade() {
                    inner.shutdown(&events_tx, None);
                }
                break;
            }
            Ok(Some(bytes)) => {
                let line = match parse_frame_bytes(&bytes) {
                    Ok(line) => line,
                    Err(error) => {
                        if let Some(inner) = inner.upgrade() {
                            inner.shutdown(&events_tx, Some(format!("invalid frame: {error}")));
                        }
                        break;
                    }
                };
                let Some(inner) = inner.upgrade() else {
                    break;
                };
                match parse_incoming(line) {
                    Incoming::Response(response) => inner.resolve_response(response),
                    Incoming::Notification(notification) => {
                        let method = notification.method;
                        let params = notification.params;
                        let event = match method.as_str() {
                            methods::SESSION_EVENT => parse_notification(
                                methods::SESSION_EVENT,
                                params,
                                ClientEvent::Session,
                            ),
                            methods::EXTENSION_UI_SHOW => parse_notification(
                                methods::EXTENSION_UI_SHOW,
                                params,
                                ClientEvent::ExtensionUiShow,
                            ),
                            methods::EXTENSION_UI_UPDATE => parse_notification(
                                methods::EXTENSION_UI_UPDATE,
                                params,
                                ClientEvent::ExtensionUiUpdate,
                            ),
                            methods::EXTENSION_UI_CLOSE => parse_notification(
                                methods::EXTENSION_UI_CLOSE,
                                params,
                                ClientEvent::ExtensionUiClose,
                            ),
                            _ => ClientEvent::Notification { method, params },
                        };
                        let _ = events_tx.send(event);
                    }
                    Incoming::Invalid { error, .. } => {
                        let _ = events_tx.send(ClientEvent::ProtocolError(error));
                    }
                    Incoming::Request(request) => {
                        let _ =
                            events_tx.send(ClientEvent::ProtocolError(RpcError::invalid_request(
                                format!("server sent unsupported request: {}", request.method),
                            )));
                    }
                }
            }
            Err(FrameError::Io(error)) => {
                if let Some(inner) = inner.upgrade() {
                    inner.shutdown(&events_tx, Some(format!("transport read error: {error}")));
                }
                break;
            }
            Err(FrameError::TooLarge { limit }) => {
                if let Some(inner) = inner.upgrade() {
                    inner.shutdown(
                        &events_tx,
                        Some(format!("frame exceeds maximum size of {limit} bytes")),
                    );
                }
                break;
            }
            Err(FrameError::InvalidUtf8) => {
                if let Some(inner) = inner.upgrade() {
                    inner.shutdown(&events_tx, Some("frame is not valid UTF-8".to_string()));
                }
                break;
            }
        }
    }
}

fn parse_notification<T: DeserializeOwned>(
    method: &str,
    params: Option<Value>,
    wrap: impl FnOnce(T) -> ClientEvent,
) -> ClientEvent {
    match params {
        Some(params) => match serde_json::from_value::<T>(params) {
            Ok(parsed) => wrap(parsed),
            Err(error) => ClientEvent::ProtocolError(RpcError::invalid_params(format!(
                "invalid {method} params: {error}"
            ))),
        },
        None => ClientEvent::ProtocolError(RpcError::invalid_params(format!(
            "{method} notification is missing params"
        ))),
    }
}

async fn writer_task<W>(
    mut writer: W,
    mut rx: mpsc::UnboundedReceiver<String>,
    inner: Weak<Inner>,
    events_tx: mpsc::UnboundedSender<ClientEvent>,
    shutdown: CancellationToken,
) where
    W: AsyncWrite + Unpin,
{
    loop {
        let line = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            line = rx.recv() => match line {
                Some(line) => line,
                None => break,
            },
        };
        if let Err(error) = write_frame(&mut writer, &line).await {
            if let Some(inner) = inner.upgrade() {
                inner.shutdown(&events_tx, Some(format!("transport write error: {error}")));
            }
            break;
        }
    }
}
