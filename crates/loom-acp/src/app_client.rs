//! Backend that bridges ACP to a loom app-server through `loom-app-client`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_client::{
    AppClient, ClientConfig, ClientError, ClientEvent, CursorAdvance, EventStream,
    ExtensionUiAction, ExtensionUiShowParams, ExtensionUiUpdateParams, InteractionResolveParams,
    PromptContent, SessionCursor, SessionEventParams, SessionIdResult, StreamingBehavior,
    error_codes,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::backend::{AcpBackend, AcpEventSink};
use crate::error::AcpError;
use crate::mapper::EventMapper;
use crate::protocol::{AcpPromptBlock, AcpStopReason, RequestPermissionOutcome};

/// Maximum gap recoveries allowed within one prompt before failing closed.
const MAX_EVENT_RECOVERIES: usize = 4;

/// Default app-server client identity advertised during `initialize`.
pub fn default_client_config() -> ClientConfig {
    ClientConfig::new("loom-acp", env!("CARGO_PKG_VERSION"))
}

/// `AcpBackend` implementation over an initialized `AppClient` connection.
pub struct AppClientBackend {
    client: AppClient,
    shared: Arc<RouterShared>,
    router: Mutex<Option<JoinHandle<()>>>,
    workspace_root: Option<String>,
    always_allow: bool,
}

enum PromptEvent {
    Session(Box<SessionEventParams>),
    ChildInteractionPending {
        child_session_id: String,
        interaction: Box<loom_core::PendingInteraction>,
    },
    ExtensionUiShow(ExtensionUiShowParams),
    ExtensionUiUpdate(ExtensionUiUpdateParams),
    ExtensionUiClose,
}

#[derive(Debug, Clone)]
struct InteractionCorrelation {
    session_id: String,
    invocation_id: String,
    operation_id: String,
    attempt: u32,
    argument_digest: String,
    allow_always: bool,
}

struct RouterShared {
    subscriptions: Mutex<HashMap<String, mpsc::UnboundedSender<PromptEvent>>>,
    ui_sessions: Mutex<HashMap<String, String>>,
    interactions: Mutex<HashMap<String, InteractionCorrelation>>,
    cursors: Mutex<HashMap<String, SessionCursor>>,
    sessions: Mutex<HashSet<String>>,
    disconnected: AtomicBool,
}

