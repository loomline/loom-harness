use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use futures::future::Either;
use futures::{Stream, StreamExt};
use loom_core::{
    CancellationToken, ContentBlock, ContextTrust, ErrorKind, ErrorPhase, LoomError, MediaKind,
    Message, Role, StopReason,
};
use serde_json::{Value, json};

/// Structured error for media kinds/sources an adapter cannot encode. Raised
/// during request validation (phase Setup) so the caller can surface it as a
/// protocol error instead of silently dropping content.
pub(crate) fn unsupported_media(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::UnsupportedMedia, message).with_phase(ErrorPhase::Setup)
}

pub(crate) fn media_kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
        MediaKind::Video => "video",
        MediaKind::File => "file",
    }
}

/// Structured metadata carried by provider stream error frames. HTTP status
/// codes and machine-readable error categories classify the same way as a
/// non-success HTTP response; the free-form message is only a fallback.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct StreamErrorMeta<'a> {
    pub code: Option<&'a str>,
    pub error_type: Option<&'a str>,
    pub status: Option<u16>,
}

fn non_empty(value: Option<&str>) -> Option<&str> {
    value.filter(|value| !value.is_empty())
}

/// Read an optional HTTP-like numeric status from a streamed error object.
pub(crate) fn json_status(value: Option<&serde_json::Value>) -> Option<u16> {
    let raw = value?.get("status")?;
    if let Some(number) = raw.as_u64() {
        return u16::try_from(number).ok();
    }
    raw.as_str().and_then(|text| text.parse().ok())
}

fn status_classification(status: u16) -> (ErrorKind, bool) {
    match status {
        401 | 403 => (ErrorKind::Auth, false),
        402 => (ErrorKind::QuotaExhausted, false),
        429 => (ErrorKind::RateLimit, true),
        408 => (ErrorKind::Timeout, true),
        409 => (ErrorKind::Upstream, true),
        404 => (ErrorKind::NotFound, false),
        413 => (ErrorKind::ContextOverflow, false),
        400..=499 => (ErrorKind::InvalidRequest, false),
        529 => (ErrorKind::Upstream, true),
        500..=599 => (ErrorKind::Upstream, true),
        _ => (ErrorKind::InvalidRequest, false),
    }
}

/// Provider error codes/types that identify context-overflow failures even
/// when the human message is generic.
pub(crate) fn code_indicates_overflow(token: &str) -> bool {
    let token = token.to_lowercase();
    token.contains("context_length")
        || token.contains("context length")
        || token.contains("context_window_exceeded")
        || token.contains("prompt_too_long")
        || token.contains("context_overflow")
}

/// Rate-limit/throttling wording that must not be upgraded to a context
/// overflow even when it mentions token counts.
pub(crate) fn is_throttle_wording(lowered: &str) -> bool {
    lowered.contains("rate limit")
        || lowered.contains("rate_limit")
        || lowered.contains("too many requests")
        || lowered.contains("throttl")
        || lowered.contains("please wait")
        || lowered.contains("try again")
        || lowered.contains("requests per minute")
        || lowered.contains("tokens per minute")
}

/// Quota/billing exhaustion is permanent until the account changes; retrying
/// the same request cannot succeed.
pub(crate) fn is_quota_exhausted(code: Option<&str>, lowered_message: &str) -> bool {
    let code = code.unwrap_or_default().to_lowercase();
    code.contains("insufficient_quota")
        || code.contains("quota_exceeded")
        || code.contains("billing_hard_limit")
        || code.contains("credit_balance_too_low")
        || code.contains("billing")
        || code.contains("spend_cap")
        || code.contains("spend_limit")
        || code.contains("spending_limit")
        || lowered_message.contains("insufficient_quota")
        || lowered_message.contains("exceeded your current quota")
        || lowered_message.contains("quota exceeded")
        || lowered_message.contains("billing_hard_limit")
        || lowered_message.contains("credit_balance_too_low")
        || lowered_message.contains("credit balance is too low")
        || lowered_message.contains("out of budget")
        || lowered_message.contains("billing details")
        || lowered_message.contains("spend cap")
        || lowered_message.contains("spend_cap")
        || lowered_message.contains("spend limit")
        || lowered_message.contains("spending limit")
}

