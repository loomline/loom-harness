//! Unified full-request and epoch-anchored token pressure calculation and hard
//! input-limit error construction.

use loom_compaction::{CHARS_PER_TOKEN_ESTIMATE, estimate_messages_tokens};
use loom_core::{ContentBlock, ErrorKind, LoomError, Message, Role, SystemPrompt, ToolDefinition};

/// Provider-reported prompt token usage anchor scoped strictly to a single
/// `context_epoch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpochUsageAnchor {
    /// Context epoch in which `prompt_tokens` was reported by the provider.
    pub epoch_id: u64,
    /// Total provider-reported prompt tokens (`Usage::prompt_tokens()`).
    pub prompt_tokens: usize,
    /// Local estimate of `S0` (system prompt + tool schemas) when anchored.
    pub anchor_s0_tokens: usize,
    /// Number of `S1 + S2` messages present when anchored.
    pub anchor_message_count: usize,
    /// Local estimate of `S3` (`ephemeral_tail`) when anchored.
    pub anchor_s3_tokens: usize,
}

/// Lifecycle state of the epoch-scoped provider usage anchor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum AnchorState {
    /// Fresh/resumed session prior to any in-memory provider response or
    /// epoch-invalidating event (microcompact, compaction, erasure, branch
    /// switch, reset). Durable compaction threshold checks may seed from the
    /// session store's latest post-compaction `EntryKind::Usage`.
    #[default]
    SeedFromSession,
    /// Active provider-reported usage anchor bound to the current epoch.
    Anchored(EpochUsageAnchor),
    /// Explicitly invalidated by an epoch transition (including microcompact,
    /// durable compaction, branch switch, or security erasure); persisted
    /// pre-transition `EntryKind::Usage` entries must not be reused until a new
    /// provider response arrives in the new epoch.
    Cleared,
}

impl AnchorState {
    pub fn active_for_epoch(&self, epoch_id: u64) -> Option<&EpochUsageAnchor> {
        match self {
            Self::Anchored(anchor) if anchor.epoch_id == epoch_id => Some(anchor),
            _ => None,
        }
    }
}

pub(crate) fn estimate_s0_tokens(system_prompt: &SystemPrompt, tools: &[ToolDefinition]) -> usize {
    let rendered = system_prompt.render();
    estimate_s0_rendered_tokens((!rendered.is_empty()).then_some(rendered.as_str()), tools)
}

pub(crate) fn estimate_s0_rendered_tokens(system: Option<&str>, tools: &[ToolDefinition]) -> usize {
    let mut chars = system.map_or(0, |s| s.chars().count());
    for tool in tools {
        chars = chars.saturating_add(
            tool.name.chars().count()
                + tool.description.chars().count()
                + tool.parameters.to_string().chars().count(),
        );
    }
    chars.div_ceil(CHARS_PER_TOKEN_ESTIMATE)
}

pub(crate) fn estimate_s1_s2_tokens(messages: &[Message]) -> (usize, usize) {
    if messages.first().is_some_and(is_compaction_summary) {
        (
            estimate_messages_tokens(&messages[..1]),
            estimate_messages_tokens(&messages[1..]),
        )
    } else {
        (0, estimate_messages_tokens(messages))
    }
}

fn is_compaction_summary(message: &Message) -> bool {
    message.role == Role::User
        && message.content.iter().any(|block| {
            matches!(
                block,
                ContentBlock::Text { text } if text.starts_with("[compaction summary]\n")
            )
        })
}

/// Local token delta appended across `S0`, `S1+S2`, and `S3` since `anchor`
/// was recorded in the same `context_epoch`.
pub fn delta_since_anchor(
    anchor: &EpochUsageAnchor,
    current_s0: usize,
    messages: &[Message],
    current_s3: usize,
) -> usize {
    let s0_delta = current_s0.saturating_sub(anchor.anchor_s0_tokens);
    let msg_delta = if messages.len() > anchor.anchor_message_count {
        estimate_messages_tokens(&messages[anchor.anchor_message_count..])
    } else {
        0
    };
    let s3_delta = current_s3.saturating_sub(anchor.anchor_s3_tokens);
    s0_delta.saturating_add(msg_delta).saturating_add(s3_delta)
}

/// Unified effective pressure formula:
/// `max(local_estimate(full_request), epoch_anchor_usage + local_estimate(delta_since_anchor))`.
pub fn effective_pressure(
    local_full_request: usize,
    anchor: Option<&EpochUsageAnchor>,
    current_s0: usize,
    messages: &[Message],
    current_s3: usize,
) -> usize {
    let anchored = match anchor {
        Some(anchor) => {
            let delta = delta_since_anchor(anchor, current_s0, messages, current_s3);
            anchor.prompt_tokens.saturating_add(delta)
        }
        None => 0,
    };
    local_full_request.max(anchored)
}

/// Structured fail-closed Step-5 budget error emitted at the send boundary
/// when protected `S0` + mandatory transcript still exceed `input_limit`.
pub(crate) fn hard_input_limit_error(
    estimated_tokens: usize,
    input_limit: usize,
    s0: usize,
    s1: usize,
    s2: usize,
    s3: usize,
) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!(
            "context input budget exceeded: estimated {estimated_tokens} tokens \
             (s0={s0}, s1={s1}, s2={s2}, s3={s3}) exceeds input_limit {input_limit}"
        ),
    )
    .with_details(serde_json::json!({
        "code": "context_budget_exceeded",
        "estimated_tokens": estimated_tokens,
        "input_limit": input_limit,
        "s0_tokens": s0,
        "s1_tokens": s1,
        "s2_tokens": s2,
        "s3_tokens": s3,
    }))
}
