//! `SettledHandler` adapter for Lua `agent_settled` callbacks.

use async_trait::async_trait;
use loom_core::{ErrorKind, ErrorPhase, LoomError};
use loom_ext::{ExtensionContext, ExtensionEvent, RuntimeInputRequest, SettledHandler};
use serde_json::Value as JsonValue;

use crate::actor::ActorHandle;
use crate::bridge::parse_settled_decision;
use crate::event_payload::flatten_event_scope;

pub(crate) struct LuaSettledHandler {
    pub(crate) actor: ActorHandle,
    pub(crate) callback_key: String,
}

impl LuaSettledHandler {
    fn fail(&self, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.actor
            .record_error("hook:agent_settled", message.clone());
        LoomError::new(
            ErrorKind::Internal,
            format!("extension hook `agent_settled` failed: {message}"),
        )
        .with_phase(ErrorPhase::Hook)
    }
}

#[async_trait]
impl SettledHandler for LuaSettledHandler {
    async fn on_settled(
        &self,
        event: &ExtensionEvent,
        ctx: &ExtensionContext,
    ) -> Result<Option<RuntimeInputRequest>, LoomError> {
        let mut json = serde_json::to_value(event)
            .map_err(|error| self.fail(format!("failed to serialize settled event: {error}")))?;
        if let JsonValue::Object(map) = &mut json {
            map.insert(
                "type".to_string(),
                JsonValue::String("agent_settled".to_string()),
            );
            flatten_event_scope(map);
        }
        let callback_ctx = match event {
            ExtensionEvent::AgentSettled { scope, .. } => ctx.scoped(scope.clone()),
            _ => ctx.clone(),
        };
        let result = self
            .actor
            .invoke(self.callback_key.clone(), json, callback_ctx.clone())
            .await;
        callback_ctx.flush_runtime_inputs();
        let reply = result.map_err(|message| self.fail(message))?;
        parse_settled_decision(reply).map_err(|message| self.fail(message))
    }
}
