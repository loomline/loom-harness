//! ABI middleware adapter (`model_call`, pre-call `tool_call`, `compaction`,
//! and `system_prompt`) backed by [`RpcAsyncTransport`].

use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CompactionNext, ErrorKind, ErrorPhase, LoomError, Message, Middleware, ModelCallNext,
    ModelEvent, ModelRequest, ModelStream, PromptSection, SystemPrompt, SystemPromptNext,
    ToolCallContext, ToolCallNext, ToolResult,
};
use loom_ext::abi::{
    AbiExecutionScope, CallLease, ModelCallDecision, ModelRequestPatch, ToolCallDecision,
};
use serde_json::Value;

use crate::adapter::contributions_hooks::serialize_model_request;
use crate::adapter::protocol::{
    MiddlewareCompactionParams, MiddlewareModelCallParams, MiddlewareModelCallResponse,
    MiddlewareSystemPromptParams, MiddlewareToolCallParams,
};
use crate::adapter::transport::RpcAsyncTransport;

/// `loom_core::Middleware` wrapper delegating `model_call` and pre-call
/// `tool_call` over JSON-RPC.
pub(crate) struct RpcAbiMiddleware {
    id: String,
    transport: RpcAsyncTransport,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
    next_call_id: AtomicU64,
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
            bound_lease: None,
            next_call_id: AtomicU64::new(1),
        }
    }

    pub(crate) fn with_scope_and_lease(
        &self,
        scope: AbiExecutionScope,
        lease: Option<CallLease>,
    ) -> Self {
        Self {
            id: self.id.clone(),
            transport: self.transport.clone(),
            bound_scope: Some(scope),
            bound_lease: lease,
            next_call_id: AtomicU64::new(1),
        }
    }

    fn next_call_id(&self, point: &str) -> String {
        format!(
            "rpc-abi-mw-{}-{point}-{}",
            self.id,
            self.next_call_id.fetch_add(1, Ordering::SeqCst)
        )
    }

    fn timeout_ms(&self) -> u64 {
        u64::try_from(self.transport.request_timeout().as_millis()).unwrap_or(u64::MAX)
    }
}

#[async_trait]
impl Middleware for RpcAbiMiddleware {
    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        let scope = self
            .bound_scope
            .clone()
            .unwrap_or_else(|| self.transport.current_scope());
        let call_id = self.next_call_id("model_call");
        let _scope_guard = self.transport.enter_call_scope(&call_id, &scope);
        let timeout = self.transport.request_timeout();
        let params = MiddlewareModelCallParams {
            call_id: call_id.clone(),
            middleware_id: self.id.clone(),
            phase: "request".to_string(),
            request: Some(serialize_model_request(&request)),
            message: None,
            timeout_ms: Some(self.timeout_ms()),
            call_lease: self.bound_lease.clone(),
            execution: None,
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
                timeout,
                Some(&request.attempt.cancel),
                Some(&call_id),
            )
            .await
        {
            Ok(value) => value,
            Err(error) => return single_error_stream(error),
        };

        // Shared serde `ModelCallDecision` wire format.
        let is_shared_decision =
            response
                .get("action")
                .and_then(Value::as_str)
                .is_some_and(|action| {
                    matches!(action, "proceed" | "accept" | "replace" | "short_circuit")
                        || (action == "error" && response.get("error").is_some())
                });
        let (wrap_response, request) = if is_shared_decision {
            let wrap = response
                .get("wrap_response")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            match parse_shared_model_decision(&self.id, response, request) {
                Ok(SharedModelOutcome::Proceed(req)) => (wrap, *req),
                Ok(SharedModelOutcome::Stream(stream)) => return stream,
                Err(stream) => return stream,
            }
        } else {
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
                        && let Err(error) = apply_legacy_request_patch(&mut request, &patch)
                    {
                        return single_error_stream(error);
                    }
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
            (parsed.wrap_response, request)
        };

