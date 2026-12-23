//! ABI hook and middleware adapters backed by [`RpcAsyncTransport`].

use std::collections::BTreeSet;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    ContextTransform, ErrorKind, ErrorPhase, Hook, LoomError, Message, Middleware, ModelCallNext,
    ModelEvent, ModelParams, ModelRequest, ModelSelectionAction, ModelSelectionContext,
    ModelStream, PromptSection, ProviderHeaderContext, ToolCallPayload, ToolGate, ToolLoadout,
    ToolResult, ToolResultAction, Verdict,
};
use loom_ext::abi::AbiExecutionScope;
use serde_json::{Value, json};

use crate::adapter::protocol::{
    HookCallParams, HookDecisionResponse, MiddlewareModelCallParams, MiddlewareModelCallResponse,
};
use crate::adapter::transport::RpcAsyncTransport;

/// `loom_core::Hook` adapter bridging declared hooks over `hook/call`.
pub(crate) struct RpcAbiHook {
    transport: RpcAsyncTransport,
    supported_hooks: BTreeSet<String>,
    bound_scope: Option<AbiExecutionScope>,
}

impl RpcAbiHook {
    pub(crate) fn new(
        transport: RpcAsyncTransport,
        supported_hooks: BTreeSet<String>,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Self {
        Self {
            transport,
            supported_hooks,
            bound_scope,
        }
    }

    pub(crate) fn with_scope(&self, scope: AbiExecutionScope) -> Self {
        Self {
            transport: self.transport.clone(),
            supported_hooks: self.supported_hooks.clone(),
            bound_scope: Some(scope),
        }
    }

    fn supports(&self, hook: &str) -> bool {
        self.supported_hooks.contains(hook)
    }

    async fn call_hook(
        &self,
        hook: &str,
        payload: Value,
        cancel: Option<&loom_core::CancellationToken>,
    ) -> Result<Value, LoomError> {
        let scope = self
            .bound_scope
            .clone()
            .unwrap_or_else(|| self.transport.current_scope());
        self.transport.set_active_scope(scope.clone());
        let params = HookCallParams {
            hook: hook.to_string(),
            payload,
            scope,
        };
        let params = serde_json::to_value(params).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize hook `{hook}`: {error}"),
            )
        })?;
        self.transport
            .request(
                "hook/call",
                params,
                self.transport.request_timeout(),
                cancel,
                None,
            )
            .await
    }
}

