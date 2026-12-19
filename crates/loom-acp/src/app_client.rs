//! Backend that bridges ACP to a loom app-server through `loom-app-client`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_client::{
    AppClient, ClientConfig, ClientError, ClientEvent, EventStream, PromptContent,
    StreamingBehavior, error_codes,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::backend::{AcpBackend, AcpEventSink};
use crate::error::AcpError;
use crate::mapper::EventMapper;
use crate::protocol::{AcpPromptBlock, AcpStopReason, RequestPermissionOutcome};

/// Default app-server client identity advertised during `initialize`.
pub fn default_client_config() -> ClientConfig {
    ClientConfig::new("loom-acp", env!("CARGO_PKG_VERSION"))
}

/// `AcpBackend` implementation over an initialized `AppClient` connection.
pub struct AppClientBackend {
    client: AppClient,
    shared: Arc<RouterShared>,
    router: Mutex<Option<JoinHandle<()>>>,
}

struct RouterShared {
    subscriptions:
        Mutex<HashMap<String, mpsc::UnboundedSender<loom_app_client::SessionEventParams>>>,
    disconnected: AtomicBool,
}

struct SubscriptionGuard {
    shared: Arc<RouterShared>,
    session_id: String,
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        self.shared
            .subscriptions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&self.session_id);
    }
}

impl AppClientBackend {
    /// Connects over separate read/write halves, initializes the app-server
    /// connection, and starts the event router.
    pub async fn connect<R, W>(reader: R, writer: W) -> Result<Self, AcpError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_with_config(reader, writer, default_client_config()).await
    }

    pub async fn connect_with_config<R, W>(
        reader: R,
        writer: W,
        config: ClientConfig,
    ) -> Result<Self, AcpError>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (client, events) = loom_app_client::connect(reader, writer, config)
            .await
            .map_err(map_client_error)?;
        Self::initialize_and_attach(client, events).await
    }

    /// Connects over one bidirectional stream, initializes the app-server
    /// connection, and starts the event router.
    pub async fn connect_stream<S>(stream: S) -> Result<Self, AcpError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        Self::connect_stream_with_config(stream, default_client_config()).await
    }

    pub async fn connect_stream_with_config<S>(
        stream: S,
        config: ClientConfig,
    ) -> Result<Self, AcpError>
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (client, events) = loom_app_client::connect_stream(stream, config)
            .await
            .map_err(map_client_error)?;
        Self::initialize_and_attach(client, events).await
    }

    async fn initialize_and_attach(
        client: AppClient,
        events: EventStream,
    ) -> Result<Self, AcpError> {
        client.initialize().await.map_err(map_client_error)?;
        Ok(Self::from_parts(client, events))
    }

    /// Attaches to a client/event stream pair whose app-server connection is
    /// already initialized by the caller.
    pub fn from_parts(client: AppClient, events: EventStream) -> Self {
        let shared = Arc::new(RouterShared {
            subscriptions: Mutex::new(HashMap::new()),
            disconnected: AtomicBool::new(false),
        });
        let router = tokio::spawn(route_events(events, shared.clone()));
        Self {
            client,
            shared,
            router: Mutex::new(Some(router)),
        }
    }

    /// Underlying app-server client, for protocol operations outside the ACP
    /// subset (models, commands, extensions).
    pub fn client(&self) -> &AppClient {
        &self.client
    }

    fn stop_router(&self) {
        if let Some(handle) = self
            .router
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            handle.abort();
        }
    }
}

impl Drop for AppClientBackend {
    fn drop(&mut self) {
        self.stop_router();
    }
}

async fn route_events(mut events: EventStream, shared: Arc<RouterShared>) {
    while let Some(event) = events.recv().await {
        match event {
            ClientEvent::Session(params) => {
                let session_id = params.session_id.clone();
                let sender = shared
                    .subscriptions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(&session_id)
                    .cloned();
                if let Some(sender) = sender
                    && sender.send(params).is_err()
                {
                    shared
                        .subscriptions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&session_id);
                }
            }
            ClientEvent::Disconnected(_) => break,
            // Extension UI and unknown notifications have no ACP mapping in
            // this minimal adapter; protocol errors stay on the stream.
            ClientEvent::ExtensionUiShow(_)
            | ClientEvent::ExtensionUiUpdate(_)
            | ClientEvent::ExtensionUiClose(_)
            | ClientEvent::Notification { .. }
            | ClientEvent::ProtocolError(_) => {}
        }
    }
    shared.disconnected.store(true, Ordering::SeqCst);
    shared
        .subscriptions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

fn prompt_content(blocks: Vec<AcpPromptBlock>) -> Result<Vec<PromptContent>, AcpError> {
    let mut content = Vec::with_capacity(blocks.len());
    for block in blocks {
        match block {
            AcpPromptBlock::Text(text) => content.push(PromptContent::Text { text }),
            AcpPromptBlock::ResourceLink {
                uri, name, title, ..
            } => {
                let label = title.or(name).unwrap_or_else(|| uri.clone());
                content.push(PromptContent::Text {
                    text: format!("[{label}]({uri})"),
                });
            }
            AcpPromptBlock::Image { .. } => {
                return Err(AcpError::unsupported(
                    "image prompt content over the app-client backend",
                ));
            }
        }
    }
    if content.is_empty() {
        return Err(AcpError::invalid_params("prompt must not be empty"));
    }
    Ok(content)
}

