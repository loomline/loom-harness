use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cancellation::CancellationToken;
use crate::message::{ContentBlock, Message, MessageProvenance, ToolResult};
use crate::prompt::{PromptSection, SystemPrompt};
use crate::provider::ModelParams;
use crate::tool::{ToolAnnotations, ToolDefinition, ToolExposure, ToolOrigin, ToolSpec};

/// Unified gate decision shared across Rust, Lua, and RPC runtimes.
///
/// Serialized with an internal `"action"` tag in snake_case.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Verdict {
    #[default]
    Continue,
    Deny {
        reason: String,
    },
    /// Approval request. `model.request` routes through the permission broker
    /// and fails closed without one or on denial.
    Ask {
        reason: String,
    },
}

/// Decision returned by `tool.before` gate hooks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ToolGate {
    #[default]
    Allow,
    /// Rewrite tool arguments; the host re-validates against the tool schema
    /// before permission evaluation.
    Rewrite { arguments: Value },
    /// Produce a model-visible policy error `ToolResult`; the loop continues.
    DenyToModel { reason: String },
    /// Route through the permission broker (fails closed without one).
    Ask { reason: String },
    /// Tool is temporarily unavailable while the given state is active; keeps
    /// `S0` tool schemas stable and returns `ErrorKind::ToolUnavailable`.
    Unavailable { state: String, reason: String },
    /// Fatal policy abort; ends the run with `AgentEndReason::Error`.
    AbortRun { reason: String },
}

/// Outcome of a post-call `tool.after` hook for a single tool result.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ToolResultAction {
    #[default]
    Continue,
    Replace(ToolResult),
    /// Convert the result into a permission error and stop later hooks.
    Block {
        reason: String,
    },
}

/// Control decision returned by `turn.end` and `run.before_settle`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnControl {
    #[default]
    Continue,
    /// Request another loop iteration (bounded by `DEFAULT_MAX_CONTINUATIONS`).
    ForceContinue,
}

/// Maximum serialized JSON byte size for a single [`PendingBoundaryEntry`].
pub const MAX_BOUNDARY_ENTRY_BYTES: usize = 64 * 1024;

/// Maximum number of [`PendingBoundaryEntry`] items accepted in one boundary batch.
pub const MAX_BOUNDARY_ENTRIES_PER_BATCH: usize = 32;

/// Declarative session entry emitted at a turn/settle boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PendingBoundaryEntry {
    Custom {
        custom_type: String,
        data: Value,
    },
    CustomMessage {
        custom_type: String,
        content: Value,
        #[serde(default)]
        display: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        details: Option<Value>,
    },
}

impl PendingBoundaryEntry {
    pub fn custom_type(&self) -> &str {
        match self {
            Self::Custom { custom_type, .. } | Self::CustomMessage { custom_type, .. } => {
                custom_type
            }
        }
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.custom_type().trim().is_empty() {
            return Err("boundary entry `custom_type` must not be empty or blank".to_string());
        }
        let encoded = serde_json::to_vec(self)
            .map_err(|err| format!("failed to encode boundary entry: {err}"))?;
        if encoded.len() > MAX_BOUNDARY_ENTRY_BYTES {
            return Err(format!(
                "boundary entry `{}` exceeds max size ({} > {} bytes)",
                self.custom_type(),
                encoded.len(),
                MAX_BOUNDARY_ENTRY_BYTES
            ));
        }
        Ok(())
    }
}

/// Validate a batch of [`PendingBoundaryEntry`] values before any persistence.
pub fn validate_boundary_entries(entries: &[PendingBoundaryEntry]) -> Result<(), String> {
    if entries.len() > MAX_BOUNDARY_ENTRIES_PER_BATCH {
        return Err(format!(
            "boundary entry batch exceeds max length ({} > {})",
            entries.len(),
            MAX_BOUNDARY_ENTRIES_PER_BATCH
        ));
    }
    for entry in entries {
        entry.validate()?;
    }
    Ok(())
}

/// Action returned by `turn.end` (`Transform`, `FailOpen`) and
/// `run.before_settle` (`Claim`, `FailOpen`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TurnEndAction {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub items: Vec<ContextItem>,
    #[serde(default)]
    pub control: TurnControl,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<PendingBoundaryEntry>,
}

