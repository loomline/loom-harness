//! ABI middleware adapter (`model_call` and pre-call `tool_call`) backed by
//! [`RpcAsyncTransport`].
//!
//! `compaction` and `system_prompt` middleware are host-only (in-process Rust)
//! and rejected at RPC initialize handshake. Both `model_call` and `tool_call`
//! enforce the canonical serde decision enums from `loom_ext::abi::wire`.

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ErrorPhase, LoomError, Middleware, MiddlewareContext, ModelEvent, ModelRequest,
    ModelStream, Next, ToolCallContext, ToolResult,
};
use loom_ext::abi::{
    AbiExecutionScope, CallLease, ModelCallDecision, ToolCallDecision, decode_model_call_decision,
    decode_tool_call_decision, encode_model_request,
};
use serde_json::Value;

use crate::adapter::protocol::{MiddlewareModelCallParams, MiddlewareToolCallParams};
use crate::adapter::transport::RpcAsyncTransport;

/// `loom_core::Middleware` wrapper delegating `model_call` and pre-call
/// `tool_call` over JSON-RPC.
pub(crate) struct RpcAbiMiddleware {
    id: String,
    transport: RpcAsyncTransport,
    bound_scope: AbiExecutionScope,
    bound_lease: Option<CallLease>,
}

impl RpcAbiMiddleware {
    pub(crate) fn new(
        id: String,
        transport: RpcAsyncTransport,
        bound_scope: AbiExecutionScope,
    ) -> Self {
        Self {
            id,
            transport,
            bound_scope,
            bound_lease: None,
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
            bound_scope: scope,
            bound_lease: lease,
        }
    }

    fn next_call_id(&self, point: &str) -> String {
        format!(
            "rpc-abi-mw-{}-{point}-{}",
            self.id,
            self.transport.next_call_id()
        )
    }

    fn timeout_ms(&self) -> u64 {
        u64::try_from(self.transport.request_timeout().as_millis()).unwrap_or(u64::MAX)
    }
}

#[async_trait]
impl Middleware for RpcAbiMiddleware {
    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        let scope = self.bound_scope.clone();
        let call_id = self.next_call_id("model_call");
        let _scope_guard =
            self.transport
                .enter_call_scope(&call_id, &scope, self.bound_lease.as_ref());
        let timeout = self.transport.request_timeout();
        let request_payload = match encode_model_request(&request) {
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
        let params = MiddlewareModelCallParams {
            call_id: call_id.clone(),
            middleware_id: self.id.clone(),
            phase: "request".to_string(),
            request: Some(request_payload),
            message: None,
            timeout_ms: Some(self.timeout_ms()),
            call_lease: self.bound_lease.clone(),
            execution: None,
            scope,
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
        if response.is_null() {
            return match next.call(request).await {
                Ok(stream) => stream,
                Err(error) => single_error_stream(error),
            };
        }
        match parse_model_decision(&self.id, response, request) {
            Ok(ModelOutcome::Proceed(req)) => match next.call(*req).await {
                Ok(stream) => stream,
                Err(error) => single_error_stream(error),
            },
            Ok(ModelOutcome::Stream(stream)) => stream,
            Err(stream) => stream,
        }
    }

    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        call: ToolCallContext,
        next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        let scope = self.bound_scope.clone();
        let call_id = self.next_call_id("tool_call");
        let _scope_guard =
            self.transport
                .enter_call_scope(&call_id, &scope, self.bound_lease.as_ref());
        let timeout = self.transport.request_timeout();
        let params = MiddlewareToolCallParams {
            call_id: call_id.clone(),
            middleware_id: self.id.clone(),
            tool_call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            arguments: call.arguments().clone(),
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
        if response.is_null() {
            return match next.call(call).await {
                Ok(result) => result,
                Err(error) => ToolResult::with_error(error.clone(), error.message),
            };
        }
        let decision = match decode_tool_call_decision(response, &self.id) {
            Ok(decision) => decision,
            Err(err) => return ToolResult::with_error(err.clone(), err.message),
        };
        match decision {
            ToolCallDecision::Proceed => match next.call(call).await {
                Ok(result) => result,
                Err(error) => ToolResult::with_error(error.clone(), error.message),
            },
            ToolCallDecision::ShortCircuit { result } => result.into_tool_result(),
            ToolCallDecision::Error { error } => {
                let err = error.to_loom_error(ErrorPhase::Middleware);
                ToolResult::with_error(err.clone(), err.message)
            }
        }
    }
}

enum ModelOutcome {
    Proceed(Box<ModelRequest>),
    Stream(ModelStream),
}

fn parse_model_decision(
    id: &str,
    response: Value,
    mut request: ModelRequest,
) -> Result<ModelOutcome, ModelStream> {
    let decision = decode_model_call_decision(response, id).map_err(single_error_stream)?;
    match decision {
        ModelCallDecision::Proceed { request: patch } => {
            if let Some(patch) = patch {
                patch.apply_to(&mut request);
            }
            Ok(ModelOutcome::Proceed(Box::new(request)))
        }
        ModelCallDecision::ShortCircuit { message } => Ok(ModelOutcome::Stream(Box::pin(
            futures::stream::once(async move { ModelEvent::Message(message) }),
        ))),
        ModelCallDecision::Error { error } => Err(single_error_stream(
            error.to_loom_error(ErrorPhase::Middleware),
        )),
        ModelCallDecision::Accept | ModelCallDecision::Replace { .. } => {
            unreachable!("validated by decode_model_call_decision")
        }
    }
}

fn single_error_stream(error: LoomError) -> ModelStream {
    Box::pin(futures::stream::once(
        async move { ModelEvent::Error(error) },
    ))
}