#[async_trait]
impl AcpBackend for AppClientBackend {
    async fn create_session(&self, _cwd: &str) -> Result<String, AcpError> {
        let result = self
            .client
            .session_create(None)
            .await
            .map_err(map_client_error)?;
        Ok(result.session_id)
    }

    fn supports_load_session(&self) -> bool {
        true
    }

    async fn load_session(&self, session_id: &str, _cwd: Option<&str>) -> Result<(), AcpError> {
        match self.client.session_load(session_id).await {
            Ok(_) => Ok(()),
            Err(error) => {
                if let Some(rpc) = error.as_rpc()
                    && rpc.code == error_codes::SESSION_NOT_FOUND
                {
                    return Err(AcpError::session_not_found(session_id));
                }
                Err(map_client_error(error))
            }
        }
    }

    async fn prompt(
        &self,
        session_id: &str,
        blocks: Vec<AcpPromptBlock>,
        events: AcpEventSink,
    ) -> Result<AcpStopReason, AcpError> {
        if self.shared.disconnected.load(Ordering::SeqCst) {
            return Err(AcpError::transport("app-server connection is closed"));
        }
        let content = prompt_content(blocks)?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        {
            let mut subscriptions = self
                .shared
                .subscriptions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if subscriptions.contains_key(session_id) {
                return Err(AcpError::invalid_state(format!(
                    "a prompt is already active for session {session_id}"
                )));
            }
            subscriptions.insert(session_id.to_string(), tx);
        }
        let _guard = SubscriptionGuard {
            shared: self.shared.clone(),
            session_id: session_id.to_string(),
        };
        let prompt = self
            .client
            .session_prompt(session_id, content, StreamingBehavior::FollowUp)
            .await
            .map_err(map_client_error)?;
        let mut mapper = EventMapper::new(prompt.turn_id, Some(self.client.clone()));
        loop {
            let Some(params) = rx.recv().await else {
                return Err(AcpError::transport(
                    "app-server disconnected while waiting for turn completion",
                ));
            };
            if params.session_id != session_id {
                continue;
            }
            if let Some(stop) = mapper.map_event(params.event, &events) {
                return Ok(stop);
            }
        }
    }

    async fn cancel(&self, session_id: &str) -> Result<(), AcpError> {
        self.client
            .session_cancel(session_id)
            .await
            .map_err(map_client_error)?;
        Ok(())
    }

    fn supports_permissions(&self) -> bool {
        true
    }

    async fn resolve_permission(
        &self,
        interaction_id: &str,
        outcome: RequestPermissionOutcome,
    ) -> Result<(), AcpError> {
        let resolution = match outcome {
            RequestPermissionOutcome::Selected { option_id } => match option_id.as_str() {
                "allow_once" => loom_app_client::InteractionResolution::approved(),
                "allow_always" => loom_app_client::InteractionResolution::approved_always(),
                "reject_once" | "reject_always" => loom_app_client::InteractionResolution::denied(
                    Some("rejected by client".to_string()),
                ),
                other => loom_app_client::InteractionResolution::denied(Some(format!(
                    "unsupported permission option: {other}"
                ))),
            },
            RequestPermissionOutcome::Cancelled => loom_app_client::InteractionResolution::denied(
                Some("permission request cancelled".to_string()),
            ),
        };
        self.client
            .interaction_resolve(interaction_id, resolution)
            .await
            .map_err(map_client_error)?;
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), AcpError> {
        self.stop_router();
        let _ = self.client.is_connected();
        Ok(())
    }
}

/// Maps app-client failures into the adapter taxonomy while preserving
/// session-not-found and parameter errors.
pub(crate) fn map_client_error(error: ClientError) -> AcpError {
    match error {
        ClientError::Rpc(rpc) => match rpc.code {
            error_codes::SESSION_NOT_FOUND => AcpError::SessionNotFound(rpc.message),
            error_codes::INVALID_PARAMS => AcpError::InvalidParams(rpc.message),
            error_codes::NOT_INITIALIZED => {
                AcpError::Unsupported(format!("app-server not initialized: {}", rpc.message))
            }
            error_codes::CANCELLED => AcpError::InvalidState(rpc.message),
            error_codes::UNSUPPORTED_MEDIA => AcpError::Unsupported(rpc.message),
            code => AcpError::Backend(format!("app-server rpc error {code}: {}", rpc.message)),
        },
        ClientError::Transport(message) => AcpError::Transport(message),
        ClientError::Protocol(message) => AcpError::Backend(format!("protocol error: {message}")),
        ClientError::Disconnected => AcpError::Transport("app-server disconnected".to_string()),
    }
}
