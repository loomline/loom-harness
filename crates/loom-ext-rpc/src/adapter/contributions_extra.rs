//! RPC-backed `ModelProvider`, `AbiSessionMutationHandler`, and
//! `AbiCompactionHandler` contribution adapters.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ErrorKind, ErrorPhase, LoomError, Message, ModelEvent, ModelProvider,
    ModelRequest, ModelStream,
};
use loom_ext::abi::{
    AbiCompactionHandler, AbiCompactionRequest, AbiCompactionResult, AbiExecutionScope,
    AbiSessionMutationHandler, CallLease, SessionMutation, SessionMutationDecision,
    WireSessionMutationDecision,
};
use serde_json::{Value, json};

use crate::adapter::contributions_hooks::serialize_model_request;
use crate::adapter::transport::RpcAsyncTransport;

/// `ModelProvider` implementation forwarding requests over `provider/stream`.
pub(crate) struct RpcAbiProvider {
    name: String,
    transport: RpcAsyncTransport,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
    next_call_id: AtomicU64,
}

impl RpcAbiProvider {
    pub(crate) fn new(
        name: String,
        transport: RpcAsyncTransport,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Self {
        Self {
            name,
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
            name: self.name.clone(),
            transport: self.transport.clone(),
            bound_scope: Some(scope),
            bound_lease: lease,
            next_call_id: AtomicU64::new(1),
        }
    }
}

impl ModelProvider for RpcAbiProvider {
    fn name(&self) -> &str {
        &self.name
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let transport = self.transport.clone();
        let name = self.name.clone();
        let scope = self
            .bound_scope
            .clone()
            .unwrap_or_else(|| self.transport.current_scope());
        let lease = self.bound_lease.clone();
        let call_id = format!(
            "rpc-abi-provider-{}-{}",
            self.name,
            self.next_call_id.fetch_add(1, Ordering::SeqCst)
        );
        let cancel = request.attempt.cancel.clone();
        let req_json = serialize_model_request(&request);
        let (tx, rx) = futures::channel::mpsc::unbounded::<ModelEvent>();
        let emitted = Arc::new(AtomicUsize::new(0));
        let request_fut = async move {
            let _scope_guard = transport.enter_call_scope(&call_id, &scope);
            let _stream_guard = transport.register_provider_stream(
                call_id.clone(),
                tx.clone(),
                Arc::clone(&emitted),
            );
            let params = json!({
                "call_id": call_id,
                "provider": name,
                "request": req_json,
                "call_lease": lease,
                "scope": scope,
            });
            let response = match transport
                .request(
                    "provider/stream",
                    params,
                    transport.request_timeout(),
                    Some(&cancel),
                    Some(&call_id),
                )
                .await
            {
                Ok(value) => value,
                Err(error) => {
                    let _ = tx.unbounded_send(ModelEvent::Error(error));
                    return;
                }
            };
            let saw_incremental = emitted.load(Ordering::Acquire) > 0;
            if saw_incremental && is_empty_stream_ack(&response) {
                return;
            }
            for event in parse_provider_response(&name, response) {
                let _ = tx.unbounded_send(event);
            }
        };
        let request_stream = futures::stream::once(request_fut).filter_map(|()| async { None });
        futures::stream::select(rx, request_stream).boxed()
    }
}

fn is_empty_stream_ack(response: &Value) -> bool {
    match response {
        Value::Null => true,
        Value::Object(map) if map.is_empty() => true,
        Value::Object(map) => {
            if let Some(Value::Array(events)) = map.get("events") {
                return events.is_empty();
            }
            map.get("done").and_then(Value::as_bool) == Some(true)
                || map.get("streamed").and_then(Value::as_bool) == Some(true)
        }
        _ => false,
    }
}

fn parse_provider_response(name: &str, response: Value) -> Vec<ModelEvent> {
    if let Some(raw_events) = response.get("events") {
        return match serde_json::from_value::<Vec<ModelEvent>>(raw_events.clone()) {
            Ok(events) => events,
            Err(error) => vec![ModelEvent::Error(LoomError::provider(format!(
                "RPC provider `{name}` returned invalid `events`: {error}"
            )))],
        };
    }
    if let Some(raw_message) = response.get("message") {
        return match serde_json::from_value::<Message>(raw_message.clone()) {
            Ok(msg) => vec![ModelEvent::Message(msg)],
            Err(error) => vec![ModelEvent::Error(LoomError::provider(format!(
                "RPC provider `{name}` returned invalid `message`: {error}"
            )))],
        };
    }
    match serde_json::from_value::<ModelEvent>(response) {
        Ok(event) => vec![event],
        Err(error) => vec![ModelEvent::Error(LoomError::provider(format!(
            "RPC provider `{name}` returned invalid response: {error}"
        )))],
    }
}

/// `AbiSessionMutationHandler` forwarding checks over `session_mutation/before`.
pub(crate) struct RpcAbiSessionMutationHandler {
    transport: RpcAsyncTransport,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
    next_call_id: AtomicU64,
}

impl RpcAbiSessionMutationHandler {
    pub(crate) fn new(
        transport: RpcAsyncTransport,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Self {
        Self {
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
            transport: self.transport.clone(),
            bound_scope: Some(scope),
            bound_lease: lease,
            next_call_id: AtomicU64::new(1),
        }
    }
}

#[async_trait]
impl AbiSessionMutationHandler for RpcAbiSessionMutationHandler {
    async fn before_mutation(
        &self,
        mutation: &SessionMutation,
        scope: &AbiExecutionScope,
    ) -> Result<SessionMutationDecision, LoomError> {
        let effective_scope = self.bound_scope.clone().unwrap_or_else(|| scope.clone());
        let call_id = format!(
            "rpc-abi-mutation-{}",
            self.next_call_id.fetch_add(1, Ordering::SeqCst)
        );
        let _guard = self.transport.enter_call_scope(&call_id, &effective_scope);
        let params = json!({
            "call_id": call_id,
            "mutation": mutation,
            "call_lease": self.bound_lease,
            "scope": effective_scope,
        });
        let response = self
            .transport
            .request(
                "session_mutation/before",
                params,
                self.transport.request_timeout(),
                None,
                Some(&call_id),
            )
            .await?;
        if response.is_null() {
            return Ok(SessionMutationDecision::Continue);
        }
        let wire: WireSessionMutationDecision =
            serde_json::from_value(response).map_err(|error| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("invalid WireSessionMutationDecision: {error}"),
                )
                .with_phase(ErrorPhase::Hook)
            })?;
        if let WireSessionMutationDecision::Veto { ref reason } = wire
            && reason.is_empty()
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "invalid session mutation veto: `reason` must not be empty",
            )
            .with_phase(ErrorPhase::Hook));
        }
        Ok(wire.into_decision())
    }
}