#[async_trait]
impl Hook for RpcAbiHook {
    async fn before_tool_call(&self, call: &mut ToolCallPayload) -> Result<ToolGate, LoomError> {
        if !self.supports("before_tool_call") {
            return Ok(ToolGate::Allow);
        }
        let payload = json!({
            "call_id": call.call_id,
            "tool_name": call.tool_name,
            "arguments": call.arguments,
            "origin": call.origin.as_ref().map(ToString::to_string),
            "namespace": call.namespace,
            "exposure": call.exposure,
            "annotations": call.annotations,
        });
        let value = self
            .call_hook("before_tool_call", payload, Some(&call.cancel))
            .await?;
        let response: HookDecisionResponse = serde_json::from_value(value).map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("invalid before_tool_call hook response: {error}"),
            )
            .with_phase(ErrorPhase::Hook)
        })?;
        if let Some(tool_name) = response.tool_name {
            call.tool_name = tool_name;
        }
        let rewritten_args = response.arguments.clone();
        if let Some(arguments) = response.arguments {
            call.arguments = arguments;
        }
        match parse_hook_decision(&response.decision, response.reason)? {
            Verdict::Continue => match rewritten_args {
                Some(arguments) => Ok(ToolGate::Rewrite { arguments }),
                None => Ok(ToolGate::Allow),
            },
            Verdict::Deny { reason } => Ok(ToolGate::DenyToModel { reason }),
            Verdict::Ask { reason } => Ok(ToolGate::Ask { reason }),
        }
    }

    async fn after_tool_call(
        &self,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        if !self.supports("after_tool_call") {
            return Ok(ToolResultAction::Continue);
        }
        let payload = json!({
            "call_id": call.call_id,
            "tool_name": call.tool_name,
            "arguments": call.arguments,
            "result": serde_json::to_value(&*result).unwrap_or(Value::Null),
            "origin": call.origin.as_ref().map(ToString::to_string),
            "namespace": call.namespace,
            "exposure": call.exposure,
            "annotations": call.annotations,
        });
        let value = self
            .call_hook("after_tool_call", payload, Some(&call.cancel))
            .await?;
        if let Some(reason) = value.get("block").and_then(Value::as_str) {
            return Ok(ToolResultAction::Block {
                reason: reason.to_string(),
            });
        }
        if let Some(replacement) = value.get("replace_result").filter(|v| !v.is_null()) {
            let parsed: ToolResult =
                serde_json::from_value(replacement.clone()).map_err(|error| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("invalid after_tool_call replacement result: {error}"),
                    )
                    .with_phase(ErrorPhase::Hook)
                })?;
            return Ok(ToolResultAction::Replace(parsed));
        }
        Ok(ToolResultAction::Continue)
    }

    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        if !self.supports("on_system_prompt") {
            return Ok(());
        }
        let payload = json!({ "sections": &*sections });
        let value = self.call_hook("on_system_prompt", payload, None).await?;
        if let Some(raw_sections) = value.get("sections") {
            let updated: Vec<PromptSection> = serde_json::from_value(raw_sections.clone())
                .map_err(|error| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("invalid on_system_prompt sections: {error}"),
                    )
                    .with_phase(ErrorPhase::Hook)
                })?;
            *sections = updated;
        }
        Ok(())
    }

    async fn transform_context(&self, context: &mut ContextTransform<'_>) -> Result<(), LoomError> {
        if !self.supports("transform_context") {
            return Ok(());
        }
        let payload = json!({
            "messages": &*context.messages,
            "system_prompt": context.system_prompt,
            "tools": context.tools,
            "params": context.params,
        });
        let value = self.call_hook("transform_context", payload, None).await?;
        if let Some(raw_messages) = value.get("messages") {
            let updated: Vec<Message> =
                serde_json::from_value(raw_messages.clone()).map_err(|error| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("invalid transform_context messages: {error}"),
                    )
                    .with_phase(ErrorPhase::Hook)
                })?;
            *context.messages = updated;
        }
        Ok(())
    }

    async fn before_provider_request(
        &self,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        if !self.supports("before_provider_request") {
            return Ok(Verdict::Continue);
        }
        let payload = serialize_model_request(request);
        let value = self
            .call_hook(
                "before_provider_request",
                payload,
                Some(&request.attempt.cancel),
            )
            .await?;
        let response: HookDecisionResponse = serde_json::from_value(value).map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("invalid before_provider_request hook response: {error}"),
            )
            .with_phase(ErrorPhase::Hook)
        })?;
        if let Some(model) = response.model {
            request.model = model;
        }
        if let Some(system) = response.system {
            request.system = Some(system);
        }
        if let Some(params) = response.params {
            request.params = serde_json::from_value::<ModelParams>(params).map_err(|error| {
                LoomError::new(
                    ErrorKind::Upstream,
                    format!("invalid before_provider_request params: {error}"),
                )
                .with_phase(ErrorPhase::Hook)
            })?;
        }
        if let Some(messages) = response.messages {
            request.messages =
                serde_json::from_value::<Vec<Message>>(messages).map_err(|error| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("invalid before_provider_request messages: {error}"),
                    )
                    .with_phase(ErrorPhase::Hook)
                })?;
        }
        parse_hook_decision(&response.decision, response.reason)
    }

    fn has_model_selection_hook(&self, thinking: bool) -> bool {
        !thinking && self.supports("model_select")
    }

    async fn model_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        if !self.supports("model_select") {
            return Ok(ModelSelectionAction::Continue);
        }
        let payload = json!({
            "provider": selection.provider,
            "model": selection.model,
            "params": selection.params,
            "trigger": selection.trigger,
        });
        let value = self.call_hook("model_select", payload, None).await?;
        let action = value
            .get("action")
            .and_then(Value::as_str)
            .unwrap_or("continue");
        match action {
            "" | "continue" => Ok(ModelSelectionAction::Continue),
            "replace" => {
                let provider = value
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let model = value
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                let params = match value.get("params").filter(|v| !v.is_null()) {
                    Some(raw) => Some(serde_json::from_value::<ModelParams>(raw.clone()).map_err(
                        |error| {
                            LoomError::new(
                                ErrorKind::Upstream,
                                format!("invalid model_select params: {error}"),
                            )
                            .with_phase(ErrorPhase::Hook)
                        },
                    )?),
                    None => None,
                };
                Ok(ModelSelectionAction::Replace {
                    provider,
                    model,
                    params,
                })
            }
            "reject" => {
                let reason = value
                    .get("reason")
                    .and_then(Value::as_str)
                    .unwrap_or("rejected by RPC hook")
                    .to_string();
                Ok(ModelSelectionAction::Reject(reason))
            }
            other => Err(LoomError::new(
                ErrorKind::Upstream,
                format!("unknown model_select action `{other}`"),
            )
            .with_phase(ErrorPhase::Hook)),
        }
    }

    async fn tool_loadout(&self, loadout: &mut ToolLoadout) -> Result<(), LoomError> {
        if !self.supports("tool_loadout") {
            return Ok(());
        }
        let descriptors: Vec<Value> = loadout
            .descriptors()
            .iter()
            .map(|d| {
                json!({
                    "name": d.name,
                    "namespace": d.namespace,
                    "exposure": d.exposure,
                    "read_only": d.read_only,
                    "default_active": d.default_active,
                })
            })
            .collect();
        let payload = json!({
            "descriptors": descriptors,
            "active_tools": loadout.active_tools(),
            "ceiling": loadout.ceiling(),
            "denied": loadout.denied(),
            "enabled": loadout.enabled(),
        });
        let value = self.call_hook("tool_loadout", payload, None).await?;
        if let Some(names) = value.get("allow_only").and_then(Value::as_array) {
            let allowed: Vec<&str> = names.iter().filter_map(Value::as_str).collect();
            loadout.allow_only(allowed);
        }
        if let Some(names) = value.get("disable").and_then(Value::as_array) {
            for name in names.iter().filter_map(Value::as_str) {
                loadout.disable(name);
            }
        }
        if let Some(names) = value.get("enable").and_then(Value::as_array) {
            for name in names.iter().filter_map(Value::as_str) {
                loadout.enable(name);
            }
        }
        if let Some(namespaces) = value.get("deny_namespace").and_then(Value::as_array) {
            for ns in namespaces.iter().filter_map(Value::as_str) {
                loadout.deny_namespace(ns);
            }
        }
        if let Some(namespaces) = value.get("activate_namespace").and_then(Value::as_array) {
            for ns in namespaces.iter().filter_map(Value::as_str) {
                loadout.activate_namespace(ns);
            }
        }
        Ok(())
    }

    async fn provider_headers(
        &self,
        context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        if !self.supports("provider_headers") {
            return Ok(Vec::new());
        }
        let payload = json!({
            "provider": context.provider,
            "model": context.model,
        });
        let value = self.call_hook("provider_headers", payload, None).await?;
        let Some(raw) = value.get("headers") else {
            return Ok(Vec::new());
        };
        serde_json::from_value(raw.clone()).map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("invalid provider_headers hook response: {error}"),
            )
            .with_phase(ErrorPhase::Hook)
        })
    }
}