fn token_classification(tokens: &str) -> Option<(ErrorKind, bool)> {
    if tokens.contains("authentication")
        || tokens.contains("permission_error")
        || tokens.contains("invalid_api_key")
        || tokens.contains("unauthorized")
        || tokens.contains("forbidden")
        || tokens.contains("auth_error")
    {
        return Some((ErrorKind::Auth, false));
    }
    if tokens.contains("rate_limit")
        || tokens.contains("rate limit")
        || tokens.contains("too_many_requests")
    {
        return Some((ErrorKind::RateLimit, true));
    }
    if tokens.contains("timeout") || tokens.contains("timed_out") {
        return Some((ErrorKind::Timeout, true));
    }
    if tokens.contains("not_found") {
        return Some((ErrorKind::NotFound, false));
    }
    if tokens.contains("invalid_request") || tokens.contains("bad_request") {
        return Some((ErrorKind::InvalidRequest, false));
    }
    if tokens.contains("api_error")
        || tokens.contains("server_error")
        || tokens.contains("overloaded")
        || tokens.contains("internal_error")
    {
        return Some((ErrorKind::Upstream, true));
    }
    None
}

/// Classify a provider-supplied stream error into the structured taxonomy.
/// Anthropic/OpenAI error objects usually carry an error type/code and may
/// include an HTTP-like status; classify those like HTTP failures first and
/// fall back to message heuristics for overflow and rate-limit wording.
pub(crate) fn provider_error_from_message(message: String, meta: StreamErrorMeta<'_>) -> LoomError {
    let stored_code = non_empty(meta.code).or_else(|| non_empty(meta.error_type));
    let mut error = LoomError::new(ErrorKind::Upstream, message).with_phase(ErrorPhase::Stream);
    if let Some(code) = stored_code {
        error = error.with_provider_code(code);
    }
    let lowered_message = error.message.to_lowercase();
    let lowered_code = non_empty(meta.code).unwrap_or_default().to_lowercase();
    let lowered_type = non_empty(meta.error_type)
        .unwrap_or_default()
        .to_lowercase();
    let code_overflow =
        code_indicates_overflow(&lowered_code) || code_indicates_overflow(&lowered_type);
    let structured = meta
        .status
        .map(status_classification)
        .or_else(|| token_classification(&format!("{lowered_code} {lowered_type}")));
    // A structured rate-limit/auth/timeout classification or throttling
    // wording wins over the message-only overflow heuristic; explicit overflow
    // codes still take precedence, and overflow wording still wins over a
    // generic invalid_request classification.
    let structured_preempts_overflow = matches!(
        structured,
        Some((ErrorKind::RateLimit, _))
            | Some((ErrorKind::Auth, _))
            | Some((ErrorKind::Timeout, _))
    );
    let message_overflow = !structured_preempts_overflow
        && !is_throttle_wording(&lowered_message)
        && error.is_context_overflow();
    if code_overflow || message_overflow {
        error.kind = ErrorKind::ContextOverflow;
        error.retryable = false;
    } else if let Some((kind, retryable)) = structured {
        error.kind = kind;
        error.retryable = retryable;
    } else if is_throttle_wording(&lowered_message) {
        error.kind = ErrorKind::RateLimit;
        error.retryable = true;
    } else if lowered_message.contains("invalid x-api-key")
        || lowered_message.contains("invalid api key")
        || lowered_message.contains("incorrect api key")
        || lowered_message.contains("unauthorized")
    {
        error.kind = ErrorKind::Auth;
        error.retryable = false;
    } else if lowered_message.contains("timed out") || lowered_message.contains("timeout") {
        error.kind = ErrorKind::Timeout;
        error.retryable = true;
    }
    if error.kind != ErrorKind::ContextOverflow
        && (meta.status == Some(402)
            || is_quota_exhausted(error.provider_code.as_deref(), &lowered_message))
    {
        error.kind = ErrorKind::QuotaExhausted;
        error.retryable = false;
    }
    if let Some(status) = meta.status {
        error = crate::errors::attach_http_status(error, status);
    }
    error
}

/// Retryable stream transport/framing failure: truncated SSE, missing terminal
/// event, or malformed SSE JSON. `RetryMiddleware` only retries this when no
/// assistant content has been emitted yet.
pub(crate) fn stream_transport_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Upstream, message)
        .with_retryable(true)
        .with_phase(ErrorPhase::Stream)
}

/// Non-retryable provider content-filter/refusal terminal stop.
pub(crate) fn stream_content_filtered_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::ContentFiltered, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Stream)
}

/// Non-retryable terminal stream error (unknown stop/finish reason,
/// `response.cancelled`, unattributed `response.failed`, or missing stop
/// metadata on a completed frame).
pub(crate) fn stream_terminal_error(message: impl Into<String>) -> LoomError {
    LoomError::new(ErrorKind::Upstream, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Stream)
}

const MAX_ARGS_SNIPPET_CHARS: usize = 200;

fn truncate_snippet(raw: &str) -> String {
    let mut chars = raw.chars();
    let snippet: String = chars.by_ref().take(MAX_ARGS_SNIPPET_CHARS).collect();
    if chars.next().is_some() {
        format!("{snippet}...")
    } else {
        snippet
    }
}

