use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, LoomError};
use crate::event::AgentEndReason;
use crate::loadout::ToolLoadout;
use crate::message::{AgentInput, ContentBlock, Message, MessageProvenance, ToolResult};
use crate::prompt::{PromptSection, SystemPrompt};
use crate::provider::{ModelParams, ModelRequest};
use crate::tool::{ToolAnnotations, ToolDefinition, ToolExposure, ToolOrigin, ToolSpec};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookDecision {
    Continue,
    Deny(String),
    /// Approval request. `before_tool_call` may resolve it via a
    /// [`PermissionBroker`](crate::permission::PermissionBroker);
    /// `before_provider_request` fails closed because there is no approval path.
    Ask(String),
}

/// Mutable model/thinking selection visible to selection hooks.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelSelectionContext {
    pub provider: String,
    pub model: String,
    pub params: ModelParams,
    pub trigger: Option<String>,
}

/// Outcome of one model or thinking selection hook.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelSelectionAction {
    Continue,
    Replace {
        provider: Option<String>,
        model: Option<String>,
        params: Option<ModelParams>,
    },
    Reject(String),
}

/// Request identity passed to provider header hooks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderHeaderContext {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct ToolCallContext {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub cancel: CancellationToken,
}

/// Typed tool-call payload passed to [`Hook::before_tool_call_typed`] and
/// [`Hook::after_tool_call_typed`]. Carries the effective tool specification
/// and host metadata alongside the legacy mutable call fields.
#[derive(Debug, Clone)]
pub struct ToolCallPayload {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: serde_json::Value,
    pub cancel: CancellationToken,
    pub spec: ToolSpec,
    pub origin: Option<ToolOrigin>,
    pub namespace: Option<String>,
    pub exposure: ToolExposure,
    pub annotations: ToolAnnotations,
}

impl ToolCallPayload {
    /// Build a payload from a legacy call context and the resolved tool spec.
    pub fn from_context(
        call: &ToolCallContext,
        spec: ToolSpec,
        origin: Option<ToolOrigin>,
    ) -> Self {
        let namespace = spec.namespace.clone();
        let exposure = spec.exposure;
        let annotations = spec.annotations.clone();
        Self {
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            arguments: call.arguments.clone(),
            cancel: call.cancel.clone(),
            spec,
            origin,
            namespace,
            exposure,
            annotations,
        }
    }

    /// Project the payload back to the legacy four-field context.
    pub fn legacy_context(&self) -> ToolCallContext {
        ToolCallContext {
            call_id: self.call_id.clone(),
            tool_name: self.tool_name.clone(),
            arguments: self.arguments.clone(),
            cancel: self.cancel.clone(),
        }
    }
}

/// Outcome of a post-call hook for a single tool result.
#[derive(Debug, Clone, PartialEq)]
pub enum ToolResultAction {
    Continue,
    Replace(ToolResult),
    /// Convert the result into a permission error and stop later hooks.
    Block(String),
}

/// Full context visible to [`Hook::transform_context`].
///
/// The messages are a mutable request-only scratch copy projected from the
/// canonical working transcript; changes affect only this model attempt and
/// never mutate `Agent`'s working transcript. The assembled system prompt,
/// active tool definitions, and model params are read-only so context
/// transforms can reason about the complete request without rewriting
/// unrelated state.
pub struct ContextTransform<'a> {
    pub messages: &'a mut Vec<Message>,
    pub system_prompt: &'a SystemPrompt,
    pub tools: &'a [ToolDefinition],
    pub params: &'a ModelParams,
}

fn default_context_priority() -> u8 {
    ContextItem::PRIORITY_DEFAULT
}

/// Model-visible context supplied by a hook for a single provider request.
/// The host materializes each item as a synthetic user message in
/// [`ModelRequest::ephemeral_tail`] (S3) and keeps its provenance for clients
/// and audit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextItem {
    pub content: Vec<ContentBlock>,
    pub provenance: MessageProvenance,
    #[serde(default = "default_context_priority")]
    pub priority: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dedupe_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_tokens: Option<usize>,
}

