//! `SessionMutationHandler` adapter for Lua session lifecycle hooks.

use async_trait::async_trait;
use loom_core::{ErrorKind, ErrorPhase, LoomError};
use loom_ext::{
    ExtensionContext, SessionMutation, SessionMutationDecision, SessionMutationHandler,
};
use serde_json::Value as JsonValue;

use crate::actor::ActorHandle;
use crate::convert::{LuaReply, json_type_name};
use crate::registrations::SessionMutationHook;

pub(crate) struct LuaSessionMutationHandler {
    pub(crate) actor: ActorHandle,
    pub(crate) hook: SessionMutationHook,
    pub(crate) event_name: String,
    pub(crate) callback_key: String,
}

impl LuaSessionMutationHandler {
    fn fail(&self, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.actor
            .record_error(format!("hook:{}", self.event_name), message.clone());
        LoomError::new(
            ErrorKind::Internal,
            format!("extension hook `{}` failed: {message}", self.event_name),
        )
        .with_phase(ErrorPhase::Hook)
    }

    fn event_json(&self, mutation: &SessionMutation) -> Result<JsonValue, String> {
        let mut value = serde_json::to_value(mutation)
            .map_err(|error| format!("failed to serialize session mutation: {error}"))?;
        if let JsonValue::Object(map) = &mut value {
            map.insert(
                "type".to_string(),
                JsonValue::String(self.event_name.clone()),
            );
        }
        Ok(value)
    }
}

#[async_trait]
impl SessionMutationHandler for LuaSessionMutationHandler {
    async fn before_mutation(
        &self,
        mutation: &SessionMutation,
        ctx: &ExtensionContext,
    ) -> Result<SessionMutationDecision, LoomError> {
        if !self.hook.matches(mutation) {
            return Ok(SessionMutationDecision::Continue);
        }
        let json = self
            .event_json(mutation)
            .map_err(|message| self.fail(message))?;
        let result = self
            .actor
            .invoke(self.callback_key.clone(), json, ctx.clone())
            .await;
        ctx.flush_runtime_inputs();
        let reply = result.map_err(|message| self.fail(message))?;
        parse_session_mutation_decision(reply).map_err(|message| self.fail(message))
    }
}

fn veto_reason(map: &serde_json::Map<String, JsonValue>, what: &str) -> Result<String, String> {
    match map.get("reason") {
        Some(JsonValue::String(reason)) if !reason.is_empty() => Ok(reason.clone()),
        Some(JsonValue::String(_)) => Err(format!(
            "invalid session mutation veto: `{what}` reason must not be empty"
        )),
        Some(other) => Err(format!(
            "invalid session mutation veto: `{what}` reason must be a non-empty string, got {}",
            json_type_name(other)
        )),
        None => Err("invalid session mutation veto: missing required field `reason`".to_string()),
    }
}

/// Parses a Lua session mutation hook return value. Unknown or malformed
/// shapes fail closed so a broken hook can never silently allow a mutation.
pub(crate) fn parse_session_mutation_decision(
    reply: LuaReply,
) -> Result<SessionMutationDecision, String> {
    match reply {
        LuaReply::Nil | LuaReply::Bool(false) => Ok(SessionMutationDecision::Continue),
        LuaReply::Table(JsonValue::Object(map)) => {
            if let Some(action) = map.get("action") {
                let action = match action {
                    JsonValue::String(action) => action.as_str(),
                    other => {
                        return Err(format!(
                            "invalid session mutation `action`: expected string, got {}",
                            json_type_name(other)
                        ));
                    }
                };
                if action != "veto" {
                    return Err(format!(
                        "invalid session mutation `action` value `{action}`: expected veto"
                    ));
                }
                let reason = veto_reason(&map, "action")?;
                return Ok(SessionMutationDecision::Veto(reason));
            }
            for key in ["veto", "deny"] {
                if let Some(value) = map.get(key) {
                    let reason = match value {
                        JsonValue::String(reason) if !reason.is_empty() => reason.clone(),
                        JsonValue::String(_) => {
                            return Err(format!(
                                "invalid session mutation `{key}` reason: must not be empty"
                            ));
                        }
                        other => {
                            return Err(format!(
                                "invalid session mutation `{key}` reason: expected non-empty string, got {}",
                                json_type_name(other)
                            ));
                        }
                    };
                    return Ok(SessionMutationDecision::Veto(reason));
                }
            }
            Err("invalid session mutation decision: expected `{ veto = ... }`, `{ deny = ... }`, or `{ action = \"veto\", reason = ... }`".to_string())
        }
        LuaReply::Table(JsonValue::Array(_)) => {
            Err("invalid session mutation decision: expected table object, got array".to_string())
        }
        other => Err(format!(
            "invalid session mutation decision: expected table or nil, got {}",
            other.type_name()
        )),
    }
}