impl RouterShared {
    fn new() -> Self {
        Self {
            subscriptions: Mutex::new(HashMap::new()),
            ui_sessions: Mutex::new(HashMap::new()),
            interactions: Mutex::new(HashMap::new()),
            cursors: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashSet::new()),
            disconnected: AtomicBool::new(false),
        }
    }

    fn track_session(&self, session_id: &str) {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.to_string());
    }

    fn session_ids(&self) -> Vec<String> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .cloned()
            .collect()
    }

    fn cursor(&self, session_id: &str) -> Option<SessionCursor> {
        self.cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .cloned()
    }

    fn store_cursor(&self, cursor: &SessionCursor) {
        self.cursors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(cursor.session_id.clone(), cursor.clone());
    }

    fn clear_after_shutdown(&self) {
        self.disconnected.store(true, Ordering::SeqCst);
        self.subscriptions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.ui_sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.interactions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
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
        let result = client.initialize().await.map_err(map_client_error)?;
        let workspace_root = result
            .workspace
            .map(|workspace| workspace.root)
            .filter(|root| !root.trim().is_empty());
        let approval_recorder = result.capabilities.approval_recorder;
        Ok(Self::from_parts_with_workspace(
            client,
            events,
            workspace_root,
            approval_recorder,
        ))
    }

    /// Attaches to a client/event stream pair whose app-server connection is
    /// already initialized by the caller.
    pub fn from_parts(client: AppClient, events: EventStream) -> Self {
        Self::from_parts_with_workspace(client, events, None, false)
    }

    fn from_parts_with_workspace(
        client: AppClient,
        events: EventStream,
        workspace_root: Option<String>,
        always_allow: bool,
    ) -> Self {
        let shared = Arc::new(RouterShared::new());
        let router = tokio::spawn(route_events(events, shared.clone(), client.clone()));
        Self {
            client,
            shared,
            router: Mutex::new(Some(router)),
            workspace_root,
            always_allow,
        }
    }

    /// Overrides the `allow_always` permission option. By default the option
    /// follows the server's advertised `approval_recorder` capability; hosts
    /// can still force it on or off through this builder.
    pub fn with_always_allow(mut self, supported: bool) -> Self {
        self.always_allow = supported;
        self
    }

    /// Underlying app-server client, for protocol operations outside the ACP
    /// subset (models, commands, extensions).
    pub fn client(&self) -> &AppClient {
        &self.client
    }

    fn validate_cwd(&self, cwd: &str) -> Result<(), AcpError> {
        if cwd.trim().is_empty() {
            return Err(AcpError::invalid_params("cwd must not be empty"));
        }
        if let Some(root) = &self.workspace_root
            && !paths_match(cwd, root)
        {
            return Err(AcpError::invalid_params(format!(
                "cwd {cwd} does not match app-server workspace {root}"
            )));
        }
        Ok(())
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

fn paths_match(left: &str, right: &str) -> bool {
    let left_path = Path::new(left);
    let right_path = Path::new(right);
    if left_path == right_path {
        return true;
    }
    match (
        std::fs::canonicalize(left_path),
        std::fs::canonicalize(right_path),
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

fn send_to_session(shared: &RouterShared, session_id: &str, event: PromptEvent) -> bool {
    let sender = shared
        .subscriptions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(session_id)
        .cloned();
    match sender {
        Some(sender) => sender.send(event).is_ok(),
        None => false,
    }
}

fn find_parent_subscription(
    shared: &RouterShared,
    parent_session_id: Option<&str>,
) -> Option<mpsc::UnboundedSender<PromptEvent>> {
    let parent_id = parent_session_id?;
    let subscriptions = shared
        .subscriptions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Route only to the interaction's declared parent prompt; falling back to
    // the sole active prompt can surface another session's approval.
    subscriptions.get(parent_id).cloned()
}

/// Settles a pending interaction that no active prompt could receive, such as
/// a child approval whose parent prompt is absent or closed. Removes the
/// correlation (as InteractionResolved does) and denies against the owning
/// session so the broker waiter never blocks indefinitely.
fn deny_unroutable_interaction(
    shared: &RouterShared,
    client: &AppClient,
    interaction: &loom_core::PendingInteraction,
) {
    let correlation = shared
        .interactions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(&interaction.id);
    let Some(correlation) = correlation else {
        return;
    };
    let client = client.clone();
    let params = InteractionResolveParams {
        session_id: correlation.session_id,
        interaction_id: interaction.id.clone(),
        resolution: loom_app_client::InteractionResolution::denied(Some(
            "no active prompt can surface this permission request".to_string(),
        )),
        invocation_id: correlation.invocation_id,
        operation_id: correlation.operation_id,
        attempt: correlation.attempt,
        argument_digest: correlation.argument_digest,
    };
    tokio::spawn(async move {
        let _ = client.interaction_resolve_params(params).await;
    });
}

async fn route_events(mut events: EventStream, shared: Arc<RouterShared>, client: AppClient) {
    while let Some(event) = events.recv().await {
        match event {
            ClientEvent::Session(params) => {
                let session_id = params.session_id.clone();
                let mut child_interaction = None;
                match &params.event {
                    loom_app_client::SessionEvent::InteractionPending { interaction } => {
                        let target_session = interaction
                            .session_id
                            .clone()
                            .unwrap_or_else(|| session_id.clone());
                        if let (
                            Some(invocation_id),
                            Some(operation_id),
                            Some(attempt),
                            Some(argument_digest),
                        ) = (
                            interaction
                                .invocation_id
                                .clone()
                                .filter(|v| !v.trim().is_empty()),
                            interaction
                                .operation_id
                                .clone()
                                .filter(|v| !v.trim().is_empty()),
                            interaction.attempt,
                            interaction
                                .argument_digest
                                .clone()
                                .filter(|v| !v.trim().is_empty()),
                        ) {
                            let is_child = target_session != session_id
                                || interaction
                                    .parent_session_id
                                    .as_deref()
                                    .is_some_and(|parent| !parent.trim().is_empty());
                            shared
                                .interactions
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .insert(
                                    interaction.id.clone(),
                                    InteractionCorrelation {
                                        session_id: target_session.clone(),
                                        invocation_id,
                                        operation_id,
                                        attempt,
                                        argument_digest,
                                        allow_always: !is_child,
                                    },
                                );
                        }
                        child_interaction = Some((target_session, interaction.clone()));
                    }
                    loom_app_client::SessionEvent::InteractionResolved {
                        interaction_id, ..
                    } => {
                        shared
                            .interactions
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(interaction_id);
                    }
                    _ => {}
                }
                if !send_to_session(&shared, &session_id, PromptEvent::Session(Box::new(params)))
                    && let Some((child_session_id, interaction)) = child_interaction
                {
                    let delivered = match find_parent_subscription(
                        &shared,
                        interaction.parent_session_id.as_deref(),
                    ) {
                        Some(parent_sender) => parent_sender
                            .send(PromptEvent::ChildInteractionPending {
                                child_session_id,
                                interaction: Box::new(interaction.clone()),
                            })
                            .is_ok(),
                        None => false,
                    };
                    if !delivered {
                        deny_unroutable_interaction(&shared, &client, &interaction);
                    }
                }
            }
            ClientEvent::ExtensionUiShow(params) => {
                let session_id = params.session_id.clone();
                let request_id = params.request_id.clone();
                shared
                    .ui_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(request_id.clone(), session_id.clone());
                if !send_to_session(&shared, &session_id, PromptEvent::ExtensionUiShow(params)) {
                    // No active prompt can surface the fallback; fail closed by
                    // resolving the extension UI request as cancelled.
                    shared
                        .ui_sessions
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .remove(&request_id);
                    let client = client.clone();
                    tokio::spawn(async move {
                        let _ = client
                            .extension_ui_resolve(
                                &session_id,
                                &request_id,
                                ExtensionUiAction::Cancelled,
                                BTreeMap::new(),
                            )
                            .await;
                    });
                }
            }
            ClientEvent::ExtensionUiUpdate(params) => {
                let session_id = shared
                    .ui_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(&params.request_id)
                    .cloned();
                if let Some(session_id) = session_id {
                    let _ = send_to_session(
                        &shared,
                        &session_id,
                        PromptEvent::ExtensionUiUpdate(params),
                    );
                }
            }
            ClientEvent::ExtensionUiClose(params) => {
                let session_id = shared
                    .ui_sessions
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&params.request_id);
                if let Some(session_id) = session_id {
                    let _ = send_to_session(&shared, &session_id, PromptEvent::ExtensionUiClose);
                }
            }
            ClientEvent::Disconnected(_) => break,
            ClientEvent::ExtensionUiResourceMessage(_)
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
    shared
        .ui_sessions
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
    async fn create_session(&self, cwd: &str) -> Result<String, AcpError> {
        self.validate_cwd(cwd)?;
        let result: SessionIdResult = self
            .client
            .session_create_in_cwd(None, Some(cwd))
            .await
            .map_err(map_client_error)?;
        self.shared.track_session(&result.session_id);
        Ok(result.session_id)
    }

    fn supports_load_session(&self) -> bool {
        true
    }

    async fn load_session(&self, session_id: &str, cwd: Option<&str>) -> Result<(), AcpError> {
        if session_id.trim().is_empty() {
            return Err(AcpError::invalid_params("session_id must not be empty"));
        }
        if let Some(cwd) = cwd {
            self.validate_cwd(cwd)?;
        }
        match self.client.session_load_in_cwd(session_id, cwd).await {
            Ok(result) => {
                self.shared.track_session(session_id);
                self.shared
                    .store_cursor(&SessionCursor::from_snapshot(&result.snapshot));
                Ok(())
            }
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
        self.shared.track_session(session_id);
        let previous_cursor = self.shared.cursor(session_id);
        let subscribed = self
            .client
            .session_subscribe(session_id, previous_cursor.as_ref())
            .await
            .map_err(map_client_error)?;
        // The subscribe snapshot is authoritative for the cursor; any replay
        // notifications it triggers are at or below this sequence and are
        // skipped as duplicates while the new turn starts above it.
        let mut cursor = SessionCursor::from_snapshot(&subscribed.snapshot);
        self.shared.store_cursor(&cursor);
        let prompt = self
            .client
            .session_prompt(session_id, content, StreamingBehavior::FollowUp)
            .await
            .map_err(map_client_error)?;
        let target_turn = prompt.turn_id.clone();
        let mut mapper = EventMapper::new(target_turn.clone(), Some(self.client.clone()))
            .with_always_allow(self.always_allow);
        let mut recoveries = 0usize;
        loop {
            let Some(event) = rx.recv().await else {
                return Err(AcpError::transport(
                    "app-server disconnected while waiting for turn completion",
                ));
            };
            match event {
                PromptEvent::Session(params) => {
                    let params = *params;
                    if params.session_id != session_id {
                        if let loom_app_client::SessionEvent::InteractionPending { interaction } =
                            params.event
                        {
                            let child_id =
                                interaction.session_id.clone().unwrap_or(params.session_id);
                            mapper.map_child_interaction_pending(&child_id, interaction, &events);
                        }
                        continue;
                    }
                    match cursor.advance(&params) {
                        CursorAdvance::Ignored | CursorAdvance::Duplicate => continue,
                        CursorAdvance::Transient => {
                            // Live-only events do not advance the durable
                            // cursor but are still mapped to ACP updates.
                            if let loom_app_client::SessionEvent::InteractionPending { interaction } =
                                &params.event
                                && let Some(target_id) = interaction.session_id.as_deref()
                                && target_id != session_id
                            {
                                mapper.map_child_interaction_pending(
                                    target_id,
                                    interaction.clone(),
                                    &events,
                                );
                                continue;
                            }
                            if let Some(stop) = mapper.map_event(params.event, &events) {
                                return Ok(stop);
                            }
                        }
                        CursorAdvance::Advanced => {
                            self.shared.store_cursor(&cursor);
                            if let loom_app_client::SessionEvent::InteractionPending { interaction } =
                                &params.event
                                && let Some(target_id) = interaction.session_id.as_deref()
                                && target_id != session_id
                            {
                                mapper.map_child_interaction_pending(
                                    target_id,
                                    interaction.clone(),
                                    &events,
                                );
                                continue;
                            }
                            if let Some(stop) = mapper.map_event(params.event, &events) {
                                return Ok(stop);
                            }
                        }
                        CursorAdvance::Gap { expected, got }
                        | CursorAdvance::EpochChanged { expected, got } => {
                            recoveries += 1;
                            if recoveries > MAX_EVENT_RECOVERIES {
                                return Err(AcpError::backend(format!(
                                    "event stream desync at seq {got} (expected {expected}) persisted after recovery"
                                )));
                            }
                            let resumed = self
                                .client
                                .session_resume(&cursor)
                                .await
                                .map_err(map_client_error)?;
                            // The snapshot is authoritative even when the
                            // server also reports replayed events.
                            cursor = SessionCursor::from_snapshot(&resumed.snapshot);
                            self.shared.store_cursor(&cursor);
                            let active_matches =
                                resumed.snapshot.active_turn.as_ref().is_some_and(|active| {
                                    match target_turn.as_deref() {
                                        Some(target) => active.turn_id == target,
                                        None => true,
                                    }
                                });
                            if active_matches {
                                mapper.mark_target_turn_seen();
                                continue;
                            }
                            // The target turn ended while the stream was
                            // resyncing; no terminal event will follow.
                            let saw_last_error = mapper.map_session_last_error(
                                resumed.snapshot.info.last_error.as_ref(),
                                &events,
                            );
                            let stop = mapper.stop_from_snapshot();
                            return Ok(if saw_last_error && stop == AcpStopReason::EndTurn {
                                AcpStopReason::Refusal
                            } else {
                                stop
                            });
                        }
                    }
                }
                PromptEvent::ChildInteractionPending {
                    child_session_id,
                    interaction,
                } => {
                    mapper.map_child_interaction_pending(&child_session_id, *interaction, &events);
                }
                PromptEvent::ExtensionUiShow(params) => {
                    mapper.map_extension_ui(&params.extension, &params.document, &events);
                    // ACP has no interactive extension UI; cancel the request
                    // so the extension waiter does not block the turn.
                    let client = self.client.clone();
                    let session_id = session_id.to_string();
                    let request_id = params.request_id;
                    tokio::spawn(async move {
                        let _ = client
                            .extension_ui_resolve(
                                &session_id,
                                &request_id,
                                ExtensionUiAction::Cancelled,
                                BTreeMap::new(),
                            )
                            .await;
                    });
                }
                PromptEvent::ExtensionUiUpdate(params) => {
                    mapper.map_extension_ui("", &params.document, &events);
                }
                PromptEvent::ExtensionUiClose => {}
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

    fn supports_always_allow(&self) -> bool {
        self.always_allow
    }

    async fn resolve_permission(
        &self,
        interaction_id: &str,
        outcome: RequestPermissionOutcome,
    ) -> Result<(), AcpError> {
        let (resolution, is_allow_always) = match outcome {
            RequestPermissionOutcome::Selected { option_id } => match option_id.as_str() {
                "allow_once" => (loom_app_client::InteractionResolution::approved(), false),
                "allow_always" => {
                    if !self.always_allow {
                        return Err(AcpError::invalid_params(
                            "allow_always is not supported by this backend",
                        ));
                    }
                    (
                        loom_app_client::InteractionResolution::approved_always(),
                        true,
                    )
                }
                "reject_once" => (
                    loom_app_client::InteractionResolution::denied(Some(
                        "rejected by client".to_string(),
                    )),
                    false,
                ),
                "reject_always" => {
                    return Err(AcpError::invalid_params(
                        "reject_always is not supported by this backend",
                    ));
                }
                other => (
                    loom_app_client::InteractionResolution::denied(Some(format!(
                        "unsupported permission option: {other}"
                    ))),
                    false,
                ),
            },
            RequestPermissionOutcome::Cancelled => (
                loom_app_client::InteractionResolution::denied(Some(
                    "permission request cancelled".to_string(),
                )),
                false,
            ),
        };
        let correlation = self
            .shared
            .interactions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(interaction_id)
            .cloned()
            .ok_or_else(|| {
                AcpError::invalid_params(format!(
                    "unknown pending interaction correlation: {interaction_id}"
                ))
            })?;
        if is_allow_always && !correlation.allow_always {
            return Err(AcpError::invalid_params(
                "allow_always is not allowed for child session interactions",
            ));
        }
        self.client
            .interaction_resolve_params(InteractionResolveParams {
                session_id: correlation.session_id,
                interaction_id: interaction_id.to_string(),
                resolution,
                invocation_id: correlation.invocation_id,
                operation_id: correlation.operation_id,
                attempt: correlation.attempt,
                argument_digest: correlation.argument_digest,
            })
            .await
            .map_err(map_client_error)?;
        Ok(())
    }

    async fn shutdown(&self) -> Result<(), AcpError> {
        let session_ids = self.shared.session_ids();
        for session_id in &session_ids {
            let _ = self.client.session_cancel(session_id).await;
        }
        for session_id in &session_ids {
            let _ = self.client.session_unsubscribe(session_id).await;
        }
        self.shared.clear_after_shutdown();
        self.stop_router();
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