impl ContextItem {
    pub const PRIORITY_GOAL: u8 = 100;
    pub const PRIORITY_PLAN: u8 = 80;
    pub const PRIORITY_DEFAULT: u8 = 50;
    pub const PRIORITY_RETRIEVAL: u8 = 40;
    pub const PRIORITY_REMINDER: u8 = 20;

    pub fn new(content: Vec<ContentBlock>, provenance: MessageProvenance) -> Self {
        Self {
            content,
            provenance,
            priority: Self::PRIORITY_DEFAULT,
            dedupe_key: None,
            estimated_tokens: None,
        }
    }

    pub fn with_priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_dedupe_key(mut self, dedupe_key: impl Into<String>) -> Self {
        self.dedupe_key = Some(dedupe_key.into());
        self
    }

    pub fn with_estimated_tokens(mut self, estimated_tokens: usize) -> Self {
        self.estimated_tokens = Some(estimated_tokens);
        self
    }
}

/// Read-only request snapshot visible to [`Hook::request_context`].
///
/// `messages` is the request-only S1+S2 scratch copy after projection and
/// `transform_context`; returned context items are placed into
/// [`ModelRequest::ephemeral_tail`] (S3).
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
    /// objectives or reminders). Items are materialized into
    /// [`ModelRequest::ephemeral_tail`] (S3) after `transform_context`; the
    /// working transcript and S1+S2 `request.messages` are never mutated.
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

    /// Typed before-tool hook. The default bridges to the legacy
    /// [`Hook::before_tool_call`] method, copying any tool-name or argument
    /// rewrite back into the payload so preflight revalidates it.
    async fn before_tool_call_typed(
        &self,
        call: &mut ToolCallPayload,
    ) -> Result<HookDecision, LoomError> {
        let mut ctx = call.legacy_context();
        let decision = self.before_tool_call(&mut ctx).await?;
        call.tool_name = ctx.tool_name;
        call.arguments = ctx.arguments;
        Ok(decision)
    }

    /// Typed after-tool hook. The default bridges to the legacy
    /// [`Hook::after_tool_call`] method.
    async fn after_tool_call_typed(
        &self,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        let ctx = call.legacy_context();
        self.after_tool_call(&ctx, result).await
    }

    /// Typed after-tool action. Defaults to running
    /// [`Hook::after_tool_call_typed`] and continuing; override to replace or
    /// block the result.
    async fn after_tool_call_action(
        &self,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        self.after_tool_call_typed(call, result).await?;
        Ok(ToolResultAction::Continue)
    }

    /// Mutate the per-turn tool loadout. Hosts apply hooks in registration
    /// order; mutations only narrow or activate Deferred tools within the
    /// existing ceiling. Errors fail closed.
    async fn tool_loadout(&self, _loadout: &mut ToolLoadout) -> Result<(), LoomError> {
        Ok(())
    }

    async fn on_system_prompt(&self, _sections: &mut Vec<PromptSection>) -> Result<(), LoomError> {
        Ok(())
    }

    /// Whether this hook participates in the given selection phase. Hosts use
    /// this to skip catalog validation when an extension only registers
    /// unrelated hooks.
    fn has_model_selection_hook(&self, _thinking: bool) -> bool {
        false
    }

    /// Model selection hook. Replacements are validated by the host against
    /// the current catalog before later hooks run.
    async fn model_select(
        &self,
        _selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        Ok(ModelSelectionAction::Continue)
    }

    /// Thinking selection hook; runs after model selection and may update
    /// params (including `thinking`) or reject.
    async fn thinking_select(
        &self,
        _selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        Ok(ModelSelectionAction::Continue)
    }

    /// Per-request provider headers. Values override existing headers
    /// case-insensitively; invalid names/values fail closed in the provider.
    async fn provider_headers(
        &self,
        _context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        Ok(Vec::new())
    }

    async fn on_event(&self, _event: &HookEvent) -> Result<(), LoomError> {
        Ok(())
    }
}