/// `AbiCompactionHandler` forwarding compaction requests over `compaction/run`.
pub(crate) struct RpcAbiCompactionHandler {
    transport: RpcAsyncTransport,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
    next_call_id: AtomicU64,
}

impl RpcAbiCompactionHandler {
    pub(crate) fn new(
        transport: RpcAsyncTransport,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Self {
        Self {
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
            transport: self.transport.clone(),
            bound_scope: Some(scope),
            bound_lease: lease,
            next_call_id: AtomicU64::new(1),
        }
    }
}

#[async_trait]
impl AbiCompactionHandler for RpcAbiCompactionHandler {
    async fn compact(
        &self,
        request: AbiCompactionRequest,
        scope: &AbiExecutionScope,
        cancel: &CancellationToken,
    ) -> Result<AbiCompactionResult, LoomError> {
        let effective_scope = self.bound_scope.clone().unwrap_or_else(|| scope.clone());
        let call_id = format!(
            "rpc-abi-compact-{}",
            self.next_call_id.fetch_add(1, Ordering::SeqCst)
        );
        let _guard = self.transport.enter_call_scope(&call_id, &effective_scope);
        let params = json!({
            "call_id": call_id,
            "request": request,
            "call_lease": self.bound_lease,
            "scope": effective_scope,
        });
        let response = self
            .transport
            .request(
                "compaction/run",
                params,
                self.transport.request_timeout(),
                Some(cancel),
                Some(&call_id),
            )
            .await?;
        serde_json::from_value(response).map_err(|error| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("invalid AbiCompactionResult response: {error}"),
            )
            .with_phase(ErrorPhase::Protocol)
        })
    }
}
