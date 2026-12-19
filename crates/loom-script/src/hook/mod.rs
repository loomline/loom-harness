//! `Hook` adapter dispatching Lua transform/decision callbacks.
//!
//! Lifecycle notifications are handled separately by
//! [`event::EventDispatchHook`] through `loom_ext` event handlers. Every
//! transform or decision callback is fail-closed: Lua errors, timeouts, and
//! malformed returns become `Err(LoomError)` with phase `Hook`.

mod context;
mod event;
mod loadout;
mod model;
mod provider;
mod request_context;
mod resource;
mod tool;

use async_trait::async_trait;
use loom_core::{
    AgentInput, ContextItem, ContextTransform, ErrorKind, ErrorPhase, Hook, HookDecision,
    LoomError, Message, ModelRequest, ModelSelectionAction, ModelSelectionContext, PromptSection,
    ProviderHeaderContext, RequestContext, ToolCallContext, ToolCallPayload, ToolLoadout,
    ToolResult, ToolResultAction,
};
use loom_ext::ExtensionContext;
use serde::Serialize;
use serde_json::Value as JsonValue;

use crate::actor::ActorHandle;
use crate::convert::LuaReply;
use crate::registrations::HookEvent;

pub(crate) use event::{EventDispatchHook, LuaEventHandler};
pub(crate) use resource::LuaResourceDiscoveryHook;

#[derive(Clone)]
pub(crate) struct HookRegistration {
    pub(crate) event: HookEvent,
    pub(crate) event_name: String,
    pub(crate) callback_key: String,
}

pub(crate) struct LuaHook {
    pub(crate) actor: ActorHandle,
    pub(crate) context: ExtensionContext,
    pub(crate) hooks: Vec<HookRegistration>,
}

impl LuaHook {
    pub(crate) fn hooks_for(&self, event: HookEvent) -> impl Iterator<Item = &HookRegistration> {
        self.hooks.iter().filter(move |reg| reg.event == event)
    }

    pub(crate) fn record(&self, reg: &HookRegistration, message: impl Into<String>) {
        self.actor
            .record_error(format!("hook:{}", reg.event_name), message);
    }

    pub(crate) fn fail(&self, reg: &HookRegistration, message: impl Into<String>) -> LoomError {
        let message = message.into();
        self.record(reg, message.clone());
        LoomError::new(
            ErrorKind::Internal,
            format!("extension hook `{}` failed: {message}", reg.event_name),
        )
        .with_phase(ErrorPhase::Hook)
    }

    pub(crate) fn invalid_return(
        &self,
        reg: &HookRegistration,
        expected: &str,
        reply: &LuaReply,
    ) -> LoomError {
        self.fail(
            reg,
            format!(
                "invalid return from {} hook: expected {expected}, got {}",
                reg.event_name,
                reply.type_name()
            ),
        )
    }

    pub(crate) fn serialize<T: Serialize + ?Sized>(
        &self,
        reg: &HookRegistration,
        what: &str,
        value: &T,
    ) -> Result<JsonValue, LoomError> {
        serde_json::to_value(value)
            .map_err(|error| self.fail(reg, format!("failed to serialize {what}: {error}")))
    }

    pub(crate) async fn call(
        &self,
        reg: &HookRegistration,
        event_json: JsonValue,
    ) -> Result<LuaReply, LoomError> {
        let result = self
            .actor
            .invoke(reg.callback_key.clone(), event_json, self.context.clone())
            .await;
        self.context.flush_runtime_inputs();
        match result {
            Ok(reply) => Ok(reply),
            Err(message) => Err(self.fail(reg, message)),
        }
    }
}

#[async_trait]
impl Hook for LuaHook {
    async fn transform_input(&self, input: &mut AgentInput) -> Result<(), LoomError> {
        context::transform_input(self, input).await
    }

    async fn transform_context(&self, context: &mut ContextTransform<'_>) -> Result<(), LoomError> {
        context::transform_context(self, context).await
    }

    async fn convert_to_llm(&self, messages: &mut Vec<Message>) -> Result<(), LoomError> {
        context::convert_to_llm(self, messages).await
    }

    async fn before_provider_request(
        &self,
        request: &mut ModelRequest,
    ) -> Result<HookDecision, LoomError> {
        provider::before_provider_request(self, request).await
    }

    async fn after_provider_response(&self, message: &mut Message) -> Result<(), LoomError> {
        provider::after_provider_response(self, message).await
    }

    async fn before_tool_call(
        &self,
        call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        tool::before_tool_call(self, call).await
    }

    async fn before_tool_call_typed(
        &self,
        call: &mut ToolCallPayload,
    ) -> Result<HookDecision, LoomError> {
        tool::before_tool_call_typed(self, call).await
    }

    async fn after_tool_call(
        &self,
        call: &ToolCallContext,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        tool::after_tool_call(self, call, result).await
    }

    async fn after_tool_call_action(
        &self,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        tool::after_tool_call_action(self, call, result).await
    }

    async fn tool_loadout(&self, loadout: &mut ToolLoadout) -> Result<(), LoomError> {
        loadout::tool_loadout(self, loadout).await
    }

    async fn on_system_prompt(&self, sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        context::on_system_prompt(self, sections).await
    }

    async fn request_context(
        &self,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        request_context::request_context(self, context).await
    }

    fn has_model_selection_hook(&self, thinking: bool) -> bool {
        let event = if thinking {
            HookEvent::ThinkingSelect
        } else {
            HookEvent::ModelSelect
        };
        self.hooks_for(event).next().is_some()
    }

    async fn model_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        model::model_select(self, selection).await?;
        Ok(ModelSelectionAction::Continue)
    }

    async fn thinking_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        model::thinking_select(self, selection).await?;
        Ok(ModelSelectionAction::Continue)
    }

    async fn provider_headers(
        &self,
        context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        model::provider_headers(self, context).await
    }
}