fn apply_selection_action(
    selection: &mut ModelSelectionContext,
    action: ModelSelectionAction,
) -> Result<(), LoomError> {
    match action {
        ModelSelectionAction::Continue => Ok(()),
        ModelSelectionAction::Replace {
            provider,
            model,
            params,
        } => {
            if let Some(provider) = provider {
                selection.provider = provider;
            }
            if let Some(model) = model {
                selection.model = model;
            }
            if let Some(params) = params {
                selection.params = params;
            }
            Ok(())
        }
        ModelSelectionAction::Reject(reason) => Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("model selection rejected: {reason}"),
        )
        .with_retryable(false)
        .with_phase(crate::ErrorPhase::Setup)),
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

    /// Run typed before-tool hooks in registration order; a non-`Continue`
    /// decision short-circuits remaining hooks. `refresh` runs before each
    /// hook so metadata tracks a prior hook's tool-name rewrite.
    pub async fn before_tool_call_typed_with<F>(
        &self,
        call: &mut ToolCallPayload,
        mut refresh: F,
    ) -> Result<HookDecision, LoomError>
    where
        F: FnMut(&mut ToolCallPayload) -> Result<(), LoomError>,
    {
        for hook in &self.hooks {
            refresh(call)?;
            match hook.before_tool_call_typed(call).await? {
                HookDecision::Continue => {}
                decision => return Ok(decision),
            }
        }
        Ok(HookDecision::Continue)
    }

    /// Run typed before-tool hooks in registration order; a non-`Continue`
    /// decision short-circuits remaining hooks.
    pub async fn before_tool_call_typed(
        &self,
        call: &mut ToolCallPayload,
    ) -> Result<HookDecision, LoomError> {
        self.before_tool_call_typed_with(call, |_| Ok(())).await
    }

    /// Run typed after-tool hooks in registration order. Each hook's
    /// [`ToolResultAction`] applies before the next hook: `Replace` swaps the
    /// result and continues, `Block` converts it to a permission error and
    /// stops.
    pub async fn after_tool_call_typed(
        &self,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<(), LoomError> {
        for hook in &self.hooks {
            match hook.after_tool_call_action(call, result).await? {
                ToolResultAction::Continue => {}
                ToolResultAction::Replace(replacement) => *result = replacement,
                ToolResultAction::Block(reason) => {
                    *result = ToolResult::error_kind(
                        ErrorKind::Permission,
                        format!("tool result blocked: {reason}"),
                    );
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    /// Run model selection hooks in order, applying replacements to the
    /// context. Rejections stop the chain.
    pub async fn model_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<(), LoomError> {
        for hook in &self.hooks {
            let action = hook.model_select(selection).await?;
            apply_selection_action(selection, action)?;
        }
        Ok(())
    }

    /// Run thinking selection hooks in order, applying replacements.
    pub async fn thinking_select(
        &self,
        selection: &mut ModelSelectionContext,
    ) -> Result<(), LoomError> {
        for hook in &self.hooks {
            let action = hook.thinking_select(selection).await?;
            apply_selection_action(selection, action)?;
        }
        Ok(())
    }

    /// Collect provider header hooks in registration order.
    pub async fn provider_headers(
        &self,
        context: &ProviderHeaderContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        let mut headers = Vec::new();
        for hook in &self.hooks {
            headers.extend(hook.provider_headers(context).await?);
        }
        Ok(headers)
    }

    /// Run tool-loadout hooks in registration order. Errors propagate so the
    /// turn fails closed.
    pub async fn tool_loadout(&self, loadout: &mut ToolLoadout) -> Result<(), LoomError> {
        for hook in &self.hooks {
            hook.tool_loadout(loadout).await?;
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