/// `loom_core::Middleware` wrapper delegating `model_call` over JSON-RPC.
pub(crate) struct RpcAbiMiddleware {
    id: String,
    transport: RpcAsyncTransport,
    bound_scope: Option<AbiExecutionScope>,
}

impl RpcAbiMiddleware {
    pub(crate) fn new(
        id: String,
        transport: RpcAsyncTransport,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Self {
        Self {
            id,
            transport,
            bound_scope,
        }
    }

    pub(crate) fn with_scope(&self, scope: AbiExecutionScope) -> Self {
        Self {
            id: self.id.clone(),
            transport: self.transport.clone(),
            bound_scope: Some(scope),
        }
    }
}

#[async_trait]
impl Middleware for RpcAbiMiddleware {
    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        let scope = self
            .bound_scope
            .clone()
            .unwrap_or_else(|| self.transport.current_scope());
        self.transport.set_active_scope(scope.clone());
        let params = MiddlewareModelCallParams {
            middleware_id: self.id.clone(),
            phase: "request".to_string(),
            request: Some(serialize_model_request(&request)),
            message: None,
            scope: scope.clone(),
        };
        let params = match serde_json::to_value(params) {
            Ok(value) => value,
            Err(error) => {
                return single_error_stream(LoomError::new(
                    ErrorKind::Internal,
                    format!(
                        "failed to serialize middleware `{}` request: {error}",
                        self.id
                    ),
                ));
            }
        };
        let response = match self
            .transport
            .request(
                "middleware/model_call",
                params,
                self.transport.request_timeout(),
                Some(&request.attempt.cancel),
                None,
            )
            .await
        {
            Ok(value) => value,
            Err(error) => return single_error_stream(error),
        };
        let parsed: MiddlewareModelCallResponse = match serde_json::from_value(response) {
            Ok(parsed) => parsed,
            Err(error) => {
                return single_error_stream(
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("invalid middleware `{}` response: {error}", self.id),
                    )
                    .with_phase(ErrorPhase::Protocol),
                );
            }
        };
        match parsed.action.as_str() {
            "" | "continue" => {}
            "rewrite" => {
                if let Some(patch) = parsed.request
                    && let Err(error) = apply_request_patch(&mut request, &patch)
                {
                    return single_error_stream(error);
                }
            }
            "short_circuit" => {
                let Some(raw_message) = parsed.message else {
                    return single_error_stream(
                        LoomError::new(
                            ErrorKind::Upstream,
                            format!("middleware `{}` short_circuit missing `message`", self.id),
                        )
                        .with_phase(ErrorPhase::Protocol),
                    );
                };
                let message: Message = match serde_json::from_value(raw_message) {
                    Ok(msg) => msg,
                    Err(error) => {
                        return single_error_stream(
                            LoomError::new(
                                ErrorKind::Upstream,
                                format!(
                                    "middleware `{}` short_circuit invalid message: {error}",
                                    self.id
                                ),
                            )
                            .with_phase(ErrorPhase::Protocol),
                        );
                    }
                };
                return Box::pin(futures::stream::once(async move {
                    ModelEvent::Message(message)
                }));
            }
            "error" => {
                let reason = parsed
                    .reason
                    .unwrap_or_else(|| format!("middleware `{}` rejected request", self.id));
                return single_error_stream(
                    LoomError::new(ErrorKind::Permission, reason).with_phase(ErrorPhase::Hook),
                );
            }
            other => {
                return single_error_stream(
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("middleware `{}` returned unknown action `{other}`", self.id),
                    )
                    .with_phase(ErrorPhase::Protocol),
                );
            }
        }

        let wrap_response = parsed.wrap_response;
        let cancel = request.attempt.cancel.clone();
        let downstream = next(request).await;
        if !wrap_response {
            return downstream;
        }
        let transport = self.transport.clone();
        let id = self.id.clone();
        let mapped = downstream.then(move |event| {
            let transport = transport.clone();
            let id = id.clone();
            let scope = scope.clone();
            let cancel = cancel.clone();
            async move {
                let ModelEvent::Message(message) = event else {
                    return event;
                };
                let params = MiddlewareModelCallParams {
                    middleware_id: id.clone(),
                    phase: "response".to_string(),
                    request: None,
                    message: serde_json::to_value(&message).ok(),
                    scope,
                };
                let Ok(params) = serde_json::to_value(params) else {
                    return ModelEvent::Message(message);
                };
                match transport
                    .request(
                        "middleware/model_call",
                        params,
                        transport.request_timeout(),
                        Some(&cancel),
                        None,
                    )
                    .await
                {
                    Ok(value) => {
                        if let Some(raw) = value.get("message").filter(|v| !v.is_null()) {
                            match serde_json::from_value::<Message>(raw.clone()) {
                                Ok(updated) => ModelEvent::Message(updated),
                                Err(error) => ModelEvent::Error(
                                    LoomError::new(
                                        ErrorKind::Upstream,
                                        format!(
                                            "invalid middleware `{id}` response message: {error}"
                                        ),
                                    )
                                    .with_phase(ErrorPhase::Protocol),
                                ),
                            }
                        } else {
                            ModelEvent::Message(message)
                        }
                    }
                    Err(error) => ModelEvent::Error(error),
                }
            }
        });
        Box::pin(mapped)
    }
}

