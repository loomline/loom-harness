//! Adapter from an ABI [`loom_ext::abi::UiBrokerBackend`] to the app-server
//! host broker slot installed on a runtime session.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ExtensionUiBroker as HostBroker, ExtensionUiHandle as HostHandle,
    ExtensionUiRequest as HostRequest,
};
use loom_core::{CancellationToken, LoomError};
use loom_ext::abi::{AbiExecutionScope, UiBrokerBackend};
use loom_ui_contract::{
    ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiDocument, UiResourceDeclaration,
    parse_ui_resource_uri,
};

fn ext_handle(handle: &HostHandle) -> ExtensionUiHandle {
    ExtensionUiHandle {
        request_id: handle.request_id.clone(),
        extension: handle.extension.clone(),
        generation: handle.generation,
    }
}

/// Host-facing broker backed by an ABI [`UiBrokerBackend`].
pub struct ExtUiBrokerAdapter {
    inner: Arc<dyn UiBrokerBackend>,
    handles: Mutex<Vec<(String, ExtensionUiHandle)>>,
}

impl ExtUiBrokerAdapter {
    pub fn new(inner: Arc<dyn UiBrokerBackend>) -> Self {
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
        let extension_id = request.extension.clone();
        let scope = AbiExecutionScope::root(&session_id);
        let handle = self
            .inner
            .show(
                &scope,
                &extension_id,
                ExtensionUiRequest {
                    extension: request.extension,
                    generation: request.generation,
                    document: request.document,
                },
                CancellationToken::new(),
            )
            .await
            .map_err(|err| err.to_loom_error())?;
        self.lock().push((session_id.clone(), handle.clone()));
        Ok(HostHandle {
            request_id: handle.request_id,
            session_id,
            extension: handle.extension,
            generation: handle.generation,
        })
    }

    async fn update(&self, handle: &HostHandle, document: UiDocument) -> Result<(), LoomError> {
        let scope = AbiExecutionScope::root(&handle.session_id);
        let extension_id = handle.extension.clone();
        let handle = ext_handle(handle);
        self.inner
            .update(&scope, &extension_id, &handle, document)
            .await
            .map_err(|err| err.to_loom_error())
    }

    async fn close(&self, handle: &HostHandle, reason: Option<String>) -> Result<(), LoomError> {
        let scope = AbiExecutionScope::root(&handle.session_id);
        let extension_id = handle.extension.clone();
        let handle = ext_handle(handle);
        let result = self
            .inner
            .close(&scope, &extension_id, &handle, reason)
            .await
            .map_err(|err| err.to_loom_error());
        self.forget(&handle.request_id);
        result
    }

    async fn wait(&self, handle: &HostHandle) -> Result<ExtensionUiResponse, LoomError> {
        let scope = AbiExecutionScope::root(&handle.session_id);
        let extension_id = handle.extension.clone();
        let handle = ext_handle(handle);
        let result = self
            .inner
            .wait(&scope, &extension_id, &handle, CancellationToken::new())
            .await
            .map_err(|err| err.to_loom_error());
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
        let scope = AbiExecutionScope::root(session_id);
        for handle in matching {
            let _ = self
                .inner
                .close(&scope, &handle.extension, &handle, Some(reason.to_string()))
                .await;
        }
    }

    async fn declare_ui_resource(
        &self,
        declaration: UiResourceDeclaration,
    ) -> Result<(), LoomError> {
        let scope = AbiExecutionScope::root("ui");
        let extension_id = declaration.extension.clone();
        self.inner
            .declare_resource(&scope, &extension_id, declaration)
            .await
            .map_err(|err| err.to_loom_error())
    }

    async fn withdraw_ui_resource(&self, uri: &str) -> Result<(), LoomError> {
        let scope = AbiExecutionScope::root("ui");
        let extension_id = parse_ui_resource_uri(uri)
            .map(|(authority, _)| authority.to_string())
            .unwrap_or_default();
        self.inner
            .withdraw_resource(&scope, &extension_id, uri)
            .await
            .map_err(|err| err.to_loom_error())
    }
}

/// Converts an extension UI document to the wire shape for hosts that need
/// both representations. Both share the same `loom-ui-contract` type, so this
/// is an infallible identity function.
pub fn ext_document_to_wire(document: UiDocument) -> Result<UiDocument, LoomError> {
    Ok(document)
}