        let cancel = request.attempt.cancel.clone();
        let downstream = next(request).await;
        if !wrap_response {
            return downstream;
        }
        wrap_model_response_stream(
            downstream,
            self.transport.clone(),
            self.id.clone(),
            scope,
            self.bound_lease.clone(),
            cancel,
            format!("{call_id}-resp"),
        )
    }

    async fn tool_call(&self, call: ToolCallContext, next: ToolCallNext) -> ToolResult {
        let scope = self
            .bound_scope
            .clone()
            .unwrap_or_else(|| self.transport.current_scope());
        let call_id = self.next_call_id("tool_call");
        let _scope_guard = self.transport.enter_call_scope(&call_id, &scope);
        let timeout = self.transport.request_timeout();
        let params = MiddlewareToolCallParams {
            call_id: call_id.clone(),
            middleware_id: self.id.clone(),
            tool_call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            arguments: call.arguments.clone(),
            timeout_ms: Some(self.timeout_ms()),
            call_lease: self.bound_lease.clone(),
            execution: None,
            scope,
        };
        let params = match serde_json::to_value(params) {
            Ok(value) => value,
            Err(error) => {
                let err = LoomError::new(
                    ErrorKind::Internal,
                    format!(
                        "failed to serialize tool_call middleware `{}` request: {error}",
                        self.id
                    ),
                )
                .with_phase(ErrorPhase::Middleware);
                return ToolResult::with_error(err.clone(), err.message);
            }
        };
        let response = match self
            .transport
            .request(
                "middleware/tool_call",
                params,
                timeout,
                Some(&call.cancel),
                Some(&call_id),
            )
            .await
        {
            Ok(value) => value,
            Err(error) => {
                let error = if error.phase.is_none() {
                    error.with_phase(ErrorPhase::Middleware)
                } else {
                    error
                };
                return ToolResult::with_error(error.clone(), error.message);
            }
        };
        if let Some(obj) = response.as_object()
            && (obj.contains_key("arguments") || obj.contains_key("tool_name"))
        {
            let err = LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "middleware `{}` cannot rewrite approved tool arguments; use tool.before hook",
                    self.id
                ),
            )
            .with_phase(ErrorPhase::Protocol);
            return ToolResult::with_error(err.clone(), err.message);
        }
        let decision: ToolCallDecision = match serde_json::from_value(response) {
            Ok(decision) => decision,
            Err(error) => {
                let err = LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "invalid tool_call middleware `{}` decision: {error}",
                        self.id
                    ),
                )
                .with_phase(ErrorPhase::Middleware);
                return ToolResult::with_error(err.clone(), err.message);
            }
        };
        match decision {
            ToolCallDecision::Proceed => next(call).await,
            ToolCallDecision::ShortCircuit { result } => result.into_tool_result(),
            ToolCallDecision::Error { error } => {
                let err = error.to_loom_error(ErrorPhase::Middleware);
                ToolResult::with_error(err.clone(), err.message)
            }
        }
    }

    async fn compaction(
        &self,
        messages: Vec<Message>,
        next: CompactionNext,
    ) -> Result<String, LoomError> {
        let scope = self
            .bound_scope
            .clone()
            .unwrap_or_else(|| self.transport.current_scope());
        let call_id = self.next_call_id("compaction");
        let _scope_guard = self.transport.enter_call_scope(&call_id, &scope);
        let timeout = self.transport.request_timeout();
        let serialized = serde_json::to_value(&messages).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize compaction messages: {error}"),
            )
            .with_phase(ErrorPhase::Middleware)
        })?;
        let params = MiddlewareCompactionParams {
            call_id: call_id.clone(),
            middleware_id: self.id.clone(),
            messages: serialized,
            timeout_ms: Some(self.timeout_ms()),
            call_lease: self.bound_lease.clone(),
            execution: None,
            scope,
        };
        let params = serde_json::to_value(params).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize compaction middleware request: {error}"),
            )
            .with_phase(ErrorPhase::Middleware)
        })?;
        let response = self
            .transport
            .request(
                "middleware/compaction",
                params,
                timeout,
                None,
                Some(&call_id),
            )
            .await?;
        if response.is_null() {
            return next(messages).await;
        }
        let Value::Object(map) = response else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "invalid compaction middleware `{}` response: expected object or null",
                    self.id
                ),
            )
            .with_phase(ErrorPhase::Middleware));
        };
        if let Some(result) = map.get("result") {
            let text = result.as_str().ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "invalid compaction middleware `{}` `result`: expected string",
                        self.id
                    ),
                )
                .with_phase(ErrorPhase::Middleware)
            })?;
            return Ok(text.to_string());
        }
        if let Some(raw_messages) = map.get("messages") {
            let parsed: Vec<Message> =
                serde_json::from_value(raw_messages.clone()).map_err(|error| {
                    LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!(
                            "invalid compaction middleware `{}` `messages`: {error}",
                            self.id
                        ),
                    )
                    .with_phase(ErrorPhase::Middleware)
                })?;
            return next(parsed).await;
        }
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "compaction middleware `{}` must return `messages` or `result`",
                self.id
            ),
        )
        .with_phase(ErrorPhase::Middleware))
    }

    async fn system_prompt(
        &self,
        prompt: SystemPrompt,
        next: SystemPromptNext,
    ) -> Result<SystemPrompt, LoomError> {
        let scope = self
            .bound_scope
            .clone()
            .unwrap_or_else(|| self.transport.current_scope());
        let call_id = self.next_call_id("system_prompt");
        let _scope_guard = self.transport.enter_call_scope(&call_id, &scope);
        let timeout = self.transport.request_timeout();
        let sections = serde_json::to_value(&prompt.sections).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize system_prompt sections: {error}"),
            )
            .with_phase(ErrorPhase::Middleware)
        })?;
        let params = MiddlewareSystemPromptParams {
            call_id: call_id.clone(),
            middleware_id: self.id.clone(),
            sections,
            prompt: prompt.render(),
            timeout_ms: Some(self.timeout_ms()),
            call_lease: self.bound_lease.clone(),
            execution: None,
            scope,
        };
        let params = serde_json::to_value(params).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!("failed to serialize system_prompt middleware request: {error}"),
            )
            .with_phase(ErrorPhase::Middleware)
        })?;
        let response = self
            .transport
            .request(
                "middleware/system_prompt",
                params,
                timeout,
                None,
                Some(&call_id),
            )
            .await?;
        if response.is_null() {
            return next(prompt).await;
        }
        let Value::Object(map) = response else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "invalid system_prompt middleware `{}` response: expected object or null",
                    self.id
                ),
            )
            .with_phase(ErrorPhase::Middleware));
        };
        let Some(raw_sections) = map.get("sections") else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "system_prompt middleware `{}` response missing `sections`",
                    self.id
                ),
            )
            .with_phase(ErrorPhase::Middleware));
        };
        let parsed: Vec<PromptSection> =
            serde_json::from_value(raw_sections.clone()).map_err(|error| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "invalid system_prompt middleware `{}` `sections`: {error}",
                        self.id
                    ),
                )
                .with_phase(ErrorPhase::Middleware)
            })?;
        next(SystemPrompt { sections: parsed }).await
    }
}

