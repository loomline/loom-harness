//! Host-registered custom point handlers backed by an isolated Lua VM.

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, ErrorPhase, LoomError};
use loom_ext::abi::{AbiCustomPointHandler, AbiExecutionScope, CallLease};
use serde_json::Value as JsonValue;

use crate::convert::LuaReply;
use crate::isolated::vm::IsolatedVm;

pub(crate) struct IsolatedCustomPointHandler {
    vm: IsolatedVm,
    point: String,
    callback_key: String,
    bound_scope: Option<AbiExecutionScope>,
    bound_lease: Option<CallLease>,
}

impl IsolatedCustomPointHandler {
    pub(crate) fn new(
        vm: IsolatedVm,
        point: String,
        callback_key: String,
        bound_scope: Option<AbiExecutionScope>,
        bound_lease: Option<CallLease>,
    ) -> Self {
        Self {
            vm,
            point,
            callback_key,
            bound_scope,
            bound_lease,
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
impl AbiCustomPointHandler for IsolatedCustomPointHandler {
    async fn invoke(
        &self,
        payload: JsonValue,
        scope: &AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<JsonValue, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::new(
                ErrorKind::Cancelled,
                "custom point callback cancelled",
            ));
        }
        let effective_scope = self.bound_scope.clone().unwrap_or_else(|| scope.clone());
        let reply = self
            .vm
            .invoke_with_lease(
                self.callback_key.clone(),
                payload,
                effective_scope,
                self.bound_lease.clone(),
                cancel.clone(),
            )
            .await
            .map_err(|msg| {
                if cancel.is_cancelled() || msg == "extension callback cancelled" {
                    LoomError::new(ErrorKind::Cancelled, msg)
                } else {
                    self.vm
                        .record_error(format!("custom_point:{}: {msg}", self.point));
                    LoomError::new(
                        ErrorKind::Internal,
                        format!(
                            "extension custom point `{}` callback failed: {msg}",
                            self.point
                        ),
                    )
                    .with_phase(ErrorPhase::Hook)
                }
            })?;
        Ok(reply_to_json(reply))
    }
}
