//! Model-aware token estimation and counting contracts.
//!
//! The heuristic keeps deterministic chars/4 text accounting and flat per-kind
//! media budgets compatible with `loom-compaction`.

pub use loom_compaction::{
    AUDIO_TOKEN_ESTIMATE, CHARS_PER_TOKEN_ESTIMATE, FILE_TOKEN_ESTIMATE, IMAGE_TOKEN_ESTIMATE,
    VIDEO_TOKEN_ESTIMATE, media_token_estimate,
};
use loom_core::{ContentBlock, ModelRequest};

use crate::catalog::ModelInfo;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TokenEstimate {
    pub input_tokens: usize,
}

/// Pluggable request token counter. Implementations receive the target model
/// so they can apply model-specific rules or call a provider endpoint.
pub trait TokenCounter: Send + Sync {
    fn count_request_tokens(&self, model: &ModelInfo, request: &ModelRequest) -> usize;
}

/// Deterministic offline estimator: chars/4 for text plus flat per-kind media
/// budgets for modalities the model declares as input.
#[derive(Debug, Clone, Copy, Default)]
pub struct HeuristicTokenCounter;

impl HeuristicTokenCounter {
    pub fn new() -> Self {
        Self
    }

    pub fn estimate(&self, model: &ModelInfo, request: &ModelRequest) -> TokenEstimate {
        TokenEstimate {
            input_tokens: estimate_request_tokens(model, request),
        }
    }
}

impl TokenCounter for HeuristicTokenCounter {
    fn count_request_tokens(&self, model: &ModelInfo, request: &ModelRequest) -> usize {
        estimate_request_tokens(model, request)
    }
}

/// Estimate input tokens for `request` against `model`. Text is counted at
/// four characters per token (rounding up); media uses the flat per-kind
/// budgets shared with `loom-compaction`. The heuristic does not depend on
/// model capabilities; custom [`TokenCounter`] implementations can.
pub fn estimate_request_tokens(_model: &ModelInfo, request: &ModelRequest) -> usize {
    let mut chars = request.system.as_deref().map_or(0, |s| s.chars().count());
    for message in request.all_messages() {
        chars = chars.saturating_add(estimate_blocks_chars(&message.content));
    }
    // Tool schemas are sent with every request and can dominate large
    // toolkits; count them in the prompt budget as well.
    for tool in &request.tools {
        chars = chars.saturating_add(
            tool.name.chars().count()
                + tool.description.chars().count()
                + tool.parameters.to_string().chars().count(),
        );
    }
    chars.div_ceil(CHARS_PER_TOKEN_ESTIMATE)
}

fn estimate_blocks_chars(blocks: &[ContentBlock]) -> usize {
    blocks.iter().fold(0usize, |acc, block| {
        let block_chars = match block {
            ContentBlock::Text { text } => text.chars().count(),
            ContentBlock::Thinking { thinking, .. } => thinking.chars().count(),
            ContentBlock::ToolCall {
                name, arguments, ..
            } => name.chars().count() + arguments.to_string().chars().count(),
            ContentBlock::ToolResult { content, .. } => estimate_blocks_chars(content),
            ContentBlock::Media { kind, .. } => {
                media_token_estimate(kind).saturating_mul(CHARS_PER_TOKEN_ESTIMATE)
            }
            ContentBlock::Hint { hint } => hint.chars().count(),
            ContentBlock::Custom { kind, data } => {
                kind.chars().count() + data.to_string().chars().count()
            }
        };
        acc.saturating_add(block_chars)
    })
}