fn parse_hook_decision(decision: &str, reason: Option<String>) -> Result<Verdict, LoomError> {
    match decision {
        "" | "continue" => Ok(Verdict::Continue),
        "deny" => Ok(Verdict::Deny {
            reason: reason.unwrap_or_else(|| "denied by RPC hook".to_string()),
        }),
        "ask" => Ok(Verdict::Ask {
            reason: reason.unwrap_or_else(|| "approval requested by RPC hook".to_string()),
        }),
        other => Err(LoomError::new(
            ErrorKind::Upstream,
            format!("unknown hook decision `{other}`"),
        )
        .with_phase(ErrorPhase::Hook)),
    }
}

fn serialize_model_request(request: &ModelRequest) -> Value {
    json!({
        "model": request.model,
        "system": request.system,
        "messages": request.messages,
        "tools": request.tools,
        "params": request.params,
    })
}

fn apply_request_patch(request: &mut ModelRequest, patch: &Value) -> Result<(), LoomError> {
    if let Some(model) = patch.get("model").and_then(Value::as_str) {
        request.model = model.to_string();
    }
    if let Some(system) = patch.get("system") {
        request.system = if system.is_null() {
            None
        } else {
            Some(
                system
                    .as_str()
                    .ok_or_else(|| {
                        LoomError::new(
                            ErrorKind::Upstream,
                            "middleware `system` must be string or null",
                        )
                        .with_phase(ErrorPhase::Protocol)
                    })?
                    .to_string(),
            )
        };
    }
    if let Some(params) = patch.get("params").filter(|v| !v.is_null()) {
        request.params = serde_json::from_value(params.clone()).map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("invalid middleware params: {error}"),
            )
            .with_phase(ErrorPhase::Protocol)
        })?;
    }
    if let Some(messages) = patch.get("messages").filter(|v| !v.is_null()) {
        request.messages = serde_json::from_value(messages.clone()).map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("invalid middleware messages: {error}"),
            )
            .with_phase(ErrorPhase::Protocol)
        })?;
    }
    Ok(())
}

fn single_error_stream(error: LoomError) -> ModelStream {
    Box::pin(futures::stream::once(
        async move { ModelEvent::Error(error) },
    ))
}
