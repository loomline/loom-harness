//! Scoped UI mediation service enforcing write-time descriptor byte limits
//! and `ui://` resource ownership.

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use loom_core::CancellationToken;
pub use loom_ext::abi::UiBrokerBackend;
use loom_ext::abi::{
    AbiExecutionScope, ServiceCall, ServiceError, ServiceHandler, UI_REQUEST, UI_RESOURCE,
    UiService,
};
use loom_ui_contract::{
    ExtensionUiHandle, ExtensionUiRequest, ExtensionUiResponse, UiDescriptor, UiDocument,
    UiRenderDescriptor, UiRenderKind, UiResourceDeclaration, parse_ui_resource_uri,
    validate_ui_descriptor, validate_ui_descriptors, validate_ui_render_descriptor,
    validate_ui_render_descriptors, validate_ui_resource_declaration, validate_ui_resources,
};
use serde_json::{Value, json};

#[derive(Default)]
struct SessionUiState {
    descriptors: BTreeMap<(String, String), (u64, UiDescriptor)>,
    render_descriptors: BTreeMap<(String, UiRenderKind, String), (u64, UiRenderDescriptor)>,
    resources: BTreeMap<String, (u64, UiResourceDeclaration)>,
    dirty: bool,
}

/// Session-scoped [`UiService`] validating bounds at write time so offending
/// writes are rejected without discarding existing state.
pub struct ScopedUiService {
    broker: RwLock<Option<Arc<dyn UiBrokerBackend>>>,
    sessions: RwLock<HashMap<String, SessionUiState>>,
}

impl ScopedUiService {
    pub fn new() -> Self {
        Self {
            broker: RwLock::new(None),
            sessions: RwLock::new(HashMap::new()),
        }
    }

    pub fn set_broker(&self, broker: Arc<dyn UiBrokerBackend>) {
        self.set_broker_opt(Some(broker));
    }

    pub fn set_broker_opt(&self, broker: Option<Arc<dyn UiBrokerBackend>>) {
        *self.broker.write().expect("ui broker lock poisoned") = broker;
    }

    fn current_broker(&self) -> Option<Arc<dyn UiBrokerBackend>> {
        self.broker.read().expect("ui broker lock poisoned").clone()
    }

    /// Removes ephemeral descriptors staged under `generation` across sessions.
    pub async fn clear_ephemeral_for_generation(&self, generation: u64) {
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        for state in sessions.values_mut() {
            let before = state.descriptors.len();
            state
                .descriptors
                .retain(|_, (entry_gen, desc)| !(desc.ephemeral && *entry_gen == generation));
            if state.descriptors.len() != before {
                state.dirty = true;
            }
        }
    }

    /// Removes ephemeral descriptors belonging to `session_id`.
    pub fn clear_ephemeral_for_session(&self, session_id: &str) {
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        if let Some(state) = sessions.get_mut(session_id) {
            let before = state.descriptors.len();
            state.descriptors.retain(|_, (_, desc)| !desc.ephemeral);
            if state.descriptors.len() != before {
                state.dirty = true;
            }
        }
    }

    /// Removes descriptors and render descriptors from generations older than `generation`.
    pub fn clear_stale_descriptors_for_generation(&self, session_id: &str, generation: u64) {
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        if let Some(state) = sessions.get_mut(session_id) {
            let before_desc = state.descriptors.len();
            let before_render = state.render_descriptors.len();
            state
                .descriptors
                .retain(|_, (entry_gen, _)| *entry_gen == generation);
            state
                .render_descriptors
                .retain(|_, (entry_gen, _)| *entry_gen == generation);
            if state.descriptors.len() != before_desc
                || state.render_descriptors.len() != before_render
            {
                state.dirty = true;
            }
        }
    }

    /// Removes all descriptors and render descriptors owned by extensions for `session_id`.
    pub fn clear_descriptors_for_session(&self, session_id: &str) {
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        if let Some(state) = sessions.get_mut(session_id) {
            let changed = !state.descriptors.is_empty() || !state.render_descriptors.is_empty();
            state.descriptors.clear();
            state.render_descriptors.clear();
            if changed {
                state.dirty = true;
            }
        }
    }

    /// Removes all descriptors and render descriptors for `session_id` and
    /// unconditionally marks the session dirty so hosts emit a replacement.
    pub fn reset_descriptors_for_session(&self, session_id: &str) {
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        let state = sessions.entry(session_id.to_string()).or_default();
        state.descriptors.clear();
        state.render_descriptors.clear();
        state.dirty = true;
    }

