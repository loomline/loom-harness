//! ABI contribution adapters backed by [`RpcAsyncTransport`].

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    ContextTransform, ErrorKind, ErrorPhase, ExecutionMode, Hook, HookDecision, LoomError, Message,
    Middleware, ModelCallNext, ModelEvent, ModelParams, ModelRequest, ModelSelectionAction,
    ModelSelectionContext, ModelStream, PromptSection, ProviderHeaderContext, Tool,
    ToolAnnotations, ToolCallContext, ToolContext, ToolExposure, ToolLoadout, ToolResult,
    ToolScope,
};
use loom_ext::abi::{
    AbiCommand, AbiExecutionScope, CommandContext, CommandOutcome, RichCommandSpec, ServiceCall,
    ServiceError, ServiceHandler,
};
use serde_json::{Value, json};

use crate::adapter::protocol::{
    AbiCommandCallParams, AbiToolCallParams, HookCallParams, HookDecisionResponse,
    MiddlewareModelCallParams, MiddlewareModelCallResponse,
};
use crate::adapter::transport::RpcAsyncTransport;
use crate::protocol::{CommandCallResult, ToolCallResult, ToolDescriptor};

/// `loom_core::Tool` implementation forwarding calls over async JSON-RPC.
pub(crate) struct RpcAbiTool {
    transport: RpcAsyncTransport,
    bound_scope: Option<AbiExecutionScope>,
    name: String,
    description: String,
    parameters: Value,
    execution_mode: ExecutionMode,
    timeout: Option<Duration>,
    read_only: bool,
    concurrency_safe: bool,
    scope: ToolScope,
    exposure: ToolExposure,
    namespace: Option<String>,
    default_active: bool,
    annotations: ToolAnnotations,
    next_call_id: AtomicU64,
}