/// Parse streamed tool-call arguments into a [`ContentBlock::ToolCall`].
///
/// On `StopReason::MaxTokens`, unparseable arguments degrade to `{}` with no
/// `arguments_error` because core already answers every call in a truncated
/// message with a synthetic error. On all other stop reasons, invalid JSON
/// becomes a malformed tool call carrying a structured error so the batch can
/// return an `InvalidRequest` tool result without aborting the stream or
/// sibling calls.
pub(crate) fn build_tool_call_block(
    id: impl Into<String>,
    name: impl Into<String>,
    raw_args: &str,
    stop_reason: Option<&StopReason>,
) -> ContentBlock {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() {
        return ContentBlock::tool_call(id, name, json!({}));
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(value) => ContentBlock::tool_call(id, name, value),
        Err(_) if matches!(stop_reason, Some(StopReason::MaxTokens)) => {
            ContentBlock::tool_call(id, name, json!({}))
        }
        Err(error) => {
            let snippet = truncate_snippet(trimmed);
            ContentBlock::malformed_tool_call(
                id,
                name,
                format!("invalid tool arguments JSON: {error} (raw: {snippet})"),
            )
        }
    }
}

/// Coerce outbound tool-call arguments to a JSON object so legacy or
/// malformed transcript entries cannot trigger provider HTTP 400 errors.
pub(crate) fn ensure_json_object(arguments: &Value) -> Value {
    if arguments.is_object() {
        arguments.clone()
    } else {
        json!({})
    }
}

pub(crate) enum NextOutcome<T> {
    Item(T),
    Eof,
    Cancelled,
    TimedOut,
}

/// Await the next stream item, racing it against cancellation and an optional
/// per-chunk idle timeout.
pub(crate) async fn next_stream_or_cancel_with_timeout<S>(
    mut stream: Pin<&mut S>,
    cancel: &CancellationToken,
    idle_timeout: Option<Duration>,
) -> NextOutcome<S::Item>
where
    S: Stream + ?Sized,
{
    if cancel.is_cancelled() {
        return NextOutcome::Cancelled;
    }
    let next_fut = stream.next();
    futures::pin_mut!(next_fut);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    let Some(timeout) = idle_timeout else {
        return match futures::future::select(next_fut, cancel_fut).await {
            Either::Left((Some(item), _)) => NextOutcome::Item(item),
            Either::Left((None, _)) => NextOutcome::Eof,
            Either::Right(_) => NextOutcome::Cancelled,
        };
    };
    let delay = futures_timer::Delay::new(timeout);
    futures::pin_mut!(delay);
    let next_or_cancel = futures::future::select(next_fut, cancel_fut);
    match futures::future::select(next_or_cancel, delay).await {
        Either::Left((Either::Left((Some(item), _)), _)) => NextOutcome::Item(item),
        Either::Left((Either::Left((None, _)), _)) => NextOutcome::Eof,
        Either::Left((Either::Right(_), _)) => NextOutcome::Cancelled,
        Either::Right(_) => NextOutcome::TimedOut,
    }
}

/// Canonical error emitted when a provider stream exceeds its configured idle
/// timeout.
pub(crate) fn stream_idle_timeout_error() -> LoomError {
    LoomError::new(ErrorKind::Timeout, "provider stream idle timeout")
        .with_retryable(true)
        .with_phase(ErrorPhase::Stream)
}

/// Await a one-shot future while racing it against cancellation. `Err(())`
/// means the token was cancelled before the future completed.
pub(crate) async fn race_cancel<F: Future>(
    future: F,
    cancel: &CancellationToken,
) -> Result<F::Output, ()> {
    if cancel.is_cancelled() {
        return Err(());
    }
    let future = Box::pin(future);
    let cancel_fut = cancel.cancelled();
    futures::pin_mut!(cancel_fut);
    match futures::future::select(future, cancel_fut).await {
        Either::Left((output, _)) => Ok(output),
        Either::Right(_) => Err(()),
    }
}

/// Map a thinking budget to the provider reasoning-effort vocabulary used by
/// the OpenAI adapters. A missing budget keeps the historical "medium" value.
pub(crate) fn reasoning_effort(budget_tokens: Option<u32>) -> &'static str {
    match budget_tokens {
        None => "medium",
        Some(0..=1024) => "low",
        Some(1025..=4096) => "medium",
        Some(_) => "high",
    }
}

pub(crate) fn json_f32(value: f32) -> serde_json::Value {
    // `f32` widened to `f64` by serde_json produces artifacts like
    // 0.20000000298023224; round-trip through the shortest decimal form
    // instead so 0.2 serializes as 0.2.
    serde_json::from_str::<serde_json::Value>(&value.to_string())
        .unwrap_or_else(|_| serde_json::json!(value))
}