    /// Drains a full descriptor replacement if state changed since the last drain.
    pub fn take_updates_for_session(
        &self,
        session_id: &str,
    ) -> Option<(Vec<UiDescriptor>, Vec<UiRenderDescriptor>)> {
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        let state = sessions.get_mut(session_id)?;
        if !state.dirty {
            return None;
        }
        state.dirty = false;
        Some((
            state
                .descriptors
                .values()
                .map(|(_, desc)| desc.clone())
                .collect(),
            state
                .render_descriptors
                .values()
                .map(|(_, desc)| desc.clone())
                .collect(),
        ))
    }

    /// Removes all descriptors, render descriptors, and resources for `session_id`.
    pub fn clear_session(&self, session_id: &str) {
        self.sessions
            .write()
            .expect("ui sessions lock poisoned")
            .remove(session_id);
    }

    pub fn descriptors_for_session(&self, session_id: &str) -> Vec<UiDescriptor> {
        self.sessions
            .read()
            .expect("ui sessions lock poisoned")
            .get(session_id)
            .map(|state| {
                state
                    .descriptors
                    .values()
                    .map(|(_, desc)| desc.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn render_descriptors_for_session(&self, session_id: &str) -> Vec<UiRenderDescriptor> {
        self.sessions
            .read()
            .expect("ui sessions lock poisoned")
            .get(session_id)
            .map(|state| {
                state
                    .render_descriptors
                    .values()
                    .map(|(_, desc)| desc.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    pub fn resources_for_session(&self, session_id: &str) -> Vec<UiResourceDeclaration> {
        self.sessions
            .read()
            .expect("ui sessions lock poisoned")
            .get(session_id)
            .map(|state| {
                state
                    .resources
                    .values()
                    .map(|(_, decl)| decl.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn require_broker(&self) -> Result<Arc<dyn UiBrokerBackend>, ServiceError> {
        self.broker
            .read()
            .expect("ui broker lock poisoned")
            .clone()
            .ok_or_else(|| ServiceError::ServiceUnavailable {
                service: "ui (no UI broker configured)".to_string(),
            })
    }

    fn set_descriptor_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        descriptor: UiDescriptor,
    ) -> Result<(), ServiceError> {
        if descriptor.extension != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot write descriptor owned by `{}`",
                descriptor.extension
            )));
        }
        validate_ui_descriptor(&descriptor)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;

        let key = (extension_id.to_string(), descriptor.id.clone());
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        let state = sessions.entry(scope.session_id.clone()).or_default();

        // Validate against the full proposed snapshot before mutating so an
        // oversized write leaves every existing descriptor intact.
        let mut candidate: Vec<UiDescriptor> = state
            .descriptors
            .iter()
            .filter(|(existing_key, _)| *existing_key != &key)
            .map(|(_, (_, existing))| existing.clone())
            .collect();
        candidate.push(descriptor.clone());
        validate_ui_descriptors(&candidate)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;

        state.descriptors.insert(key, (generation, descriptor));
        state.dirty = true;
        Ok(())
    }

    fn set_render_descriptor_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        descriptor: UiRenderDescriptor,
    ) -> Result<(), ServiceError> {
        if descriptor.extension != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot write render descriptor owned by `{}`",
                descriptor.extension
            )));
        }
        validate_ui_render_descriptor(&descriptor)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;

        let key = (
            extension_id.to_string(),
            descriptor.kind,
            descriptor.custom_type.clone(),
        );
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        let state = sessions.entry(scope.session_id.clone()).or_default();

        let mut candidate: Vec<UiRenderDescriptor> = state
            .render_descriptors
            .iter()
            .filter(|(existing_key, _)| *existing_key != &key)
            .map(|(_, (_, existing))| existing.clone())
            .collect();
        candidate.push(descriptor.clone());
        validate_ui_render_descriptors(&candidate)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;

        state
            .render_descriptors
            .insert(key, (generation, descriptor));
        state.dirty = true;
        Ok(())
    }

    async fn declare_resource_with_generation(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        declaration: UiResourceDeclaration,
    ) -> Result<(), ServiceError> {
        let (authority, _path) = parse_ui_resource_uri(&declaration.uri)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        if authority != extension_id || declaration.extension != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot declare ui resource `{}`",
                declaration.uri
            )));
        }
        validate_ui_resource_declaration(&declaration)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;

        let uri = declaration.uri.clone();
        {
            let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
            let state = sessions.entry(scope.session_id.clone()).or_default();

            let mut candidate: Vec<UiResourceDeclaration> = state
                .resources
                .iter()
                .filter(|(existing_uri, _)| *existing_uri != &uri)
                .map(|(_, (_, existing))| existing.clone())
                .collect();
            candidate.push(declaration.clone());
            validate_ui_resources(&candidate)
                .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        }

        if let Some(broker) = self.current_broker() {
            broker
                .declare_resource(scope, extension_id, declaration.clone())
                .await?;
        }

        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        let state = sessions.entry(scope.session_id.clone()).or_default();
        let mut candidate: Vec<UiResourceDeclaration> = state
            .resources
            .iter()
            .filter(|(existing_uri, _)| *existing_uri != &uri)
            .map(|(_, (_, existing))| existing.clone())
            .collect();
        candidate.push(declaration.clone());
        validate_ui_resources(&candidate)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        state.resources.insert(uri, (generation, declaration));
        Ok(())
    }
}

