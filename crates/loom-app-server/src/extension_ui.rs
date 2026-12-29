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

#[derive(Default)]
struct Registry {
    pending: HashMap<String, PendingUi>,
    waiters: HashMap<String, oneshot::Receiver<Result<ExtensionUiResponse, LoomError>>>,
}

fn invalid_request(reason: &str, message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, message).with_details(json!({ "reason": reason }))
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
            // Keep pending prompts alive while a runtime is detached under
            // `GracePeriod` or `KeepAlive`; reconnecting clients receive the
            // authoritative state via `snapshot.pending_extension_ui`.
            if !is_resource_event
                && self
                    .prompt_runtime(session_id)
                    .is_some_and(|runtime| !runtime.is_closed())
            {
                return true;
            }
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
        {
            let sessions = self
                .resources
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let entry = sessions
                .get(session_id)
                .and_then(|entries| entries.get(uri))
                .ok_or_else(|| {
                    LoomError::new(
                        ErrorKind::NotFound,
                        format!("ui resource not declared: {uri}"),
                    )
                })?;
            if entry.extension != extension {
                return Err(LoomError::new(
                    ErrorKind::Permission,
                    format!(
                        "extension `{extension}` cannot send message for ui resource owned by `{}`",
                        entry.extension
                    ),
                ));
            }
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
            registry
                .pending
                .remove(request_id)
                .expect("pending entry checked")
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
            let registry = self.lock_registry();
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

    /// Closes every pending UI request on the connection and drops all
    /// session-scoped resource declarations.
    pub async fn close_all(&self, reason: &str) {
        self.clear_all_resources();
        self.close_matching(|_| true, reason).await;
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
            registry.pending.insert(
                request_id.clone(),
                PendingUi {
                    handle: handle.clone(),
                    params,
                    sender,
                },
            );
            registry.waiters.insert(request_id.clone(), receiver);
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
                .filter(|entry| entry.handle.session_id == handle.session_id)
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
                .is_some_and(|entry| entry.handle.session_id == handle.session_id);
            if !matches {
                return Ok(());
            }
            // Keep the receiver buffered so a `wait` that starts after `close`
            // still observes the close error rather than an unknown-request
            // error. A concurrent `wait` already took its receiver out.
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
            let receiver = registry.waiters.remove(&handle.request_id).ok_or_else(|| {
                invalid_request(
                    "unknown_extension_ui_request",
                    "extension UI request is not pending or was already awaited",
                )
            })?;
            if let Some(entry) = registry.pending.get(&handle.request_id)
                && entry.handle.session_id != handle.session_id
            {
                registry.waiters.insert(handle.request_id.clone(), receiver);
                return Err(invalid_request(
                    "unknown_extension_ui_request",
                    "extension UI request belongs to another session",
                ));
            }
            receiver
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
                        .is_some_and(|entry| entry.handle.session_id == handle.session_id);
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
mod tests {
    use super::*;
    use loom_protocol::ui::UiNode;

    fn test_request(session_id: &str) -> ExtensionUiRequest {
        ExtensionUiRequest {
            session_id: session_id.to_string(),
            extension: "ext-test".to_string(),
            generation: 1,
            document: UiDocument {
                title: Some("Prompt".to_string()),
                body: vec![UiNode::Text {
                    text: "Pick".to_string(),
                    link: None,
                }],
                actions: Vec::new(),
            },
        }
    }

    #[tokio::test]
    async fn show_emit_failure_and_concurrent_close_session_leave_no_leaked_prompt_count() {
        let store: Arc<dyn loom_session::SessionStore> = Arc::new(
            loom_session::FileSessionStore::new(tempfile::tempdir().unwrap().path()),
        );
        let session_id = store.create().unwrap().id;
        let (tx, mut rx) = mpsc::channel(8);
        let close = CancellationToken::new();
        let runtime = Arc::new(crate::runtime::RuntimeShared::new(
            session_id.clone(),
            store,
            tx.clone(),
            8,
        ));
        let shared = Arc::new(ExtensionUiShared::new(tx, close, Duration::from_secs(30)));
        shared.set_capabilities(ClientUiCapabilities::all());
        shared.register_runtime(session_id.clone(), Arc::downgrade(&runtime));

        // Drain outbound concurrently while racing `show` and `close_session`.
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
        for _ in 0..50 {
            let s1 = Arc::clone(&shared);
            let s2 = Arc::clone(&shared);
            let sid1 = session_id.clone();
            let sid2 = session_id.clone();
            let (show_res, ()) = tokio::join!(
                s1.show(test_request(&sid1)),
                s2.close_session(&sid2, "cancelled"),
            );
            let _ = show_res;
        }
        shared.close_session(&session_id, "final").await;
        assert_eq!(runtime.pending_ui_prompt_count(), 0);

        // Emit failure (outbound channel closed) also cleans up pending_ui_prompt_ids.
        drop(drain);
        let (dead_tx, dead_rx) = mpsc::channel(1);
        drop(dead_rx);
        let dead_shared = Arc::new(ExtensionUiShared::new(
            dead_tx,
            CancellationToken::new(),
            Duration::from_secs(30),
        ));
        dead_shared.set_capabilities(ClientUiCapabilities::all());
        dead_shared.register_runtime(session_id.clone(), Arc::downgrade(&runtime));
        let err = dead_shared
            .show(test_request(&session_id))
            .await
            .expect_err("closed outbound must fail show");
        assert_eq!(err.kind, ErrorKind::Cancelled);
        assert_eq!(runtime.pending_ui_prompt_count(), 0);
    }

    #[tokio::test]
    async fn show_and_close_session_under_contended_state_lock_leaves_no_leaked_prompt() {
        let store: Arc<dyn loom_session::SessionStore> = Arc::new(
            loom_session::FileSessionStore::new(tempfile::tempdir().unwrap().path()),
        );
        let session_id = store.create().unwrap().id;
        let (tx, mut rx) = mpsc::channel(8);
        let close = CancellationToken::new();
        let runtime = Arc::new(crate::runtime::RuntimeShared::new(
            session_id.clone(),
            store,
            tx.clone(),
            8,
        ));
        let shared = Arc::new(ExtensionUiShared::new(tx, close, Duration::from_secs(30)));
        shared.set_capabilities(ClientUiCapabilities::all());
        shared.register_runtime(session_id.clone(), Arc::downgrade(&runtime));
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

        // Hold `runtime.state` so `show`'s `open_ui_prompt` blocks on the lock.
        // Before the ordering fix, `show` inserted into `registry.pending` first,
        // so `close_session` would remove the request and run `close_ui_prompt`
        // (no-op) before `open_ui_prompt` ran, leaking `ext_ui:<id>` permanently.
        let state_guard = runtime.state.lock().await;
        let show_shared = Arc::clone(&shared);
        let show_sid = session_id.clone();
        let show_task =
            tokio::spawn(async move { show_shared.show(test_request(&show_sid)).await });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        let close_shared = Arc::clone(&shared);
        let close_sid = session_id.clone();
        let close_task =
            tokio::spawn(async move { close_shared.close_session(&close_sid, "cancelled").await });
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(10)).await;

        drop(state_guard);
        let _ = show_task.await.unwrap();
        close_task.await.unwrap();
        shared.close_session(&session_id, "final").await;
        assert_eq!(runtime.pending_ui_prompt_count(), 0);
        drop(drain);
    }

    #[tokio::test]
    async fn cancelling_show_mid_open_ui_prompt_leaves_no_orphaned_prompt() {
        let store: Arc<dyn loom_session::SessionStore> = Arc::new(
            loom_session::FileSessionStore::new(tempfile::tempdir().unwrap().path()),
        );
        let session_id = store.create().unwrap().id;
        // Capacity-1 outbound channel with no reader, pre-filled so
        // `open_ui_prompt` -> `emit_raw_locked` -> `outbound.send().await` suspends.
        let (tx, _rx) = mpsc::channel(1);
        tx.try_send(Outbound::Notification(Notification::new("filler")))
            .unwrap();
        let runtime = Arc::new(crate::runtime::RuntimeShared::new(
            session_id.clone(),
            store,
            tx.clone(),
            8,
        ));
        let shared = Arc::new(ExtensionUiShared::new(
            tx,
            CancellationToken::new(),
            Duration::from_secs(30),
        ));
        shared.set_capabilities(ClientUiCapabilities::all());
        shared.register_runtime(session_id.clone(), Arc::downgrade(&runtime));

        let show_shared = Arc::clone(&shared);
        let show_sid = session_id.clone();
        let show_task =
            tokio::spawn(async move { show_shared.show(test_request(&show_sid)).await });

        // Wait until `open_ui_prompt` has inserted the prompt key and suspended on send.
        tokio::time::timeout(Duration::from_secs(2), async {
            while runtime.pending_ui_prompt_count() == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("show must enter open_ui_prompt and suspend on backpressure");

        show_task.abort();
        let _ = show_task.await;

        assert_eq!(runtime.pending_ui_prompt_count(), 0);
        assert!(shared.lock_registry().pending.is_empty());
    }

    #[tokio::test]
    async fn update_refreshes_pending_prompt_document_for_reconnect_snapshots() {
        let (tx, mut rx) = mpsc::channel(8);
        let shared = Arc::new(ExtensionUiShared::new(
            tx,
            CancellationToken::new(),
            Duration::from_secs(30),
        ));
        shared.set_capabilities(ClientUiCapabilities::all());
        let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });

        let handle = shared
            .show(test_request("session-1"))
            .await
            .expect("show succeeds");
        let updated_doc = UiDocument {
            title: Some("Updated Prompt".to_string()),
            body: vec![UiNode::Text {
                text: "New content".to_string(),
                link: None,
            }],
            actions: Vec::new(),
        };
        shared
            .update(&handle, updated_doc.clone())
            .await
            .expect("update succeeds");

        let pending = shared.pending_prompts("session-1");
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].request_id, handle.request_id);
        assert_eq!(pending[0].document, updated_doc);
        drop(drain);
    }
}
