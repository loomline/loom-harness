//! [`ServiceHandler`] dispatch for [`ScopedUiService`].

use async_trait::async_trait;
use loom_core::CancellationToken;
use loom_ext::abi::{
    AbiExecutionScope, ServiceCall, ServiceError, ServiceHandler, UI_REQUEST, UI_RESOURCE,
    UiService,
};
use loom_ui_contract::{
    ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiDescriptor, UiDocument,
    UiRenderDescriptor, UiRenderKind, UiResourceDeclaration, UiResourceMessage,
};
use serde_json::{Value, json};

use super::ui::{ScopedUiService, check_handle_extension};

fn verify_handle_owner(call: &ServiceCall, handle: &ExtensionUiHandle) -> Result<(), ServiceError> {
    if handle.extension != call.extension_id || handle.generation != call.generation {
        return Err(ServiceError::OwnershipViolation(format!(
            "extension `{}` (gen {}) cannot operate on ui handle owned by `{}` (gen {})",
            call.extension_id, call.generation, handle.extension, handle.generation
        )));
    }
    Ok(())
}

#[async_trait]
impl ServiceHandler for ScopedUiService {
    fn service_name(&self) -> &str {
        "ui"
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "show"
            | "update"
            | "close"
            | "wait"
            | "set_descriptor"
            | "remove_descriptor"
            | "set_render_descriptor"
            | "remove_render_descriptor"
            | "clear_descriptors" => Some(UI_REQUEST),
            "declare_resource"
            | "withdraw_resource"
            | "send_resource_message"
            | "take_resource_messages" => Some(UI_RESOURCE),
            _ => None,
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match call.method.as_str() {
            "show" => {
                let raw = call.params.get("request").cloned().unwrap_or(call.params);
                let doc_value = raw.get("document").cloned().unwrap_or(raw);
                let document: UiDocument = serde_json::from_value(doc_value)
                    .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                let request = ExtensionUiRequest {
                    extension: call.extension_id.clone(),
                    generation: call.generation,
                    document,
                };
                let handle = self
                    .show(&call.scope, &call.extension_id, request, call.cancel)
                    .await?;
                serde_json::to_value(handle).map_err(|err| ServiceError::Internal(err.to_string()))
            }
            "update" => {
                let handle: ExtensionUiHandle = serde_json::from_value(
                    call.params.get("handle").cloned().unwrap_or(Value::Null),
                )
                .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                verify_handle_owner(&call, &handle)?;
                let document: UiDocument = serde_json::from_value(
                    call.params.get("document").cloned().unwrap_or(Value::Null),
                )
                .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                self.update(&call.scope, &call.extension_id, &handle, document)
                    .await?;
                Ok(json!({ "ok": true }))
            }
            "close" => {
                let handle: ExtensionUiHandle = serde_json::from_value(
                    call.params.get("handle").cloned().unwrap_or(Value::Null),
                )
                .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                verify_handle_owner(&call, &handle)?;
                let reason = call
                    .params
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                self.close(&call.scope, &call.extension_id, &handle, reason)
                    .await?;
                Ok(json!({ "ok": true }))
            }
            "wait" => {
                let handle: ExtensionUiHandle = serde_json::from_value(
                    call.params.get("handle").cloned().unwrap_or(Value::Null),
                )
                .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                verify_handle_owner(&call, &handle)?;
                let response = self
                    .wait(&call.scope, &call.extension_id, &handle, call.cancel)
                    .await?;
                serde_json::to_value(response)
                    .map_err(|err| ServiceError::Internal(err.to_string()))
            }
            "declare_resource" => {
                let mut raw = call
                    .params
                    .get("declaration")
                    .cloned()
                    .unwrap_or(call.params);
                if let Some(map) = raw.as_object_mut() {
                    map.entry("extension".to_string())
                        .or_insert_with(|| Value::String(call.extension_id.clone()));
                }
                let declaration: UiResourceDeclaration = serde_json::from_value(raw)
                    .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                self.declare_resource_with_generation(
                    &call.scope,
                    &call.extension_id,
                    call.generation,
                    declaration,
                )
                .await?;
                Ok(json!({ "ok": true }))
            }
            "withdraw_resource" => {
                let uri = call
                    .params
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams("ui.withdraw_resource requires `uri`".into())
                    })?;
                self.withdraw_resource_with_generation(
                    &call.scope,
                    &call.extension_id,
                    call.generation,
                    uri,
                )
                .await?;
                Ok(json!({ "ok": true }))
            }
            "send_resource_message" => {
                let uri = call
                    .params
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "ui.send_resource_message requires `uri`".into(),
                        )
                    })?;
                let message: UiResourceMessage = serde_json::from_value(
                    call.params.get("message").cloned().unwrap_or(Value::Null),
                )
                .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                self.send_resource_message_with_generation(
                    &call.scope,
                    &call.extension_id,
                    call.generation,
                    uri,
                    message,
                )
                .await?;
                Ok(json!({ "ok": true }))
            }
            "take_resource_messages" => {
                let uri = call
                    .params
                    .get("uri")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "ui.take_resource_messages requires `uri`".into(),
                        )
                    })?;
                let messages = self.take_resource_messages_with_generation(
                    &call.scope,
                    &call.extension_id,
                    call.generation,
                    uri,
                )?;
                Ok(json!({ "messages": messages }))
            }
            "set_descriptor" => {
                let mut raw = call
                    .params
                    .get("descriptor")
                    .cloned()
                    .unwrap_or(call.params);
                if let Some(map) = raw.as_object_mut() {
                    map.entry("extension".to_string())
                        .or_insert_with(|| Value::String(call.extension_id.clone()));
                }
                let descriptor: UiDescriptor = serde_json::from_value(raw)
                    .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                self.set_descriptor_with_generation(
                    &call.scope,
                    &call.extension_id,
                    call.generation,
                    descriptor,
                )?;
                Ok(json!({ "ok": true }))
            }
            "remove_descriptor" => {
                let id = call
                    .params
                    .get("id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams("ui.remove_descriptor requires `id`".into())
                    })?;
                let removed = self.remove_descriptor_with_generation(
                    &call.scope,
                    &call.extension_id,
                    call.generation,
                    id,
                );
                Ok(json!({ "removed": removed }))
            }
            "set_render_descriptor" => {
                let mut raw = call
                    .params
                    .get("descriptor")
                    .cloned()
                    .unwrap_or(call.params);
                if let Some(map) = raw.as_object_mut() {
                    map.entry("extension".to_string())
                        .or_insert_with(|| Value::String(call.extension_id.clone()));
                }
                let descriptor: UiRenderDescriptor = serde_json::from_value(raw)
                    .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                self.set_render_descriptor_with_generation(
                    &call.scope,
                    &call.extension_id,
                    call.generation,
                    descriptor,
                )?;
                Ok(json!({ "ok": true }))
            }
            "remove_render_descriptor" => {
                let kind: UiRenderKind =
                    serde_json::from_value(call.params.get("kind").cloned().unwrap_or(Value::Null))
                        .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
                let custom_type = call
                    .params
                    .get("custom_type")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams(
                            "ui.remove_render_descriptor requires `custom_type`".into(),
                        )
                    })?;
                let removed = self.remove_render_descriptor_with_generation(
                    &call.scope,
                    &call.extension_id,
                    call.generation,
                    kind,
                    custom_type,
                );
                Ok(json!({ "removed": removed }))
            }
            "clear_descriptors" => {
                self.clear_descriptors_with_generation(
                    &call.scope,
                    &call.extension_id,
                    call.generation,
                );
                Ok(json!({ "ok": true }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown ui method `{other}`"
            ))),
        }
    }
}