impl TurnEndAction {
    /// Returns true when `reason` is present and contains non-whitespace characters.
    pub fn has_valid_continue_reason(&self) -> bool {
        self.reason.as_deref().is_some_and(|r| !r.trim().is_empty())
    }

    /// Validate a `run.before_settle` action: any `ForceContinue` requires a
    /// non-empty trimmed `reason`, and all boundary entries must be valid.
    pub fn validate_before_settle(&self) -> Result<(), String> {
        if self.control == TurnControl::ForceContinue && !self.has_valid_continue_reason() {
            return Err(
                "before_settle force_continue requires a non-empty trimmed `reason`".to_string(),
            );
        }
        validate_boundary_entries(&self.entries)
    }
}

/// Claim payload returned when `input.claim` consumes user input without
/// sending it to the model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputClaimed {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Wire-level representation of an `input.claim` decision.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum InputClaimOutcome {
    #[default]
    Unclaimed,
    Handled {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

impl InputClaimOutcome {
    pub fn from_option(claimed: Option<InputClaimed>) -> Self {
        match claimed {
            None => Self::Unclaimed,
            Some(c) => Self::Handled { message: c.message },
        }
    }

    pub fn into_option(self) -> Option<InputClaimed> {
        match self {
            Self::Unclaimed => None,
            Self::Handled { message } => Some(InputClaimed { message }),
        }
    }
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
    arguments: Value,
    pub cancel: CancellationToken,
}

impl ToolCallContext {
    pub fn new(
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: Value,
        cancel: CancellationToken,
    ) -> Self {
        Self {
            call_id: call_id.into(),
            tool_name: tool_name.into(),
            arguments,
            cancel,
        }
    }

    /// Read-only view of approved tool arguments. Middleware cannot mutate
    /// arguments in place; pre-approval rewrites belong in `tool.before`.
    pub fn arguments(&self) -> &Value {
        &self.arguments
    }

    pub(crate) fn arguments_mut(&mut self) -> &mut Value {
        &mut self.arguments
    }
}

/// Typed tool-call payload passed to `Hook::before_tool_call` and
/// `Hook::after_tool_call`.
#[derive(Debug, Clone)]
pub struct ToolCallPayload {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: Value,
    pub cancel: CancellationToken,
    pub spec: ToolSpec,
    pub origin: Option<ToolOrigin>,
    pub namespace: Option<String>,
    pub exposure: ToolExposure,
    pub annotations: ToolAnnotations,
    pub read_only: bool,
}

impl ToolCallPayload {
    /// Build a payload from a call context and the resolved tool spec.
    pub fn from_context(
        call: &ToolCallContext,
        spec: ToolSpec,
        origin: Option<ToolOrigin>,
        read_only: bool,
    ) -> Self {
        let namespace = spec.namespace.clone();
        let exposure = spec.exposure;
        let annotations = spec.annotations.clone();
        Self {
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            arguments: call.arguments().clone(),
            cancel: call.cancel.clone(),
            spec,
            origin,
            namespace,
            exposure,
            annotations,
            read_only,
        }
    }

    /// Project the payload back to the four-field call context.
    pub fn call_context(&self) -> ToolCallContext {
        ToolCallContext::new(
            self.call_id.clone(),
            self.tool_name.clone(),
            self.arguments.clone(),
            self.cancel.clone(),
        )
    }
}

/// Full context visible to `Hook::transform_context`.
///
/// The messages are a mutable request-only scratch copy projected from the
/// canonical working transcript; changes affect only this model attempt and
/// never mutate `Agent`'s working transcript.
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

/// Read-only request snapshot visible to `Hook::request_context`.
pub struct RequestContext<'a> {
    pub messages: &'a [Message],
    pub system_prompt: &'a SystemPrompt,
    pub tools: &'a [ToolDefinition],
    pub params: &'a ModelParams,
}

/// Helper alias kept private to the hooks module for prompt sections.
pub(crate) type PromptSections = Vec<PromptSection>;
