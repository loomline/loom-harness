//! Namespaced `ext/<id>/<method>` RPC service handler backed by an isolated
//! per-extension Lua VM.

use async_trait::async_trait;
use loom_ext::abi::{ServiceCall, ServiceError, ServiceHandler};
use serde_json::Value as JsonValue;

use crate::convert::LuaReply;
use crate::isolated::vm::IsolatedVm;

pub(crate) struct IsolatedRpcHandler {
    vm: IsolatedVm,
    extension_id: String,
    method: String,
    required_capability: Option<String>,
    callback_key: String,
}

impl IsolatedRpcHandler {
    pub(crate) fn new(
        vm: IsolatedVm,
        extension_id: String,
        method: String,
        required_capability: Option<String>,
        callback_key: String,
    ) -> Self {
        Self {
            vm,
            extension_id,
            method,
            required_capability,
            callback_key,
        }
    }
}

fn reply_to_json(reply: LuaReply) -> JsonValue {
    match reply {
        LuaReply::Nil => JsonValue::Null,
        LuaReply::Bool(b) => JsonValue::Bool(b),
        LuaReply::Number(n) => JsonValue::Number(n),
        LuaReply::String(s) => JsonValue::String(s),
        LuaReply::Table(value) => value,
    }
}

#[async_trait]
impl ServiceHandler for IsolatedRpcHandler {
    fn service_name(&self) -> &str {
        &self.extension_id
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        self.required_capability.as_deref()
    }

    async fn invoke(&self, call: ServiceCall) -> Result<JsonValue, ServiceError> {
        if call.cancel.is_cancelled() {
            return Err(ServiceError::Cancelled);
        }
        // Forwarding `call.lease` into `invoke_with_lease` keeps the host's
        // authoritative lease active while `IsolatedVm`'s router pump allows
        // nested host service calls without deadlocking the VM thread.
        let reply = self
            .vm
            .invoke_with_lease(
                self.callback_key.clone(),
                call.params,
                call.scope,
                call.lease,
                call.cancel.clone(),
            )
            .await
            .map_err(|msg| {
                if call.cancel.is_cancelled() || msg == "extension callback cancelled" {
                    ServiceError::Cancelled
                } else {
                    self.vm.record_error(format!("rpc:{}: {msg}", self.method));
                    ServiceError::Internal(format!(
                        "extension rpc method `{}` failed: {msg}",
                        self.method
                    ))
                }
            })?;
        Ok(reply_to_json(reply))
    }
}
