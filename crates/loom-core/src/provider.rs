use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::cancellation::CancellationToken;
use crate::error::LoomError;
use crate::event::ModelEvent;
use crate::execution::ModelAttemptContext;
use crate::message::{Message, MessageProvenance};
use crate::tool::ToolDefinition;

/// Scheduling metadata preserved from a [`crate::hooks::ContextItem`] when
/// materialized into [`ModelRequest::ephemeral_tail`].
///
/// Providers ignore this field and never emit it on the wire; runtime S3
/// budget gates consume it to honor explicit `priority`, `dedupe_key`, and
/// `estimated_tokens` without guessing from provenance `kind`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EphemeralItemMeta {
    pub priority: u8,
    pub dedupe_key: Option<String>,
    pub estimated_tokens: Option<usize>,
    /// SHA-256 hex digest of the materialized `content` blocks, used to
    /// reconcile metadata if hooks reorder, filter, or edit `ephemeral_tail`.
    pub content_digest: String,
    pub provenance: Option<MessageProvenance>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ThinkingConfig {
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_tokens: Option<u32>,
}

impl ThinkingConfig {
    pub const LEVELS: [&str; 4] = ["off", "low", "medium", "high"];

    /// Map a named thinking level onto a budget. `off` disables thinking;
    /// other levels pick fixed budgets that callers may clamp to fit the
    /// request's `max_tokens`.
    pub fn from_level(level: &str) -> Result<Self, LoomError> {
        match level.trim().to_ascii_lowercase().as_str() {
            "off" => Ok(Self {
                enabled: false,
                budget_tokens: None,
            }),
            "low" => Ok(Self {
                enabled: true,
                budget_tokens: Some(1024),
            }),
            "medium" => Ok(Self {
                enabled: true,
                budget_tokens: Some(4096),
            }),
            "high" => Ok(Self {
                enabled: true,
                budget_tokens: Some(8192),
            }),
            other => Err(LoomError::config(format!(
                "unknown thinking level `{other}`; expected one of: {}",
                Self::LEVELS.join(", ")
            ))),
        }
    }
}

/// Provider-neutral tool selection instruction. Adapters map each variant to
/// their wire representation (Anthropic `tool_choice`, OpenAI `tool_choice`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
    Tool { name: String },
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<ThinkingConfig>,
    /// Optional JSON Schema for schema-constrained output. Providers with
    /// native support serialize it into the request; others ignore it and
    /// `loom_structured::run_structured` relies on its schema-carrying tool instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_schema: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_choice: Option<ToolChoice>,
    /// Provider-specific body fields merged into the request body after the
    /// standard fields. Extra entries win on collision, so callers can pass
    /// arbitrary provider options and deliberately override mapped fields.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extra: Option<serde_json::Map<String, Value>>,
}

#[derive(Debug, Clone, Default)]
pub struct ModelRequest {
    pub model: String,
    /// Rendered request-time system prompt; canonical in v2. Legacy callers
    /// may still carry a `Role::System` message in `messages`.
    pub system: Option<String>,
    /// Cache-anchored conversation transcript (S1+S2).
    pub messages: Vec<Message>,
    /// Request-only ephemeral working tail (S3), kept separate from `messages`
    /// so provider cache breakpoints stay pinned to S1+S2 and S3 reminders
    /// never interfere with S2 tool-call normalization.
    pub ephemeral_tail: Vec<Message>,
    /// Preserved scheduling metadata (`priority`, `dedupe_key`,
    /// `estimated_tokens`) captured from [`crate::hooks::ContextItem`] values
    /// materialized into `ephemeral_tail`. Never serialized on provider wire
    /// requests.
    pub ephemeral_tail_meta: Vec<EphemeralItemMeta>,
    /// Optional deterministic prompt-cache routing key for providers that
    /// support cache-key routing (for example OpenAI Chat and Responses).
    pub prompt_cache_key: Option<String>,
    /// Advisory hint asking providers that support explicit cache breakpoints
    /// to avoid writing a new cache entry for a one-shot trailing prompt (for
    /// example compaction summarization) while still reading any warm prefix.
    pub skip_cache_write: bool,
    pub tools: Vec<ToolDefinition>,
    pub params: ModelParams,
    /// Single cancellation and attempt-identity carrier for this model request.
    pub attempt: ModelAttemptContext,
    /// Number of compaction-triggered re-projections already performed in this
    /// turn (`0` on the initial model attempt).
    pub reprojection_attempt: usize,
    /// Number of overflow-triggered compactions already performed in this turn.
    pub overflow_compaction_attempt: usize,
    /// Number of transient retries already performed by `RetryMiddleware` for
    /// this logical model call (`0` on the initial attempt).
    pub retry_attempt: u32,
}

impl ModelRequest {
    /// Iterate across every message in wire order: S1+S2 (`messages`) followed
    /// by S3 (`ephemeral_tail`).
    pub fn all_messages(&self) -> impl Iterator<Item = &Message> {
        self.messages.iter().chain(self.ephemeral_tail.iter())
    }

    /// Cancellation token for this model attempt.
    pub fn cancel(&self) -> &CancellationToken {
        &self.attempt.cancel
    }

    /// Replace the cancellation token on this request's attempt context.
    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.attempt.cancel = cancel;
        self
    }

    /// Hint providers with explicit cache breakpoints to skip writing a new
    /// cache entry for the trailing prompt while keeping prior prefix reads.
    pub fn with_skip_cache_write(mut self, skip: bool) -> Self {
        self.skip_cache_write = skip;
        self
    }
}

pub type ModelStream = futures::stream::BoxStream<'static, ModelEvent>;

pub trait ModelProvider: Send + Sync {
    fn name(&self) -> &str;

    fn stream(&self, request: ModelRequest) -> ModelStream;
}
