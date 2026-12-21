//! Adapter from an extension-facing [`loom_ext::ExtensionUiBroker`] to the
//! app-server host broker slot installed on a runtime session.
//!
//! The runtime session translates extension UI calls to the host-facing broker
//! trait; embedded hosts usually implement the simpler extension-facing trait
//! (for example `loom_testing::MockUiBroker`). Both traits share the unified
//! `loom-ui-contract` document, response, and resource types, so this bridge
//! forwards them directly without serde round-trips.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ExtensionUiBroker as HostBroker, ExtensionUiHandle as HostHandle,
    ExtensionUiRequest as HostRequest,
};
use loom_core::LoomError;
use loom_ext::{
    ExtensionUiBroker as ExtBroker, ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse,
    UiDocument, UiResourceDeclaration,
};

fn ext_handle(handle: &HostHandle) -> ExtensionUiHandle {
    ExtensionUiHandle {
        request_id: handle.request_id.clone(),
        extension: handle.extension.clone(),
        generation: handle.generation,
    }
}

/// Host-facing broker backed by an extension-facing broker.
pub struct ExtUiBrokerAdapter {
    inner: Arc<dyn ExtBroker>,
    handles: Mutex<Vec<(String, ExtensionUiHandle)>>,
}

impl ExtUiBrokerAdapter {
    pub fn new(inner: Arc<dyn ExtBroker>) -> Self {
        Self {
            inner,
            handles: Mutex::new(Vec::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<(String, ExtensionUiHandle)>> {
        self.handles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn forget(&self, request_id: &str) {
        self.lock()
            .retain(|(_, handle)| handle.request_id != request_id);
    }
}

#[async_trait]
impl HostBroker for ExtUiBrokerAdapter {
    async fn show(&self, request: HostRequest) -> Result<HostHandle, LoomError> {
        let session_id = request.session_id;
        let handle = self
            .inner
            .show(ExtensionUiRequest {
                extension: request.extension,
                generation: request.generation,
                document: request.document,
            })
            .await?;
        self.lock().push((session_id.clone(), handle.clone()));
        Ok(HostHandle {
            request_id: handle.request_id,
            session_id,
            extension: handle.extension,
            generation: handle.generation,
        })
    }

    async fn update(&self, handle: &HostHandle, document: UiDocument) -> Result<(), LoomError> {
        let handle = ext_handle(handle);
        self.inner.update(&handle, document).await
    }

    async fn close(&self, handle: &HostHandle, reason: Option<String>) -> Result<(), LoomError> {
        let handle = ext_handle(handle);
        let result = self.inner.close(&handle, reason).await;
        self.forget(&handle.request_id);
        result
    }

    async fn wait(&self, handle: &HostHandle) -> Result<ExtensionUiResponse, LoomError> {
        let handle = ext_handle(handle);
        let result = self.inner.wait(&handle).await;
        self.forget(&handle.request_id);
        result
    }

    async fn close_session(&self, session_id: &str, reason: &str) {
        let matching: Vec<ExtensionUiHandle> = {
            let mut handles = self.lock();
            let (matching, remaining): (Vec<_>, Vec<_>) = handles
                .drain(..)
                .partition(|(owner, _)| owner == session_id);
            *handles = remaining;
            matching.into_iter().map(|(_, handle)| handle).collect()
        };
        for handle in matching {
            let _ = self.inner.close(&handle, Some(reason.to_string())).await;
        }
    }

    async fn declare_ui_resource(
        &self,
        declaration: UiResourceDeclaration,
    ) -> Result<(), LoomError> {
        self.inner.declare_resource(declaration).await
    }

    async fn withdraw_ui_resource(&self, uri: &str) -> Result<(), LoomError> {
        self.inner.withdraw_resource(uri).await
    }
}

/// Converts an extension UI document to the wire shape for hosts that need
/// both representations. Both share the same `loom-ui-contract` type, so this
/// is an infallible identity function kept for caller compatibility.
pub fn ext_document_to_wire(document: UiDocument) -> Result<UiDocument, LoomError> {
    Ok(document)
}