/// Text carried by a block that providers render as plain text. Hints are
/// user-facing guidance, so they map to text like `Text`; `Custom` blocks are
/// app-only and never reach providers.
pub(crate) fn text_of_block(block: &ContentBlock) -> Option<&str> {
    match block {
        ContentBlock::Text { text } => Some(text),
        ContentBlock::Hint { hint } => Some(hint),
        _ => None,
    }
}

pub(crate) fn join_text_blocks(blocks: &[ContentBlock], separator: &str) -> String {
    join_text_blocks_iter(blocks.iter(), separator)
}

pub(crate) fn join_text_blocks_iter<'a>(
    blocks: impl Iterator<Item = &'a ContentBlock>,
    separator: &str,
) -> String {
    let mut out = String::new();
    let mut first = true;
    for block in blocks {
        if let Some(text) = text_of_block(block)
            && !text.trim().is_empty()
        {
            if !first {
                out.push_str(separator);
            }
            out.push_str(text);
            first = false;
        }
    }
    out
}

/// True only when an S3 ephemeral message carries explicit
/// `ContextTrust::Trusted` provenance. Unattributed (`None`) and untrusted
/// messages fail closed to `"user"`.
pub(crate) fn is_trusted_ephemeral(message: &Message) -> bool {
    message
        .provenance
        .as_ref()
        .is_some_and(|p| p.trust == ContextTrust::Trusted)
}

/// True when an assistant message was produced by a different provider or
/// model than the request target, so its thinking blocks (and signatures)
/// cannot be replayed. Messages without metadata keep legacy behavior.
pub(crate) fn has_foreign_source(message: &Message, provider: &str, model: &str) -> bool {
    if message.role != Role::Assistant {
        return false;
    }
    let provider_differs = message
        .provider
        .as_deref()
        .is_some_and(|recorded| recorded != provider);
    let model_differs = message
        .model
        .as_deref()
        .is_some_and(|recorded| recorded != model);
    provider_differs || model_differs
}

/// Iterate over the blocks of a message that may be encoded for the target
/// provider/model, dropping foreign-thinking blocks without mutating the
/// original message.
pub(crate) fn outbound_blocks<'a>(
    message: &'a Message,
    provider: &str,
    model: &str,
) -> impl Iterator<Item = &'a ContentBlock> + 'a {
    let drop_thinking = has_foreign_source(message, provider, model);
    message
        .content
        .iter()
        .filter(move |block| !(drop_thinking && matches!(block, ContentBlock::Thinking { .. })))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(provider: Option<&str>, model: Option<&str>) -> Message {
        let mut message = Message::assistant(vec![
            ContentBlock::Thinking {
                thinking: "thought".into(),
                signature: Some("sig".into()),
            },
            ContentBlock::text("text"),
            ContentBlock::tool_call("call_1", "read", serde_json::json!({})),
        ]);
        message.provider = provider.map(str::to_string);
        message.model = model.map(str::to_string);
        message
    }

    fn has_thinking<'a>(mut blocks: impl Iterator<Item = &'a ContentBlock>) -> bool {
        blocks.any(|block| matches!(block, ContentBlock::Thinking { .. }))
    }

    #[test]
    fn outbound_blocks_keeps_same_source_and_legacy_thinking() {
        for message in [
            assistant(Some("anthropic"), Some("claude-sonnet-4-5")),
            assistant(None, None),
        ] {
            assert!(!has_foreign_source(
                &message,
                "anthropic",
                "claude-sonnet-4-5"
            ));
        }
        let same = assistant(Some("anthropic"), Some("claude-sonnet-4-5"));
        let blocks: Vec<&ContentBlock> =
            outbound_blocks(&same, "anthropic", "claude-sonnet-4-5").collect();
        assert_eq!(blocks.len(), 3);
        assert!(has_thinking(blocks.iter().copied()));
    }

    #[test]
    fn outbound_blocks_drops_foreign_thinking_and_preserves_rest() {
        for (provider, model) in [
            ("anthropic", "claude-sonnet-4-5"),
            ("openai", "gpt-4o"),
            ("openai-responses", "gpt-4.1"),
        ] {
            let foreign = assistant(Some("foreign-provider"), Some("foreign-model"));
            assert!(has_foreign_source(&foreign, provider, model));
            let blocks: Vec<&ContentBlock> = outbound_blocks(&foreign, provider, model).collect();
            assert_eq!(blocks.len(), 2);
            assert!(matches!(blocks[0], ContentBlock::Text { .. }));
            assert!(matches!(blocks[1], ContentBlock::ToolCall { .. }));
        }
    }
}