#[async_trait]
impl UiService for ScopedUiService {
    async fn show(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        request: ExtensionUiRequest,
        cancel: CancellationToken,
    ) -> Result<ExtensionUiHandle, ServiceError> {
        self.require_broker()?
            .show(scope, extension_id, request, cancel)
            .await
    }

    async fn update(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        document: UiDocument,
    ) -> Result<(), ServiceError> {
        check_handle_extension(extension_id, handle)?;
        self.require_broker()?
            .update(scope, extension_id, handle, document)
            .await
    }

    async fn close(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        reason: Option<String>,
    ) -> Result<(), ServiceError> {
        check_handle_extension(extension_id, handle)?;
        self.require_broker()?
            .close(scope, extension_id, handle, reason)
            .await
    }

    async fn wait(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        handle: &ExtensionUiHandle,
        cancel: CancellationToken,
    ) -> Result<ExtensionUiResponse, ServiceError> {
        check_handle_extension(extension_id, handle)?;
        self.require_broker()?
            .wait(scope, extension_id, handle, cancel)
            .await
    }

    async fn declare_resource(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        declaration: UiResourceDeclaration,
    ) -> Result<(), ServiceError> {
        self.declare_resource_with_generation(scope, extension_id, 0, declaration)
            .await
    }

    async fn withdraw_resource(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        uri: &str,
    ) -> Result<(), ServiceError> {
        self.withdraw_resource_with_generation(scope, extension_id, 0, uri)
            .await
    }

    async fn send_resource_message(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        uri: &str,
        message: UiResourceMessage,
    ) -> Result<(), ServiceError> {
        self.send_resource_message_with_generation(scope, extension_id, generation, uri, message)
            .await
    }

    async fn take_resource_messages(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        uri: &str,
    ) -> Result<Vec<UiResourceMessage>, ServiceError> {
        self.take_resource_messages_with_generation(scope, extension_id, generation, uri)
    }

    async fn set_descriptor(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        descriptor: UiDescriptor,
    ) -> Result<(), ServiceError> {
        self.set_descriptor_with_generation(scope, extension_id, 0, descriptor)
    }

    async fn remove_descriptor(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        id: &str,
    ) -> Result<bool, ServiceError> {
        Ok(self.remove_descriptor_with_generation(scope, extension_id, 0, id))
    }

    async fn set_render_descriptor(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        descriptor: UiRenderDescriptor,
    ) -> Result<(), ServiceError> {
        self.set_render_descriptor_with_generation(scope, extension_id, 0, descriptor)
    }

    async fn remove_render_descriptor(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        kind: UiRenderKind,
        custom_type: &str,
    ) -> Result<bool, ServiceError> {
        Ok(
            self.remove_render_descriptor_with_generation(
                scope,
                extension_id,
                0,
                kind,
                custom_type,
            ),
        )
    }

    async fn clear_descriptors(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
    ) -> Result<(), ServiceError> {
        self.clear_descriptors_with_generation(scope, extension_id, 0);
        Ok(())
    }
}
