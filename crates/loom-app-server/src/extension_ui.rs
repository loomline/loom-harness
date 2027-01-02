//! Extension custom UI broker: server-initiated bounded UI documents resolved
//! by client requests. The broker keeps its own registry so backends can
//! `show`/`update`/`wait` while holding their own locks, and the
//! `extension/ui/resolve` handler never needs the backend or runtime locks.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_protocol::jsonrpc::Notification;
use loom_protocol::methods;
use loom_protocol::ui::{
    ExtensionUiCloseParams, ExtensionUiResourceMessageParams, ExtensionUiResponse,
    ExtensionUiShowParams, ExtensionUiUpdateParams, UiDocument, validate_ui_document,
    validate_ui_response, validate_ui_response_for_document,
};
use loom_protocol::ui_descriptors::{
    ClientUiCapabilities, REASON_UI_UNSUPPORTED, UiDescriptor, UiRenderDescriptor,
    UiResourceDeclaration, UiResourceMessage, parse_ui_resource_uri,
    validate_ui_resource_declaration, validate_ui_resource_message_for_extension,
    validate_ui_resources,
};
use serde_json::json;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::server::Outbound;

/// Default time a backend wait blocks for a client resolution before the
/// server closes the request and fails the waiter with a timeout error.
pub const DEFAULT_EXTENSION_UI_TIMEOUT: Duration = Duration::from_secs(300);

/// Structured `InvalidRequest` details reason when the connected client did
/// not advertise the `extension_ui` capability during `initialize`.
pub const REASON_EXTENSION_UI_UNSUPPORTED: &str = "extension_ui_unsupported";

/// One UI request raised by an extension through the host backend.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionUiRequest {
    pub session_id: String,
    pub extension: String,
    pub generation: u64,
    pub document: UiDocument,
}

/// Identifier for a pending extension UI request, returned by
/// [`ExtensionUiBroker::show`] and passed to update/close/wait.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionUiHandle {
    pub request_id: String,
    pub session_id: String,
    pub extension: String,
    pub generation: u64,
}

