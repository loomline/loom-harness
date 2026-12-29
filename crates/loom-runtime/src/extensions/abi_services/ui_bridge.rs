//! App-server [`UiBrokerBackend`] bridge routed strictly by `scope.session_id`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{
    ExtensionUiBroker as HostExtensionUiBroker, ExtensionUiHandle as HostHandle,
    ExtensionUiRequest as HostRequest,
};
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_ext::abi::{AbiExecutionScope, ServiceError, UiBrokerBackend};
use loom_ui_contract::{
    ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiDocument, UiResourceDeclaration,
    UiResourceMessage,
};

use crate::extension_ui::ExtensionUiSlot;

/// Adapts a shared [`ExtensionUiSlot`] to the ABI [`UiBrokerBackend`], using
/// `scope.session_id` rather than a mutable shared session id.
pub struct RuntimeUiBrokerBridge {
    slot: ExtensionUiSlot,
    handle_sessions: Mutex<HashMap<String, (String, String, u64)>>,
}

impl RuntimeUiBrokerBridge {
    pub fn new(slot: ExtensionUiSlot) -> Self {
        Self {
            slot,
            handle_sessions: Mutex::new(HashMap::new()),
        }
    }

    fn host(&self) -> Result<Arc<dyn HostExtensionUiBroker>, ServiceError> {
        self.slot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| ServiceError::ServiceUnavailable {
                service: "ui (no UI broker configured)".to_string(),
            })
    }

    fn host_handle(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
    ) -> Result<HostHandle, ServiceError> {
        if handle.extension != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot operate on ui handle owned by `{}`",
                handle.extension
            )));
        }
        let session_id = {
            let handles = self
                .handle_sessions
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some((owner_session, owner_ext, owner_gen)) = handles.get(&handle.request_id) {
                if owner_session != &scope.session_id
                    || owner_ext != extension_id
                    || *owner_gen != handle.generation
                {
                    return Err(ServiceError::OwnershipViolation(format!(
                        "ui handle `{}` belongs to session `{owner_session}`, extension `{owner_ext}` (gen {owner_gen})",
                        handle.request_id
                    )));
                }
                owner_session.clone()
            } else {
                scope.session_id.clone()
            }
        };
        Ok(HostHandle {
            request_id: handle.request_id.clone(),
            session_id,
            extension: handle.extension.clone(),
            generation: handle.generation,
        })
    }

    fn forget_handle(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
    ) {
        let mut handles = self
            .handle_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let matches =
            handles
                .get(&handle.request_id)
                .is_some_and(|(owner_session, owner_ext, owner_gen)| {
                    owner_session == &scope.session_id
                        && owner_ext == extension_id
                        && *owner_gen == handle.generation
                });
        if matches {
            handles.remove(&handle.request_id);
        }
    }
}

#[async_trait]
impl UiBrokerBackend for RuntimeUiBrokerBridge {
    async fn show(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        request: ExtensionUiRequest,
        cancel: CancellationToken,
    ) -> Result<ExtensionUiHandle, ServiceError> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let host = self.host()?;
        let handle = host
            .show(HostRequest {
                session_id: scope.session_id.clone(),
                extension: extension_id.to_string(),
                generation: request.generation,
                document: request.document,
            })
            .await
            .map_err(map_ui_error)?;
        if handle.session_id != scope.session_id
            || handle.extension != extension_id
            || handle.generation != request.generation
        {
            let _ = host
                .close(&handle, Some("extension UI handle mismatch".to_string()))
                .await;
            return Err(ServiceError::Internal(
                "extension UI broker returned a handle for another request".to_string(),
            ));
        }
        self.handle_sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                handle.request_id.clone(),
                (
                    scope.session_id.clone(),
                    handle.extension.clone(),
                    handle.generation,
                ),
            );
        Ok(ExtensionUiHandle {
            request_id: handle.request_id,
            extension: handle.extension,
            generation: handle.generation,
        })
    }

    async fn update(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), ServiceError> {
        let host = self.host()?;
        let host_handle = self.host_handle(scope, extension_id, handle)?;
        host.update(&host_handle, document)
            .await
            .map_err(map_ui_error)
    }

    async fn close(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), ServiceError> {
        let host = self.host()?;
        let host_handle = self.host_handle(scope, extension_id, handle)?;
        let result = host.close(&host_handle, reason).await.map_err(map_ui_error);
        self.forget_handle(scope, extension_id, handle);
        result
    }

    async fn wait(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        cancel: CancellationToken,
    ) -> Result<ExtensionUiResponse, ServiceError> {
        if cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        let host = self.host()?;
        let host_handle = self.host_handle(scope, extension_id, handle)?;
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(ServiceError::Cancelled),
            res = host.wait(&host_handle) => res.map_err(map_ui_error),
        };
        self.forget_handle(scope, extension_id, handle);
        result
    }

    async fn declare_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        declaration: UiResourceDeclaration,
    ) -> Result<(), ServiceError> {
        let host = self.host()?;
        host.declare_ui_resource(declaration)
            .await
            .map_err(map_ui_error)
    }

    async fn withdraw_resource(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        uri: &str,
    ) -> Result<(), ServiceError> {
        let host = self.host()?;
        host.withdraw_ui_resource(uri).await.map_err(map_ui_error)
    }

    async fn send_resource_message(
        &self,
        _scope: &AbiExecutionScope,
        extension_id: &str,
        _generation: u64,
        uri: &str,
        message: UiResourceMessage,
    ) -> Result<(), ServiceError> {
        let host = self.host()?;
        host.send_ui_resource_message(extension_id, uri, message)
            .await
            .map_err(map_ui_error)
    }
}

fn map_ui_error(error: LoomError) -> ServiceError {
    match error.kind {
        ErrorKind::NotFound => ServiceError::NotFound(error.message),
        ErrorKind::InvalidRequest => ServiceError::InvalidParams(error.message),
        ErrorKind::Cancelled => ServiceError::Cancelled,
        ErrorKind::Permission => ServiceError::OwnershipViolation(error.message),
        _ => ServiceError::Internal(error.message),
    }
}
