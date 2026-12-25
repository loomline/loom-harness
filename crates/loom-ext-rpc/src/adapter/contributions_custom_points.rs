//! Host-registered custom point handler adapter backed by [`RpcAsyncTransport`].

use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_ext::abi::{AbiCustomPointHandler, AbiExecutionScope, CallLease};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::transport::RpcAsyncTransport;

/// Wire parameters sent to an out-of-process RPC extension on
/// `custom_point/call`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomPointCallParams {
    pub call_id: String,
    pub point: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_id: Option<String>,
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    pub scope: AbiExecutionScope,
}

/// [`AbiCustomPointHandler`] bridging calls over JSON-RPC `custom_point/call`.
pub(crate) struct RpcAbiCustomPointHandler {
    transport: RpcAsyncTransport,
    point: String,
    handler_id: Option<String>,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
    next_call_id: AtomicU64,
}

impl RpcAbiCustomPointHandler {
    pub(crate) fn new(
        transport: RpcAsyncTransport,
        point: String,
        handler_id: Option<String>,
        bound_scope: Option<AbiExecutionScope>,
    ) -> Self {
        Self {
            transport,
            point,
            handler_id,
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
            point: self.point.clone(),
            handler_id: self.handler_id.clone(),
            bound_scope: Some(scope),
            bound_lease: lease,
            next_call_id: AtomicU64::new(1),
        }
    }

    fn next_call_id(&self) -> String {
        format!(
            "rpc-abi-custom-{}-{}",
            self.point,
            self.next_call_id.fetch_add(1, Ordering::SeqCst)
        )
    }
}

#[async_trait]
impl AbiCustomPointHandler for RpcAbiCustomPointHandler {
    async fn invoke(
        &self,
        payload: Value,
        scope: &AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<Value, LoomError> {
        let effective_scope = self.bound_scope.clone().unwrap_or_else(|| scope.clone());
        let call_id = self.next_call_id();
        let _scope_guard = self.transport.enter_call_scope(&call_id, &effective_scope);
        let timeout = self.transport.request_timeout();
        let params = CustomPointCallParams {
            call_id: call_id.clone(),
            point: self.point.clone(),
            handler_id: self.handler_id.clone(),
            payload,
            timeout_ms: Some(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX)),
            call_lease: self.bound_lease.clone(),
            scope: effective_scope,
        };
        let params = serde_json::to_value(params).map_err(|error| {
            LoomError::new(
                ErrorKind::Internal,
                format!(
                    "failed to serialize custom point `{}` params: {error}",
                    self.point
                ),
            )
        })?;
        self.transport
            .request(
                "custom_point/call",
                params,
                timeout,
                Some(&cancel),
                Some(&call_id),
            )
            .await
    }
}