enum SharedModelOutcome {
    Proceed(Box<ModelRequest>),
    Stream(ModelStream),
}

fn parse_shared_model_decision(
    id: &str,
    response: Value,
    mut request: ModelRequest,
) -> Result<SharedModelOutcome, ModelStream> {
    let decision: ModelCallDecision = match serde_json::from_value(response) {
        Ok(decision) => decision,
        Err(error) => {
            return Err(single_error_stream(
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("invalid middleware `{id}` ModelCallDecision: {error}"),
                )
                .with_phase(ErrorPhase::Middleware),
            ));
        }
    };
    match decision {
        ModelCallDecision::Proceed { request: patch } => {
            if let Some(patch) = patch {
                apply_model_request_patch(&mut request, patch);
            }
            Ok(SharedModelOutcome::Proceed(Box::new(request)))
        }
        ModelCallDecision::ShortCircuit { message } => Ok(SharedModelOutcome::Stream(Box::pin(
            futures::stream::once(async move { ModelEvent::Message(message) }),
        ))),
        ModelCallDecision::Error { error } => Err(single_error_stream(
            error.to_loom_error(ErrorPhase::Middleware),
        )),
        ModelCallDecision::Accept | ModelCallDecision::Replace { .. } => Err(single_error_stream(
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("middleware `{id}` returned response-phase decision in request phase"),
            )
            .with_phase(ErrorPhase::Middleware),
        )),
    }
}

