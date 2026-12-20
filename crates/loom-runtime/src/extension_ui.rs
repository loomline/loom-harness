//! Session-side bridge from extension UI calls to the app-server host broker.
//!
//! Extension contexts load during session construction, before a host or
//! app-server installs its protocol broker. The adapter is always attached to
//! extension loading and reads a shared broker slot at call time, so a broker
//! installed after session creation is visible immediately; sessions without a
//! broker fail closed instead of hanging.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ExtensionUiBroker as HostExtensionUiBroker, ExtensionUiHandle as HostHandle,
    ExtensionUiRequest as HostRequest,
};
use loom_core::{ErrorKind, LoomError};
use loom_ext::{
    ExtensionUiBroker as ExtExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest,
    ExtensionUiResponse, UiDocument,
};
use loom_protocol::ui::{ExtensionUiResponse as WireResponse, UiDocument as WireDocument};
use loom_protocol::ui_descriptors::UiResourceDeclaration as WireResourceDeclaration;

/// Shared slot holding the host broker for one session. `None` means no UI
/// transport is attached (headless, direct session, or before the app-server
/// installs its broker).
pub type ExtensionUiSlot = Arc<Mutex<Option<Arc<dyn HostExtensionUiBroker>>>>;

/// Creates an empty UI broker slot for a new session.
pub fn extension_ui_slot() -> ExtensionUiSlot {
    Arc::new(Mutex::new(None))
}

/// Adapts the app-server protocol broker to the extension-facing trait for one
/// session. `session_id` is shared with the session because session identity
/// changes while extension contexts stay alive.
pub struct SessionExtensionUiBroker {
    slot: ExtensionUiSlot,
    session_id: Arc<Mutex<String>>,
    /// Session id captured when each request was shown, so a handle opened
    /// before a session switch stays bound to its original session.
    handle_sessions: Mutex<HashMap<String, String>>,
}

impl SessionExtensionUiBroker {
    pub fn new(slot: ExtensionUiSlot, session_id: Arc<Mutex<String>>) -> Self {
        Self {
            slot,
            session_id,
            handle_sessions: Mutex::new(HashMap::new()),
        }
    }

    fn host(&self) -> Result<Arc<dyn HostExtensionUiBroker>, LoomError> {
        self.slot
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .ok_or_else(|| {
                LoomError::new(
                    ErrorKind::Config,
                    "extension UI is unavailable: no UI broker installed for this session",
                )
            })
    }

    fn session_id(&self) -> String {
        self.session_id
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn host_handle(&self, handle: &ExtensionUiHandle) -> HostHandle {
        let session_id = self
            .handle_sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&handle.request_id)
            .cloned()
            .unwrap_or_else(|| self.session_id());
        HostHandle {
            request_id: handle.request_id.clone(),
            session_id,
            extension: handle.extension.clone(),
            generation: handle.generation,
        }
    }

    fn forget_handle(&self, handle: &ExtensionUiHandle) {
        self.handle_sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&handle.request_id);
    }
}

fn conversion_error(what: &str, error: impl std::fmt::Display) -> LoomError {
    LoomError::new(
        ErrorKind::Internal,
        format!("failed to convert extension UI {what}: {error}"),
    )
}

fn to_wire_document(document: UiDocument) -> Result<WireDocument, LoomError> {
    let value =
        serde_json::to_value(document).map_err(|error| conversion_error("document", error))?;
    serde_json::from_value(value).map_err(|error| conversion_error("document", error))
}

fn from_wire_response(response: WireResponse) -> Result<ExtensionUiResponse, LoomError> {
    let value =
        serde_json::to_value(response).map_err(|error| conversion_error("response", error))?;
    serde_json::from_value(value).map_err(|error| conversion_error("response", error))
}

#[async_trait]
impl ExtExtensionUiBroker for SessionExtensionUiBroker {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        let host = self.host()?;
        let session_id = self.session_id();
        let document = to_wire_document(request.document)?;
        let handle = host
            .show(HostRequest {
                session_id: session_id.clone(),
                extension: request.extension.clone(),
                generation: request.generation,
                document,
            })
            .await?;
        if handle.session_id != session_id
            || handle.extension != request.extension
            || handle.generation != request.generation
        {
            let _ = host
                .close(&handle, Some("extension UI handle mismatch".to_string()))
                .await;
            return Err(LoomError::new(
                ErrorKind::Internal,
                "extension UI broker returned a handle for another request",
            ));
        }
        self.handle_sessions
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(handle.request_id.clone(), session_id);
        Ok(ExtensionUiHandle {
            request_id: handle.request_id,
            extension: handle.extension,
            generation: handle.generation,
        })
    }

    async fn update(
        &self,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), LoomError> {
        let host = self.host()?;
        let host_handle = self.host_handle(handle);
        host.update(&host_handle, to_wire_document(document)?).await
    }

    async fn close(
        &self,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), LoomError> {
        let host = self.host()?;
        let host_handle = self.host_handle(handle);
        let result = host.close(&host_handle, reason).await;
        self.forget_handle(handle);
        result
    }

    async fn wait(&self, handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        let host = self.host()?;
        let host_handle = self.host_handle(handle);
        let result = host.wait(&host_handle).await;
        self.forget_handle(handle);
        from_wire_response(result?)
    }

    async fn declare_resource(
        &self,
        declaration: loom_ext::UiResourceDeclaration,
    ) -> Result<(), LoomError> {
        let host = self.host()?;
        let value = serde_json::to_value(declaration)
            .map_err(|error| conversion_error("resource declaration", error))?;
        let wire: WireResourceDeclaration = serde_json::from_value(value)
            .map_err(|error| conversion_error("resource declaration", error))?;
        host.declare_ui_resource(wire).await
    }

    async fn withdraw_resource(&self, uri: &str) -> Result<(), LoomError> {
        let host = self.host()?;
        host.withdraw_ui_resource(uri).await
    }
}
