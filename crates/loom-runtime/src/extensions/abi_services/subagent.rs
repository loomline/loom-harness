//! Subagent control ABI service (`subagent`) backed by an injectable
//! [`SubagentControlPort`].

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use loom_ext::abi::{
    AbiExecutionScope, SERVICE_SUBAGENT, SUBAGENT_CONTROL, ServiceCall, ServiceError,
    ServiceHandler,
};
use serde_json::Value;

/// Host-supplied port implementing subagent lifecycle control operations
/// exposed through [`SERVICE_SUBAGENT`].
#[async_trait]
pub trait SubagentControlPort: Send + Sync {
    async fn spawn(&self, scope: &AbiExecutionScope, params: Value) -> Result<Value, ServiceError>;

    async fn send_message(
        &self,
        scope: &AbiExecutionScope,
        params: Value,
    ) -> Result<Value, ServiceError>;

    async fn stop(&self, scope: &AbiExecutionScope, params: Value) -> Result<Value, ServiceError>;

    async fn list(&self, scope: &AbiExecutionScope, params: Value) -> Result<Value, ServiceError>;

    async fn status(&self, scope: &AbiExecutionScope, params: Value)
    -> Result<Value, ServiceError>;

    async fn switch_model(
        &self,
        scope: &AbiExecutionScope,
        params: Value,
    ) -> Result<Value, ServiceError>;

    async fn wake(&self, scope: &AbiExecutionScope, params: Value) -> Result<Value, ServiceError>;
}

/// Host [`ServiceHandler`] implementing `SERVICE_SUBAGENT`.
///
/// Fails closed with [`ServiceError::ServiceUnavailable`] when no
/// [`SubagentControlPort`] is attached.
pub struct RuntimeSubagentService {
    port: RwLock<Option<Arc<dyn SubagentControlPort>>>,
}

impl RuntimeSubagentService {
    pub fn new() -> Self {
        Self {
            port: RwLock::new(None),
        }
    }

    pub fn with_port(port: Arc<dyn SubagentControlPort>) -> Self {
        Self {
            port: RwLock::new(Some(port)),
        }
    }

    pub fn set_port(&self, port: Option<Arc<dyn SubagentControlPort>>) {
        *self.port.write().unwrap_or_else(|e| e.into_inner()) = port;
    }

    pub fn has_port(&self) -> bool {
        self.port
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

impl Default for RuntimeSubagentService {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ServiceHandler for RuntimeSubagentService {
    fn service_name(&self) -> &str {
        SERVICE_SUBAGENT
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        Some(SUBAGENT_CONTROL)
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let port = self
            .port
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| ServiceError::ServiceUnavailable {
                service: SERVICE_SUBAGENT.to_string(),
            })?;
        match call.method.as_str() {
            "spawn" => port.spawn(&call.scope, call.params).await,
            "send_message" => port.send_message(&call.scope, call.params).await,
            "stop" => port.stop(&call.scope, call.params).await,
            "list" => port.list(&call.scope, call.params).await,
            "status" => port.status(&call.scope, call.params).await,
            "switch_model" => port.switch_model(&call.scope, call.params).await,
            "wake" => port.wake(&call.scope, call.params).await,
            other => Err(ServiceError::NotFound(format!(
                "unknown subagent method `{other}`"
            ))),
        }
    }
}