impl RpcAbiTool {
    pub(crate) fn from_descriptor(
        descriptor: ToolDescriptor,
        transport: RpcAsyncTransport,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Result<Self, String> {
        descriptor.validate()?;
        let timeout = descriptor.timeout_ms.map(Duration::from_millis);
        let default_active = descriptor.default_active.unwrap_or(!matches!(
            descriptor.exposure,
            ToolExposure::Deferred | ToolExposure::Hidden
        ));
        let annotations = descriptor.effective_annotations();
        Ok(Self {
            transport,
            bound_scope,
            name: descriptor.name,
            description: descriptor.description,
            parameters: descriptor.parameters,
            execution_mode: descriptor.execution_mode,
            timeout,
            read_only: descriptor.read_only,
            concurrency_safe: descriptor.concurrency_safe,
            scope: descriptor.scope,
            exposure: descriptor.exposure,
            namespace: descriptor.namespace,
            default_active,
            annotations,
            next_call_id: AtomicU64::new(1),
        })
    }

    pub(crate) fn with_scope(&self, scope: AbiExecutionScope) -> Self {
        Self {
            transport: self.transport.clone(),
            bound_scope: Some(scope),
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: self.parameters.clone(),
            execution_mode: self.execution_mode,
            timeout: self.timeout,
            read_only: self.read_only,
            concurrency_safe: self.concurrency_safe,
            scope: self.scope,
            exposure: self.exposure,
            namespace: self.namespace.clone(),
            default_active: self.default_active,
            annotations: self.annotations.clone(),
            next_call_id: AtomicU64::new(1),
        }
    }

    fn call_id(&self, provided: &str) -> String {
        if provided.trim().is_empty() {
            format!(
                "rpc-abi-tool-{}-{}",
                self.name,
                self.next_call_id.fetch_add(1, Ordering::SeqCst)
            )
        } else {
            provided.to_string()
        }
    }
}

#[async_trait]
impl Tool for RpcAbiTool {
    fn name(&self) -> &str {
        &self.name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn parameters(&self) -> Value {
        self.parameters.clone()
    }

    fn timeout(&self) -> Option<Duration> {
        self.timeout
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.execution_mode
    }

    fn scope(&self) -> ToolScope {
        self.scope
    }

    fn exposure(&self) -> ToolExposure {
        self.exposure
    }

    fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    fn default_active(&self) -> bool {
        self.default_active
    }

    fn annotations(&self) -> ToolAnnotations {
        self.annotations.clone()
    }

    fn is_read_only(&self) -> bool {
        self.read_only
    }

    fn is_concurrency_safe(&self) -> bool {
        self.concurrency_safe
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        let call_id = self.call_id(&ctx.call_id);
        let scope = self
            .bound_scope
            .clone()
            .unwrap_or_else(|| self.transport.current_scope());
        let _scope_guard = self
            .transport
            .enter_tool_call_scope(&call_id, &scope, ctx.nested_depth);
        let progress_guard = ctx.updates.as_ref().map(|sender| {
            self.transport
                .register_progress(call_id.clone(), sender.clone())
        });
        let timeout = self
            .timeout
            .unwrap_or_else(|| self.transport.request_timeout());
        let params = AbiToolCallParams {
            call_id: call_id.clone(),
            name: self.name.clone(),
            args,
            deadline_ms: self
                .timeout
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            scope,
        };
        let params = match serde_json::to_value(params) {
            Ok(value) => value,
            Err(error) => {
                drop(progress_guard);
                return ToolResult::error_kind(
                    ErrorKind::ToolError,
                    format!(
                        "extension tool `{}` failed to serialize arguments: {error}",
                        self.name
                    ),
                );
            }
        };
        let response = self
            .transport
            .request(
                "tool/call",
                params,
                timeout,
                Some(&ctx.cancel),
                Some(&call_id),
            )
            .await;
        drop(progress_guard);
        match response {
            Ok(value) => match serde_json::from_value::<ToolCallResult>(value) {
                Ok(result) => match result.convert(&self.name) {
                    Ok(result) => result,
                    Err(msg) => ToolResult::error_kind(
                        ErrorKind::ToolError,
                        format!(
                            "extension tool `{}` returned an invalid result: {msg}",
                            self.name
                        ),
                    ),
                },
                Err(error) => ToolResult::error_kind(
                    ErrorKind::ToolError,
                    format!(
                        "extension tool `{}` returned an invalid result: {error}",
                        self.name
                    ),
                ),
            },
            Err(error) => {
                let text = match error.kind {
                    ErrorKind::Cancelled => format!("extension tool `{}` cancelled", self.name),
                    ErrorKind::Timeout => {
                        format!(
                            "extension tool `{}` timed out: {}",
                            self.name, error.message
                        )
                    }
                    _ => format!("extension tool `{}` failed: {}", self.name, error.message),
                };
                let error = if error.phase.is_none() {
                    error.with_phase(ErrorPhase::Tool)
                } else {
                    error
                };
                ToolResult::with_error(error, text)
            }
        }
    }
}

/// `AbiCommand` implementation forwarding slash commands over async JSON-RPC.
pub(crate) struct RpcAbiCommand {
    transport: RpcAsyncTransport,
    spec: RichCommandSpec,
    next_call_id: AtomicU64,
}

impl RpcAbiCommand {
    pub(crate) fn new(transport: RpcAsyncTransport, spec: RichCommandSpec) -> Self {
        Self {
            transport,
            spec,
            next_call_id: AtomicU64::new(1),
        }
    }
}

#[async_trait]
impl AbiCommand for RpcAbiCommand {
    fn spec(&self) -> RichCommandSpec {
        self.spec.clone()
    }

