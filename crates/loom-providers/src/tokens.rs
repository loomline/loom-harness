//! Model-aware token estimation and counting contracts.
//!
//! The heuristic keeps deterministic chars/4 text accounting and flat per-kind
//! media budgets compatible with `loom-compaction`.

use loom_core::{ContentBlock, ErrorKind, ErrorPhase, LoomError, MediaKind, ModelRequest};
use serde::Deserialize;

use crate::anthropic::{ANTHROPIC_VERSION, AnthropicProvider, build_anthropic_request_with_cache};
use crate::auth::{AuthStyle, apply_headers, request_headers};
use crate::catalog::ModelInfo;
use crate::errors::{classify_http_error, classify_stream_read_error, classify_transport_error};
use crate::shared::race_cancel;

pub const IMAGE_TOKEN_ESTIMATE: usize = 1200;
pub const AUDIO_TOKEN_ESTIMATE: usize = 2000;
pub const VIDEO_TOKEN_ESTIMATE: usize = 4000;
pub const FILE_TOKEN_ESTIMATE: usize = 1000;
pub const CHARS_PER_TOKEN_ESTIMATE: usize = 4;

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
                media_token_estimate(*kind).saturating_mul(CHARS_PER_TOKEN_ESTIMATE)
            }
            ContentBlock::Hint { hint } => hint.chars().count(),
            ContentBlock::Custom { kind, data } => {
                kind.chars().count() + data.to_string().chars().count()
            }
        };
        acc.saturating_add(block_chars)
    })
}

fn media_token_estimate(kind: MediaKind) -> usize {
    match kind {
        MediaKind::Image => IMAGE_TOKEN_ESTIMATE,
        MediaKind::Audio => AUDIO_TOKEN_ESTIMATE,
        MediaKind::Video => VIDEO_TOKEN_ESTIMATE,
        MediaKind::File => FILE_TOKEN_ESTIMATE,
    }
}

#[derive(Deserialize)]
struct CountTokensResponse {
    input_tokens: u64,
}

impl AnthropicProvider {
    /// Count request input tokens with Anthropic's `POST
    /// /v1/messages/count_tokens` endpoint, which knows the target model's
    /// tokenizer. Errors classify like normal requests; the body is a single
    /// attempt and retries remain with core middleware.
    pub async fn count_tokens(&self, request: &ModelRequest) -> Result<TokenEstimate, LoomError> {
        let mut body = build_anthropic_request_with_cache(request, self.prompt_cache)?;
        if let Some(object) = body.as_object_mut() {
            // The counting endpoint accepts only the prompt-defining fields of
            // a Messages payload; strip generation controls and extra options
            // that some deployments reject with HTTP 400.
            const COUNTING_FIELDS: &[&str] = &[
                "model",
                "messages",
                "system",
                "tools",
                "tool_choice",
                "thinking",
                "cache_control",
                "context_management",
            ];
            object.retain(|key, _| COUNTING_FIELDS.contains(&key.as_str()));
        }
        let cancel = &request.attempt.cancel;
        let headers = request_headers(
            &self.auth,
            &self.client,
            AuthStyle::XApiKey,
            &[
                ("anthropic-version", ANTHROPIC_VERSION),
                ("content-type", "application/json"),
            ],
            cancel,
        )
        .await?;
        let url = format!(
            "{}/v1/messages/count_tokens",
            self.base_url.trim_end_matches('/')
        );
        let response = match race_cancel(
            apply_headers(self.client.post(&url), &headers)
                .json(&body)
                .send(),
            cancel,
        )
        .await
        {
            Ok(result) => result
                .map_err(|error| classify_transport_error("anthropic count_tokens", &error))?,
            Err(()) => return Err(LoomError::cancel()),
        };
        let status = response.status();
        let retry_after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        let text = match race_cancel(response.text(), cancel).await {
            Ok(result) => result
                .map_err(|error| classify_stream_read_error("anthropic count_tokens", &error))?,
            Err(()) => return Err(LoomError::cancel()),
        };
        if !status.is_success() {
            return Err(classify_http_error(
                "anthropic count_tokens",
                status,
                retry_after.as_deref(),
                &text,
            ));
        }
        let payload: CountTokensResponse = serde_json::from_str(&text).map_err(|error| {
            LoomError::new(
                ErrorKind::Upstream,
                format!("anthropic count_tokens returned invalid JSON: {error}"),
            )
            .with_retryable(false)
            .with_phase(ErrorPhase::Stream)
        })?;
        Ok(TokenEstimate {
            input_tokens: usize::try_from(payload.input_tokens).unwrap_or(usize::MAX),
        })
    }
}