/// Host-facing broker installed on a [`crate::SessionBackend`].
///
/// `show` validates the document and emits `extension/ui/show` before returning
/// the handle; `wait` blocks until the client resolves or the request is
/// closed/times out. None of these methods take the backend or runtime state
/// lock, so a backend can drive a UI request from `run_command` or `run_turn`
/// while the connection resolves it concurrently.
#[async_trait]
pub trait ExtensionUiBroker: Send + Sync {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError>;
    async fn update(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError>;
    async fn close(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError>;
    async fn wait(&self, handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError>;
    async fn close_session(&self, _session_id: &str, _reason: &str) {}

    /// Declares or replaces a sandboxed `ui://` resource. Hosts without the
    /// optional rich resource surface fail closed by default.
    async fn declare_ui_resource(
        &self,
        _declaration: UiResourceDeclaration,
    ) -> Result<(), LoomError> {
        Err(ui_resource_unsupported())
    }

    /// Withdraws a declared resource by URI.
    async fn withdraw_ui_resource(&self, _uri: &str) -> Result<(), LoomError> {
        Err(ui_resource_unsupported())
    }

    /// Sends an extension-originated `ui://` resource message to clients
    /// advertising `ui_resources` support.
    async fn send_ui_resource_message(
        &self,
        _extension: &str,
        _uri: &str,
        _message: UiResourceMessage,
    ) -> Result<(), LoomError> {
        Err(ui_resource_unsupported())
    }
}

fn ui_resource_unsupported() -> LoomError {
    invalid_request(
        REASON_UI_UNSUPPORTED,
        "client does not support rich UI resources",
    )
}

/// Filters declarative descriptors to the slots the connected client
/// negotiated. A client without any UI capability receives no descriptors.
pub fn filter_descriptors_for_client(
    capabilities: &ClientUiCapabilities,
    descriptors: Vec<UiDescriptor>,
    render_descriptors: Vec<UiRenderDescriptor>,
) -> (Vec<UiDescriptor>, Vec<UiRenderDescriptor>) {
    if !capabilities.is_enabled() {
        return (Vec::new(), Vec::new());
    }
    let descriptors = descriptors
        .into_iter()
        .filter(|descriptor| capabilities.supports_slot(descriptor.slot))
        .collect();
    let render_descriptors = if capabilities.supports_render() {
        render_descriptors
    } else {
        Vec::new()
    };
    (descriptors, render_descriptors)
}

/// Filters rich resource declarations to clients that negotiated both rich UI
/// documents and UI resources; other clients fall back to plain text.
pub fn filter_resources_for_client(
    capabilities: &ClientUiCapabilities,
    resources: Vec<UiResourceDeclaration>,
) -> Vec<UiResourceDeclaration> {
    if capabilities.supports_resources() {
        resources
    } else {
        Vec::new()
    }
}

struct PendingUi {
    handle: ExtensionUiHandle,
    params: ExtensionUiShowParams,
    sender: oneshot::Sender<Result<ExtensionUiResponse, LoomError>>,
}

struct WaiterEntry {
    handle: ExtensionUiHandle,
    receiver: oneshot::Receiver<Result<ExtensionUiResponse, LoomError>>,
    finished_at: Option<std::time::Instant>,
}

const MAX_FINISHED_WAITERS: usize = 64;

#[derive(Default)]
struct Registry {
    pending: HashMap<String, PendingUi>,
    waiters: HashMap<String, WaiterEntry>,
}

impl Registry {
    fn prune_finished_waiters(&mut self, max_age: Duration) {
        let now = std::time::Instant::now();
        self.waiters.retain(|_, entry| {
            entry
                .finished_at
                .is_none_or(|at| now.saturating_duration_since(at) < max_age)
        });
        let finished_count = self
            .waiters
            .values()
            .filter(|entry| entry.finished_at.is_some())
            .count();
        if finished_count > MAX_FINISHED_WAITERS {
            let mut finished: Vec<(String, std::time::Instant)> = self
                .waiters
                .iter()
                .filter_map(|(id, entry)| entry.finished_at.map(|at| (id.clone(), at)))
                .collect();
            finished.sort_by_key(|(_, at)| *at);
            let remove = finished_count - MAX_FINISHED_WAITERS;
            for (id, _) in finished.into_iter().take(remove) {
                self.waiters.remove(&id);
            }
        }
    }
}

fn invalid_request(reason: &str, message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, message).with_details(json!({ "reason": reason }))
}

fn handles_match(existing: &ExtensionUiHandle, caller: &ExtensionUiHandle) -> bool {
    existing.session_id == caller.session_id
        && existing.extension == caller.extension
        && existing.generation == caller.generation
}

fn close_error(reason: Option<&str>) -> LoomError {
    if reason == Some("timeout") {
        return LoomError::new(ErrorKind::Timeout, "extension UI request timed out")
            .with_details(json!({ "reason": "timeout" }));
    }
    let message = match reason {
        Some(reason) if !reason.is_empty() => format!("extension UI closed: {reason}"),
        _ => "extension UI closed".to_string(),
    };
    LoomError::new(ErrorKind::Cancelled, message)
        .with_details(json!({ "reason": reason.unwrap_or("closed") }))
}

/// Per-connection extension UI state shared by the connection, the
/// `extension/ui/resolve` handler, and every runtime's broker.
pub struct ExtensionUiShared {
    capabilities: RwLock<ClientUiCapabilities>,
    timeout: Duration,
    outbound: mpsc::Sender<Outbound>,
    outbound_close: CancellationToken,
    ownership: Option<Arc<crate::ownership::SessionOwnershipRegistry>>,
    registry: Mutex<Registry>,
    /// Declared `ui://` resources grouped by session id so declarations never
    /// leak across sessions and can be dropped on session close/reload.
    resources: Mutex<BTreeMap<String, BTreeMap<String, UiResourceDeclaration>>>,
    /// Weak handles to live session runtimes for authoritative prompt wait state updates.
    runtimes: Mutex<BTreeMap<String, std::sync::Weak<crate::runtime::RuntimeShared>>>,
}

impl ExtensionUiShared {
    pub fn new(
        outbound: mpsc::Sender<Outbound>,
        outbound_close: CancellationToken,
        timeout: Duration,
    ) -> Self {
        Self {
            capabilities: RwLock::new(ClientUiCapabilities::none()),
            timeout,
            outbound,
            outbound_close,
            ownership: None,
            registry: Mutex::new(Registry::default()),
            resources: Mutex::new(BTreeMap::new()),
            runtimes: Mutex::new(BTreeMap::new()),
        }
    }

    pub fn with_ownership(
        mut self,
        ownership: Arc<crate::ownership::SessionOwnershipRegistry>,
    ) -> Self {
        self.ownership = Some(ownership);
        self
    }

    /// Legacy boolean capability toggle: true advertises every descriptor
    /// slot and render descriptors, false clears all UI capabilities.
    pub fn set_enabled(&self, enabled: bool) {
        self.set_capabilities(if enabled {
            ClientUiCapabilities::all()
        } else {
            ClientUiCapabilities::none()
        });
    }

    pub fn set_capabilities(&self, capabilities: ClientUiCapabilities) {
        *self
            .capabilities
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = capabilities;
    }

    pub fn capabilities(&self) -> ClientUiCapabilities {
        self.capabilities
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn register_runtime(
        &self,
        session_id: impl Into<String>,
        runtime: std::sync::Weak<crate::runtime::RuntimeShared>,
    ) {
        self.runtimes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(session_id.into(), runtime);
    }

    fn prompt_runtime(&self, session_id: &str) -> Option<Arc<crate::runtime::RuntimeShared>> {
        let mut runtimes = self
            .runtimes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let weak = runtimes.get(session_id)?;
        match weak.upgrade() {
            Some(runtime) => Some(runtime),
            None => {
                runtimes.remove(session_id);
                None
            }
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.capabilities().is_enabled()
    }

    /// Declares or replaces a resource for `session_id`.
    pub fn declare_resource(
        &self,
        session_id: &str,
        declaration: UiResourceDeclaration,
    ) -> Result<(), LoomError> {
        validate_ui_resource_declaration(&declaration)?;
        if !self.capabilities().supports_resources() {
            return Err(ui_resource_unsupported());
        }
        if self.outbound_close.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let mut sessions = self
            .resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let entry = sessions.entry(session_id.to_string()).or_default();
        let mut candidate = entry.clone();
        candidate.insert(declaration.uri.clone(), declaration);
        let resources: Vec<UiResourceDeclaration> = candidate.values().cloned().collect();
        validate_ui_resources(&resources)?;
        *entry = candidate;
        Ok(())
    }

    /// Withdraws a resource declared by `session_id`.
    pub fn withdraw_resource(&self, session_id: &str, uri: &str) -> Result<(), LoomError> {
        self.withdraw_resource_changed(session_id, uri).map(|_| ())
    }

    pub(crate) fn withdraw_resource_changed(
        &self,
        session_id: &str,
        uri: &str,
    ) -> Result<bool, LoomError> {
        if !self.capabilities().supports_resources() {
            return Err(ui_resource_unsupported());
        }
        let mut sessions = self
            .resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut removed = false;
        if let Some(entry) = sessions.get_mut(session_id) {
            removed = entry.remove(uri).is_some();
            if entry.is_empty() {
                sessions.remove(session_id);
            }
        }
        Ok(removed)
    }

    /// Currently declared resources for `session_id`, sorted by URI.
    pub fn ui_resources(&self, session_id: &str) -> Vec<UiResourceDeclaration> {
        self.resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .map(|entry| entry.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Drops every declared resource for `session_id`.
    pub fn clear_session_resources(&self, session_id: &str) {
        self.resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
    }

    fn clear_all_resources(&self) {
        self.resources
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    fn lock_registry(&self) -> MutexGuard<'_, Registry> {
        self.registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Returns the active pending extension UI prompts for `session_id`,
    /// sorted deterministically by `request_id`.
    pub fn pending_prompts(&self, session_id: &str) -> Vec<ExtensionUiShowParams> {
        let registry = self.lock_registry();
        let mut prompts: Vec<ExtensionUiShowParams> = registry
            .pending
            .values()
            .filter(|entry| entry.handle.session_id == session_id)
            .map(|entry| entry.params.clone())
            .collect();
        prompts.sort_by(|left, right| left.request_id.cmp(&right.request_id));
        prompts
    }

    async fn emit(&self, session_id: &str, method: &str, params: serde_json::Value) -> bool {
        let notification = Notification::new(method).with_params(params);
        let is_modal_event = matches!(
            method,
            methods::EXTENSION_UI_SHOW | methods::EXTENSION_UI_UPDATE | methods::EXTENSION_UI_CLOSE
        );
        let is_resource_event = method == methods::EXTENSION_UI_RESOURCE_MESSAGE;
        if let Some(ownership) = &self.ownership {
            if ownership.subscriber_count(session_id) > 0 {
                if is_modal_event {
                    ownership
                        .broadcast_filtered(session_id, notification, |caps| {
                            caps.supports_interactive_modal()
                        })
                        .await;
                } else if is_resource_event {
                    ownership
                        .broadcast_filtered(session_id, notification, |caps| {
                            caps.supports_resources()
                        })
                        .await;
                } else {
                    ownership.broadcast(session_id, notification).await;
                }
                return true;
            }
            // Keep already-pending prompts alive while a runtime is detached
            // under `GracePeriod` or `KeepAlive`; reconnecting clients receive
            // the authoritative state via `snapshot.pending_extension_ui`.
            // Reject new `show` and resource events when no subscriber exists.
            if method == methods::EXTENSION_UI_SHOW || is_resource_event {
                return false;
            }
            if self
                .prompt_runtime(session_id)
                .is_some_and(|runtime| !runtime.is_closed())
            {
                return true;
            }
            return false;
        }
        if is_resource_event && !self.capabilities().supports_resources() {
            return false;
        }
        if self.outbound_close.is_cancelled() {
            return false;
        }
        tokio::select! {
            biased;
            _ = self.outbound_close.cancelled() => false,
            result = self.outbound.send(Outbound::Notification(notification)) => result.is_ok(),
        }
    }

    /// Validates and broadcasts an extension-originated `ui://` resource
    /// message solely to subscribers declaring `ui_resources` support.
    pub async fn send_resource_message(
        &self,
        session_id: &str,
        extension: &str,
        uri: &str,
        message: UiResourceMessage,
    ) -> Result<(), LoomError> {
        let (authority, _path) = parse_ui_resource_uri(uri)?;
        if authority != extension {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "extension `{extension}` cannot send message for ui resource owned by `{authority}`"
                ),
            ));
        }
        validate_ui_resource_message_for_extension(extension, &message)?;
        if !self.capabilities().supports_resources() {
            return Err(ui_resource_unsupported());
        }
        let owner = {
            let sessions = self
                .resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            sessions
                .get(session_id)
                .and_then(|entries| entries.get(uri))
                .map(|entry| entry.extension.clone())
        };
        let owner = match owner {
            Some(owner) => owner,
            None => {
                let runtime_owner = if let Some(runtime) = self.prompt_runtime(session_id) {
                    let state = runtime.state.lock().await;
                    state
                        .ui_resources
                        .iter()
                        .find(|entry| entry.uri == uri)
                        .map(|entry| entry.extension.clone())
                } else {
                    None
                };
                runtime_owner.ok_or_else(|| {
                    LoomError::new(
                        ErrorKind::NotFound,
                        format!("ui resource not declared: {uri}"),
                    )
                })?
            }
        };
        if owner != extension {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "extension `{extension}` cannot send message for ui resource owned by `{owner}`"
                ),
            ));
        }
        if self.outbound_close.is_cancelled() {
            return Err(LoomError::cancel());
        }
        let params = ExtensionUiResourceMessageParams {
            session_id: session_id.to_string(),
            uri: uri.to_string(),
            message,
        };
        let value = serde_json::to_value(&params).expect("resource message params serialize");
        if !self
            .emit(session_id, methods::EXTENSION_UI_RESOURCE_MESSAGE, value)
            .await
        {
            return Err(LoomError::cancel());
        }
        Ok(())
    }

    /// Resolves one pending request bound to `session_id`. Returns `false` for
    /// unknown, already resolved, or wrong-session requests without touching
    /// pending state. Invalid response values fail closed with
    /// `InvalidRequest` and leave the request pending.
    pub fn resolve(
        &self,
        session_id: &str,
        request_id: &str,
        response: ExtensionUiResponse,
    ) -> Result<bool, LoomError> {
        validate_ui_response(&response)?;
        let entry = {
            let mut registry = self.lock_registry();
            let Some(existing) = registry
                .pending
                .get(request_id)
                .filter(|entry| entry.handle.session_id == session_id)
            else {
                return Ok(false);
            };
            validate_ui_response_for_document(&existing.params.document, &response)?;
            let entry = registry
                .pending
                .remove(request_id)
                .expect("pending entry checked");
            if let Some(waiter) = registry.waiters.get_mut(request_id) {
                waiter.finished_at = Some(std::time::Instant::now());
            }
            registry.prune_finished_waiters(self.timeout);
            entry
        };
        let _ = entry.sender.send(Ok(response));
        Ok(true)
    }

    async fn close_matching(&self, predicate: impl Fn(&str) -> bool, reason: &str) {
        let (closed, senders) = {
            let mut registry = self.lock_registry();
            let ids: Vec<String> = registry
                .pending
                .keys()
                .filter(|id| predicate(id))
                .cloned()
                .collect();
            let mut closed = Vec::with_capacity(ids.len());
            let mut senders = Vec::with_capacity(ids.len());
            for request_id in ids {
                registry.waiters.remove(&request_id);
                if let Some(entry) = registry.pending.remove(&request_id) {
                    closed.push((entry.handle.session_id, entry.handle.request_id));
                    senders.push(entry.sender);
                }
            }
            (closed, senders)
        };
        for (session_id, request_id) in &closed {
            let params = ExtensionUiCloseParams {
                request_id: request_id.clone(),
                reason: Some(reason.to_string()),
            };
            let value = serde_json::to_value(&params).expect("close params serialize");
            let _ = self
                .emit(session_id, methods::EXTENSION_UI_CLOSE, value)
                .await;
            if let Some(runtime) = self.prompt_runtime(session_id) {
                runtime
                    .close_ui_prompt(&format!("ext_ui:{request_id}"))
                    .await;
            }
        }
        for sender in senders {
            let _ = sender.send(Err(close_error(Some(reason))));
        }
    }

    /// Closes every pending UI request bound to `session_id` and drops its
    /// declared resources (session delete, cancel, unsubscribe, extension
    /// reload). Waiters fail with a cancelled error.
    pub async fn close_session(&self, session_id: &str, reason: &str) {
        self.clear_session_resources(session_id);
        let target = session_id.to_string();
        let session_ids = {
            let mut registry = self.lock_registry();
            registry.waiters.retain(|_, entry| {
                entry.handle.session_id != target || entry.finished_at.is_none()
            });
            registry
                .pending
                .iter()
                .filter(|(_, entry)| entry.handle.session_id == target)
                .map(|(id, _)| id.clone())
                .collect::<Vec<_>>()
        };
        if session_ids.is_empty() {
            return;
        }
        self.close_matching(|id| session_ids.iter().any(|target| target == id), reason)
            .await;
    }

    /// Closes every pending UI request bound to `session_id`, drops its
    /// declared resources, and delivers `extension/ui/close` solely to
    /// `outbound` without broadcasting through the ownership registry.
    pub(crate) async fn close_session_direct(
        &self,
        session_id: &str,
        reason: &str,
        outbound: &mpsc::Sender<Outbound>,
        close: &CancellationToken,
        send_close_notification: bool,
    ) {
        self.clear_session_resources(session_id);
        let (closed, senders) = {
            let mut registry = self.lock_registry();
            registry.waiters.retain(|_, entry| {
                entry.handle.session_id != session_id || entry.finished_at.is_none()
            });
            let ids: Vec<String> = registry
                .pending
                .iter()
                .filter(|(_, entry)| entry.handle.session_id == session_id)
                .map(|(id, _)| id.clone())
                .collect();
            let mut closed = Vec::with_capacity(ids.len());
            let mut senders = Vec::with_capacity(ids.len());
            for request_id in ids {
                registry.waiters.remove(&request_id);
                if let Some(entry) = registry.pending.remove(&request_id) {
                    closed.push(entry.handle.request_id);
                    senders.push(entry.sender);
                }
            }
            (closed, senders)
        };
        for request_id in &closed {
            if send_close_notification && !close.is_cancelled() {
                let value = serde_json::to_value(ExtensionUiCloseParams {
                    request_id: request_id.clone(),
                    reason: Some(reason.to_string()),
                })
                .expect("close params serialize");
                let _ = outbound.try_send(Outbound::Notification(
                    Notification::new(methods::EXTENSION_UI_CLOSE).with_params(value),
                ));
            }
            if let Some(runtime) = self.prompt_runtime(session_id) {
                runtime
                    .close_ui_prompt(&format!("ext_ui:{request_id}"))
                    .await;
            }
        }
        for sender in senders {
            let _ = sender.send(Err(close_error(Some(reason))));
        }
    }

    /// Closes every pending UI request on the connection and drops all
    /// session-scoped resource declarations.
    pub async fn close_all(&self, reason: &str) {
        self.clear_all_resources();
        self.close_matching(|_| true, reason).await;
        self.lock_registry().waiters.clear();
    }

    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        validate_ui_document(&request.document)?;
        let capabilities = self.capabilities();
        if !capabilities.is_enabled() {
            return Err(invalid_request(
                REASON_EXTENSION_UI_UNSUPPORTED,
                "client does not support extension UI",
            ));
        }
        if !capabilities.supports_interactive_modal() {
            return Err(invalid_request(
                REASON_EXTENSION_UI_UNSUPPORTED,
                "client does not support interactive extension UI",
            ));
        }
        if self.outbound_close.is_cancelled() {
            return Err(LoomError::cancel());
        }
        if self
            .ownership
            .as_ref()
            .is_some_and(|ownership| ownership.subscriber_count(&request.session_id) == 0)
        {
            return Err(LoomError::cancel());
        }
        let request_id = Uuid::new_v4().simple().to_string();
        let handle = ExtensionUiHandle {
            request_id: request_id.clone(),
            session_id: request.session_id.clone(),
            extension: request.extension.clone(),
            generation: request.generation,
        };
        let prompt_key = format!("ext_ui:{request_id}");
        let prompt_runtime = self.prompt_runtime(&request.session_id);

        struct ShowCleanupGuard<'a> {
            shared: &'a ExtensionUiShared,
            runtime: Option<Arc<crate::runtime::RuntimeShared>>,
            request_id: String,
            prompt_key: String,
            armed: bool,
        }
        impl Drop for ShowCleanupGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                {
                    let mut registry = self.shared.lock_registry();
                    registry.pending.remove(&self.request_id);
                    registry.waiters.remove(&self.request_id);
                }
                if let Some(runtime) = &self.runtime {
                    runtime.unregister_ui_prompt_sync(&self.prompt_key);
                }
            }
        }
        let mut cleanup_guard = ShowCleanupGuard {
            shared: self,
            runtime: prompt_runtime.clone(),
            request_id: request_id.clone(),
            prompt_key: prompt_key.clone(),
            armed: true,
        };

        // Register the UI prompt BEFORE exposing `request_id` in `registry` so
        // any concurrent `close`, `close_session`, or `resolve` that sees the
        // request is guaranteed to find `ext_ui:<id>` already tracked and can
        // never race ahead of `open_ui_prompt` to leave it leaked.
        if let Some(runtime) = &prompt_runtime
            && !runtime.open_ui_prompt(prompt_key.clone()).await
        {
            cleanup_guard.armed = false;
            return Err(LoomError::cancel());
        }
        let params = ExtensionUiShowParams {
            session_id: request.session_id.clone(),
            request_id: request_id.clone(),
            extension: request.extension,
            generation: request.generation,
            document: request.document,
        };
        let value = serde_json::to_value(&params).expect("show params serialize");
        let (sender, receiver) = oneshot::channel();
        {
            let mut registry = self.lock_registry();
            registry.prune_finished_waiters(self.timeout);
            registry.pending.insert(
                request_id.clone(),
                PendingUi {
                    handle: handle.clone(),
                    params,
                    sender,
                },
            );
            registry.waiters.insert(
                request_id.clone(),
                WaiterEntry {
                    handle: handle.clone(),
                    receiver,
                    finished_at: None,
                },
            );
        }
        if !self
            .emit(&request.session_id, methods::EXTENSION_UI_SHOW, value)
            .await
        {
            {
                let mut registry = self.lock_registry();
                registry.pending.remove(&request_id);
                registry.waiters.remove(&request_id);
            }
            if let Some(runtime) = &prompt_runtime {
                runtime.close_ui_prompt(&prompt_key).await;
            }
            cleanup_guard.armed = false;
            return Err(LoomError::cancel());
        }
        cleanup_guard.armed = false;
        Ok(handle)
    }

    async fn update(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError> {
        validate_ui_document(&document)?;
        {
            let mut registry = self.lock_registry();
            let Some(pending) = registry
                .pending
                .get_mut(&handle.request_id)
                .filter(|entry| handles_match(&entry.handle, handle))
            else {
                return Err(invalid_request(
                    "unknown_extension_ui_request",
                    "extension UI request is not pending",
                ));
            };
            pending.params.document = document.clone();
        }
        let params = ExtensionUiUpdateParams {
            request_id: handle.request_id.clone(),
            document,
        };
        let value = serde_json::to_value(&params).expect("update params serialize");
        if !self
            .emit(&handle.session_id, methods::EXTENSION_UI_UPDATE, value)
            .await
        {
            return Err(LoomError::cancel());
        }
        Ok(())
    }

    async fn close(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError> {
        let sender = {
            let mut registry = self.lock_registry();
            let matches = registry
                .pending
                .get(&handle.request_id)
                .is_some_and(|entry| handles_match(&entry.handle, handle));
            if !matches {
                return Ok(());
            }
            // Keep the receiver buffered so a `wait` that starts after `close`
            // still observes the close error rather than an unknown-request
            // error, while marking it finished so pruning and `close_session`
            // bound memory. A concurrent `wait` already took its receiver out.
            if let Some(waiter) = registry.waiters.get_mut(&handle.request_id) {
                waiter.finished_at = Some(std::time::Instant::now());
            }
            registry.prune_finished_waiters(self.timeout);
            registry
                .pending
                .remove(&handle.request_id)
                .map(|entry| entry.sender)
        };
        let params = ExtensionUiCloseParams {
            request_id: handle.request_id.clone(),
            reason: reason.clone(),
        };
        let value = serde_json::to_value(&params).expect("close params serialize");
        let _ = self
            .emit(&handle.session_id, methods::EXTENSION_UI_CLOSE, value)
            .await;
        if let Some(runtime) = self.prompt_runtime(&handle.session_id) {
            runtime
                .close_ui_prompt(&format!("ext_ui:{}", handle.request_id))
                .await;
        }
        if let Some(sender) = sender {
            let _ = sender.send(Err(close_error(reason.as_deref())));
        }
        Ok(())
    }

    async fn wait(&self, handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        let mut receiver = {
            let mut registry = self.lock_registry();
            match registry.waiters.get(&handle.request_id) {
                None => {
                    return Err(invalid_request(
                        "unknown_extension_ui_request",
                        "extension UI request is not pending or was already awaited",
                    ));
                }
                Some(waiter) if !handles_match(&waiter.handle, handle) => {
                    return Err(invalid_request(
                        "unknown_extension_ui_request",
                        "extension UI request belongs to another session or extension",
                    ));
                }
                Some(_) => {
                    registry
                        .waiters
                        .remove(&handle.request_id)
                        .expect("waiter checked")
                        .receiver
                }
            }
        };
        let timeout = self.timeout;
        tokio::select! {
            biased;
            outcome = &mut receiver => match outcome {
                Ok(result) => result,
                Err(_) => Err(close_error(Some("closed"))),
            },
            _ = tokio::time::sleep(timeout) => {
                let timed_out = {
                    let mut registry = self.lock_registry();
                    let matches = registry
                        .pending
                        .get(&handle.request_id)
                        .is_some_and(|entry| handles_match(&entry.handle, handle));
                    if matches {
                        registry.pending.remove(&handle.request_id).map(|entry| entry.sender)
                    } else {
                        None
                    }
                };
                match timed_out {
                    Some(sender) => {
                        let params = ExtensionUiCloseParams {
                            request_id: handle.request_id.clone(),
                            reason: Some("timeout".to_string()),
                        };
                        let value = serde_json::to_value(&params).expect("close params serialize");
                        let _ = self
                            .emit(&handle.session_id, methods::EXTENSION_UI_CLOSE, value)
                            .await;
                        if let Some(runtime) = self.prompt_runtime(&handle.session_id) {
                            runtime
                                .close_ui_prompt(&format!("ext_ui:{}", handle.request_id))
                                .await;
                        }
                        let _ = sender.send(Err(close_error(Some("timeout"))));
                        Err(close_error(Some("timeout")))
                    }
                    None => {
                        // Resolution won the race with the timeout; the sender
                        // already delivered the response on the channel.
                        match receiver.await {
                            Ok(result) => result,
                            Err(_) => Err(close_error(Some("closed"))),
                        }
                    }
                }
            }
        }
    }
}

/// Concrete broker constructed by the app-server and installed on each
/// backend runtime. Delegates to the connection-wide [`ExtensionUiShared`] and
/// binds resource declarations to its session.
pub struct ProtocolExtensionUiBroker {
    shared: Arc<ExtensionUiShared>,
    session_id: String,
    runtime: Option<Arc<crate::runtime::RuntimeShared>>,
}

impl ProtocolExtensionUiBroker {
    pub fn new(shared: Arc<ExtensionUiShared>, session_id: impl Into<String>) -> Self {
        Self {
            shared,
            session_id: session_id.into(),
            runtime: None,
        }
    }

    pub(crate) fn with_runtime(
        shared: Arc<ExtensionUiShared>,
        session_id: impl Into<String>,
        runtime: Arc<crate::runtime::RuntimeShared>,
    ) -> Self {
        Self {
            shared,
            session_id: session_id.into(),
            runtime: Some(runtime),
        }
    }
}

#[async_trait]
impl ExtensionUiBroker for ProtocolExtensionUiBroker {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        self.shared.show(request).await
    }

    async fn update(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError> {
        self.shared.update(handle, document).await
    }

    async fn close(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError> {
        self.shared.close(handle, reason).await
    }

    async fn wait(&self, handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        self.shared.wait(handle).await
    }

    async fn close_session(&self, session_id: &str, reason: &str) {
        self.shared.close_session(session_id, reason).await;
    }

    async fn declare_ui_resource(
        &self,
        declaration: UiResourceDeclaration,
    ) -> Result<(), LoomError> {
        self.shared
            .declare_resource(&self.session_id, declaration)?;
        if let Some(runtime) = &self.runtime {
            let mut state = runtime.state.lock().await;
            crate::runtime::emit_ui_resources_locked(runtime, &mut state, Some(&self.shared)).await;
        }
        Ok(())
    }

    async fn withdraw_ui_resource(&self, uri: &str) -> Result<(), LoomError> {
        let changed = self
            .shared
            .withdraw_resource_changed(&self.session_id, uri)?;
        if changed && let Some(runtime) = &self.runtime {
            let mut state = runtime.state.lock().await;
            crate::runtime::emit_ui_resources_locked(runtime, &mut state, Some(&self.shared)).await;
        }
        Ok(())
    }

    async fn send_ui_resource_message(
        &self,
        extension: &str,
        uri: &str,
        message: UiResourceMessage,
    ) -> Result<(), LoomError> {
        self.shared
            .send_resource_message(&self.session_id, extension, uri, message)
            .await
    }
}

#[cfg(test)]
#[path = "extension_ui_tests.rs"]
mod tests;