    async fn execute(&self, args: &str, ctx: CommandContext) -> Result<CommandOutcome, LoomError> {
        let call_id = format!(
            "rpc-abi-cmd-{}-{}",
            self.spec.name,
            self.next_call_id.fetch_add(1, Ordering::SeqCst)
        );
        let _scope_guard = self.transport.enter_call_scope(&call_id, &ctx.scope);
        let params = AbiCommandCallParams {
            call_id: call_id.clone(),
            command: self.spec.name.clone(),
            args: args.to_string(),
            scope: ctx.scope,
        };
        let params = serde_json::to_value(params).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to serialize command call `{}`: {error}",
                    self.spec.name
                ),
            )
        })?;
        let response = self
            .transport
            .request(
                "command/call",
                params,
                self.transport.request_timeout(),
                Some(&ctx.cancel),
                Some(&call_id),
            )
            .await?;
        let result: CommandCallResult = serde_json::from_value(response).map_err(|error| {
            LoomError::new(
                ErrorKind::ToolError,
                format!(
                    "extension command `{}` returned an invalid result: {error}",
                    self.spec.name
                ),
            )
        })?;
        Ok(CommandOutcome {
            output: result.output,
            output_mode: Some(self.spec.output_mode),
        })
    }
}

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
    async fn before_tool_call(
        &self,
        call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        if !self.supports("before_tool_call") {
            return Ok(HookDecision::Continue);
        }
        let payload = json!({
            "call_id": call.call_id,
            "tool_name": call.tool_name,
            "arguments": call.arguments,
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
        if let Some(arguments) = response.arguments {
            call.arguments = arguments;
        }
        parse_hook_decision(&response.decision, response.reason)
    }

    async fn after_tool_call(
        &self,
        call: &ToolCallContext,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        if !self.supports("after_tool_call") {
            return Ok(());
        }
        let payload = json!({
            "call_id": call.call_id,
            "tool_name": call.tool_name,
            "arguments": call.arguments,
            "result": serde_json::to_value(&*result).unwrap_or(Value::Null),
        });
        let value = self
            .call_hook("after_tool_call", payload, Some(&call.cancel))
            .await?;
        if let Some(replacement) = value.get("replace_result").filter(|v| !v.is_null()) {
            let parsed: ToolResult =
                serde_json::from_value(replacement.clone()).map_err(|error| {
                    LoomError::new(
                        ErrorKind::Upstream,
                        format!("invalid after_tool_call replacement result: {error}"),
                    )
                    .with_phase(ErrorPhase::Hook)
                })?;
            *result = parsed;
        }
        Ok(())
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
    ) -> Result<HookDecision, LoomError> {
        if !self.supports("before_provider_request") {
            return Ok(HookDecision::Continue);
        }
        let payload = serialize_model_request(request);
        let value = self
            .call_hook("before_provider_request", payload, Some(&request.cancel))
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
                Some(&request.cancel),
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
        let cancel = request.cancel.clone();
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

/// Exposes an extension-declared namespaced RPC method (`ext/<id>/<method>`).
pub(crate) struct RpcAbiServiceHandler {
    extension_id: String,
    method: String,
    required_capability: Option<String>,
    transport: RpcAsyncTransport,
}

impl RpcAbiServiceHandler {
    pub(crate) fn new(
        extension_id: String,
        method: String,
        required_capability: Option<String>,
        transport: RpcAsyncTransport,
    ) -> Self {
        Self {
            extension_id,
            method,
            required_capability,
            transport,
        }
    }
}

#[async_trait]
impl ServiceHandler for RpcAbiServiceHandler {
    fn service_name(&self) -> &str {
        &self.extension_id
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        self.required_capability.as_deref()
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let _guard = self
            .transport
            .enter_call_scope(&format!("rpc-method-{}", self.method), &call.scope);
        let params = json!({
            "method": self.method,
            "params": call.params,
            "scope": call.scope,
        });
        self.transport
            .request(
                "rpc/call",
                params,
                self.transport.request_timeout(),
                Some(&call.cancel),
                None,
            )
            .await
            .map_err(|error| ServiceError::Internal(error.message))
    }
}

fn parse_hook_decision(decision: &str, reason: Option<String>) -> Result<HookDecision, LoomError> {
    match decision {
        "" | "continue" => Ok(HookDecision::Continue),
        "deny" => Ok(HookDecision::Deny(
            reason.unwrap_or_else(|| "denied by RPC hook".to_string()),
        )),
        "ask" => {
            Ok(HookDecision::Ask(reason.unwrap_or_else(|| {
                "approval requested by RPC hook".to_string()
            })))
        }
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
