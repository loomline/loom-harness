use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cancellation::CancellationToken;
use crate::error::LoomError;
use crate::event::AgentEndReason;
use crate::message::{AgentInput, ContentBlock, Message, MessageProvenance, ToolResult};
use crate::prompt::{PromptSection, SystemPrompt};
use crate::provider::{ModelParams, ModelRequest};
use crate::tool::ToolDefinition;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Continue,
    Deny(String),
    /// Approval request. `before_tool_call` may resolve it via a
    /// [`PermissionBroker`](crate::permission::PermissionBroker);
    /// `before_provider_request` fails closed because there is no approval path.
    Ask(String),
}

#[derive(Debug, Clone)]
pub struct ToolCallContext {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub cancel: CancellationToken,
}

/// Full context visible to [`Hook::transform_context`].
///
/// The messages are mutable and become the working transcript; the assembled
/// system prompt, active tool definitions, and model params are read-only so
/// context transforms can reason about the complete request without rewriting
/// unrelated state.
pub struct ContextTransform<'a> {
    pub messages: &'a mut Vec<Message>,
    pub system_prompt: &'a SystemPrompt,
    pub tools: &'a [ToolDefinition],
    pub params: &'a ModelParams,
}

/// Model-visible context supplied by a hook for a single provider request.
/// The host materializes each item as a synthetic user message in the
/// request-only copy and keeps its provenance for clients and audit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextItem {
    pub content: Vec<ContentBlock>,
    pub provenance: MessageProvenance,
}

impl ContextItem {
    pub fn new(content: Vec<ContentBlock>, provenance: MessageProvenance) -> Self {
        Self {
            content,
            provenance,
        }
    }
}

/// Read-only request snapshot visible to [`Hook::request_context`].
///
/// `messages` is the working transcript after `transform_context`; returned
/// context items are appended only to the provider-bound copy.
pub struct RequestContext<'a> {
    pub messages: &'a [Message],
    pub system_prompt: &'a SystemPrompt,
    pub tools: &'a [ToolDefinition],
    pub params: &'a ModelParams,
}

/// Lifecycle notification delivered to hooks via [`HookRegistry::emit`].
/// `Custom` is a notification-only escape hatch and is never intercepted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HookEvent {
    AgentStart,
    TurnStart {
        turn: usize,
    },
    TurnEnd {
        turn: usize,
    },
    AgentEnd {
        reason: AgentEndReason,
    },
    ModelCallStart {
        model: String,
    },
    ModelCallEnd {
        message: Message,
    },
    ToolCallStart {
        tool_call_id: String,
        tool_name: String,
        arguments: Value,
    },
    ToolCallEnd {
        tool_call_id: String,
        tool_name: String,
        is_error: bool,
    },
    SystemPromptAssembled {
        prompt: String,
    },
    Custom {
        name: String,
        payload: Value,
    },
}

#[async_trait]
pub trait Hook: Send + Sync {
    async fn transform_input(&self, _input: &mut AgentInput) -> Result<(), LoomError> {
        Ok(())
    }

    async fn transform_context(
        &self,
        _context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    /// Supply extra request-only context (for example extension-provided goal
    /// objectives or reminders). Items are appended to the provider-bound copy
    /// after `transform_context` and before `convert_to_llm`; the working
    /// transcript is never mutated.
    async fn request_context(
        &self,
        _context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        Ok(Vec::new())
    }

    /// Rewrite the model-visible copy of the messages after `transform_context`
    /// and before the provider request is built. Changes are request-only; the
    /// working transcript retains the original messages.
    async fn convert_to_llm(&self, _messages: &mut Vec<Message>) -> Result<(), LoomError> {
        Ok(())
    }

    async fn before_provider_request(
        &self,
        _request: &mut ModelRequest,
    ) -> Result<HookDecision, LoomError> {
        Ok(HookDecision::Continue)
    }

    async fn after_provider_response(&self, _message: &mut Message) -> Result<(), LoomError> {
        Ok(())
    }

    async fn before_tool_call(
        &self,
        _call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        Ok(HookDecision::Continue)
    }

    async fn after_tool_call(
        &self,
        _call: &ToolCallContext,
        _result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn on_system_prompt(&self, _sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        Ok(())
    }

    async fn on_event(&self, _event: &HookEvent) -> Result<(), LoomError> {
        Ok(())
    }
}

#[derive(Clone, Default)]
pub struct HookRegistry {
    hooks: Vec<Arc<dyn Hook>>,
}

impl HookRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, hook: Arc<dyn Hook>) {
        self.hooks.push(hook);
    }

    pub fn with(mut self, hook: Arc<dyn Hook>) -> Self {
        self.add(hook);
        self
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    pub fn len(&self) -> usize {
        self.hooks.len()
    }

    /// Registered hooks in execution order.
    pub fn hooks(&self) -> &[Arc<dyn Hook>] {
        &self.hooks
    }

    pub async fn transform_input(&self, input: &mut AgentInput) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.transform_input(input).await?;
        }
        Ok(())
    }

    pub async fn transform_context(
        &self,
        context: &mut ContextTransform<'_>,
    ) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.transform_context(context).await?;
        }
        Ok(())
    }

    /// Collect request-only context from hooks in registration order. Errors
    /// propagate unchanged so the request fails closed.
    pub async fn request_context(
        &self,
        context: &RequestContext<'_>,
    ) -> Result<Vec<ContextItem>, LoomError> {
        let mut items = Vec::new();
        for hook in &self.hooks {
            items.extend(hook.request_context(context).await?);
        }
        Ok(items)
    }

    pub async fn convert_to_llm(&self, messages: &mut Vec<Message>) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.convert_to_llm(messages).await?;
        }
        Ok(())
    }

    pub async fn before_provider_request(
        &self,
        request: &mut ModelRequest,
    ) -> Result<HookDecision, LoomError> {
        for hook in &self.hooks {
            match hook.before_provider_request(request).await? {
                HookDecision::Continue => {}
                decision => return Ok(decision),
            }
        }
        Ok(HookDecision::Continue)
    }

    pub async fn after_provider_response(&self, message: &mut Message) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.after_provider_response(message).await?;
        }
        Ok(())
    }

    pub async fn before_tool_call(
        &self,
        call: &mut ToolCallContext,
    ) -> Result<HookDecision, LoomError> {
        for hook in &self.hooks {
            match hook.before_tool_call(call).await? {
                HookDecision::Continue => {}
                decision => return Ok(decision),
            }
        }
        Ok(HookDecision::Continue)
    }

    pub async fn after_tool_call(
        &self,
        call: &ToolCallContext,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.after_tool_call(call, result).await?;
        }
        Ok(())
    }

    pub async fn on_system_prompt(
        &self,
        sections: &mut Vec<PromptSection>,
    ) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.on_system_prompt(sections).await?;
        }
        Ok(())
    }

    pub async fn emit(&self, event: &HookEvent) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.on_event(event).await?;
        }
        Ok(())
    }
}