fn wrap_model_response_stream(
    downstream: ModelStream,
    transport: RpcAsyncTransport,
    id: String,
    scope: AbiExecutionScope,
    bound_lease: Option<CallLease>,
    cancel: loom_core::CancellationToken,
    resp_call_id: String,
) -> ModelStream {
    let mapped = downstream.then(move |event| {
        let transport = transport.clone();
        let id = id.clone();
        let scope = scope.clone();
        let bound_lease = bound_lease.clone();
        let cancel = cancel.clone();
        let resp_call_id = resp_call_id.clone();
        async move {
            let ModelEvent::Message(message) = event else {
                return event;
            };
            let _scope_guard = transport.enter_call_scope(&resp_call_id, &scope);
            let timeout = transport.request_timeout();
            let params = MiddlewareModelCallParams {
                call_id: resp_call_id.clone(),
                middleware_id: id.clone(),
                phase: "response".to_string(),
                request: None,
                message: serde_json::to_value(&message).ok(),
                timeout_ms: Some(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
                call_lease: bound_lease,
                execution: None,
                scope,
            };
            let Ok(params) = serde_json::to_value(params) else {
                return ModelEvent::Message(message);
            };
            match transport
                .request(
                    "middleware/model_call",
                    params,
                    timeout,
                    Some(&cancel),
                    Some(&resp_call_id),
                )
                .await
            {
                Ok(value) => parse_model_response_decision(&id, value, message),
                Err(error) => ModelEvent::Error(error),
            }
        }
    });
    Box::pin(mapped)
}

fn parse_model_response_decision(id: &str, value: Value, original: Message) -> ModelEvent {
    if let Some(action) = value.get("action").and_then(Value::as_str)
        && (matches!(action, "accept" | "replace")
            || (action == "error" && value.get("error").is_some()))
    {
        return match serde_json::from_value::<ModelCallDecision>(value) {
            Ok(ModelCallDecision::Accept) => ModelEvent::Message(original),
            Ok(ModelCallDecision::Replace { message }) => ModelEvent::Message(message),
            Ok(ModelCallDecision::Error { error }) => {
                ModelEvent::Error(error.to_loom_error(ErrorPhase::Middleware))
            }
            Ok(_) => ModelEvent::Message(original),
            Err(error) => ModelEvent::Error(
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("invalid middleware `{id}` response ModelCallDecision: {error}"),
                )
                .with_phase(ErrorPhase::Middleware),
            ),
        };
    }
    if let Some(raw) = value.get("message").filter(|v| !v.is_null()) {
        match serde_json::from_value::<Message>(raw.clone()) {
            Ok(updated) => ModelEvent::Message(updated),
            Err(error) => ModelEvent::Error(
                LoomError::new(
                    ErrorKind::Upstream,
                    format!("invalid middleware `{id}` response message: {error}"),
                )
                .with_phase(ErrorPhase::Protocol),
            ),
        }
    } else {
        ModelEvent::Message(original)
    }
}

fn apply_model_request_patch(request: &mut ModelRequest, patch: ModelRequestPatch) {
    if let Some(model) = patch.model {
        request.model = model;
    }
    if let Some(system) = patch.system {
        request.system = Some(system);
    }
    if let Some(messages) = patch.messages {
        request.messages = messages;
    }
    if let Some(tools) = patch.tools {
        request.tools = tools;
    }
    if let Some(params) = patch.params {
        request.params = params;
    }
}

fn apply_legacy_request_patch(request: &mut ModelRequest, patch: &Value) -> Result<(), LoomError> {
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