impl Default for ScopedUiService {
    fn default() -> Self {
        Self::new()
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
        let (authority, _path) = parse_ui_resource_uri(uri)
            .map_err(|err| ServiceError::InvalidParams(err.to_string()))?;
        if authority != extension_id {
            return Err(ServiceError::OwnershipViolation(format!(
                "extension `{extension_id}` cannot withdraw ui resource owned by `{authority}`"
            )));
        }
        let had_resource = {
            let sessions = self.sessions.read().expect("ui sessions lock poisoned");
            if let Some(state) = sessions.get(&scope.session_id) {
                if let Some((_, existing)) = state.resources.get(uri) {
                    if existing.extension != extension_id {
                        return Err(ServiceError::OwnershipViolation(format!(
                            "extension `{extension_id}` cannot withdraw ui resource owned by `{}`",
                            existing.extension
                        )));
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if had_resource && let Some(broker) = self.current_broker() {
            broker.withdraw_resource(scope, extension_id, uri).await?;
        }
        if had_resource {
            let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
            if let Some(state) = sessions.get_mut(&scope.session_id) {
                if let Some((_, existing)) = state.resources.get(uri)
                    && existing.extension != extension_id
                {
                    return Err(ServiceError::OwnershipViolation(format!(
                        "extension `{extension_id}` cannot withdraw ui resource owned by `{}`",
                        existing.extension
                    )));
                }
                state.resources.remove(uri);
            }
        }
        Ok(())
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
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        let Some(state) = sessions.get_mut(&scope.session_id) else {
            return Ok(false);
        };
        let removed = state
            .descriptors
            .remove(&(extension_id.to_string(), id.to_string()))
            .is_some();
        if removed {
            state.dirty = true;
        }
        Ok(removed)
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
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        let Some(state) = sessions.get_mut(&scope.session_id) else {
            return Ok(false);
        };
        let removed = state
            .render_descriptors
            .remove(&(extension_id.to_string(), kind, custom_type.to_string()))
            .is_some();
        if removed {
            state.dirty = true;
        }
        Ok(removed)
    }

    async fn clear_descriptors(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
    ) -> Result<(), ServiceError> {
        let mut sessions = self.sessions.write().expect("ui sessions lock poisoned");
        let Some(state) = sessions.get_mut(&scope.session_id) else {
            return Ok(());
        };
        let before_desc = state.descriptors.len();
        let before_render = state.render_descriptors.len();
        state
            .descriptors
            .retain(|(owner, _), _| owner != extension_id);
        state
            .render_descriptors
            .retain(|(owner, _, _), _| owner != extension_id);
        if state.descriptors.len() != before_desc || state.render_descriptors.len() != before_render
        {
            state.dirty = true;
        }
        Ok(())
    }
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
            "declare_resource" | "withdraw_resource" => Some(UI_RESOURCE),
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
                self.withdraw_resource(&call.scope, &call.extension_id, uri)
                    .await?;
                Ok(json!({ "ok": true }))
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
                let removed = self
                    .remove_descriptor(&call.scope, &call.extension_id, id)
                    .await?;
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
                let removed = self
                    .remove_render_descriptor(&call.scope, &call.extension_id, kind, custom_type)
                    .await?;
                Ok(json!({ "removed": removed }))
            }
            "clear_descriptors" => {
                self.clear_descriptors(&call.scope, &call.extension_id)
                    .await?;
                Ok(json!({ "ok": true }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown ui method `{other}`"
            ))),
        }
    }
}
