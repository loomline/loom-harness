use std::collections::BTreeMap;

use crate::hooks::redact_response_headers;
use crate::retry_after::RetryHeaders;
use futures::future::Either;
use loom_core::{CancellationToken, ErrorKind, ErrorPhase, LoomError};
use reqwest::StatusCode;

/// Key under which providers and MCP store an HTTP status code in
/// [`LoomError::details`].
pub const HTTP_STATUS_DETAIL_KEY: &str = "http_status";

/// Attach an HTTP status code to an error's structured details.
pub fn attach_http_status(error: LoomError, status: u16) -> LoomError {
    let mut details = error
        .details
        .clone()
        .unwrap_or_else(|| serde_json::json!({}));
    if let Some(object) = details.as_object_mut() {
        object.insert(
            HTTP_STATUS_DETAIL_KEY.to_string(),
            serde_json::json!(status),
        );
    }
    error.with_details(details)
}

/// Read the HTTP status code attached to an error's structured details.
pub fn http_status_of(error: &LoomError) -> Option<u16> {
    error
        .details
        .as_ref()?
        .get(HTTP_STATUS_DETAIL_KEY)?
        .as_u64()
        .and_then(|value| u16::try_from(value).ok())
}

pub(crate) struct HttpErrorMeta {
    pub(crate) status: u16,
    pub(crate) headers: BTreeMap<String, String>,
}

pub(crate) enum SendOutcome {
    Response(reqwest::Response),
    Error(LoomError, Option<HttpErrorMeta>),
    Cancelled,
}

/// Send exactly one HTTP request. Retries are owned by the core
/// `RetryMiddleware`; providers only classify failures so the middleware can
/// decide whether a retry is safe.
pub(crate) async fn send_once<F>(label: &str, cancel: &CancellationToken, build: F) -> SendOutcome
where
    F: FnOnce() -> reqwest::RequestBuilder,
{
    if cancel.is_cancelled() {
        return SendOutcome::Cancelled;
    }
    let send_fut = Box::pin(build().send());
    let cancel_fut = Box::pin(cancel.cancelled());
    let result = match futures::future::select(send_fut, cancel_fut).await {
        Either::Left((result, _)) => result,
        Either::Right(_) => return SendOutcome::Cancelled,
    };
    match result {
        Ok(response) => {
            let status = response.status();
            if status.is_success() {
                return SendOutcome::Response(response);
            }
            let status_code = status.as_u16();
            let raw_headers = response.headers().clone();
            let redacted_headers = redact_response_headers(&raw_headers);
            let body = match crate::shared::race_cancel(response.text(), cancel).await {
                Ok(Ok(body)) => body,
                Ok(Err(_)) => String::new(),
                Err(()) => return SendOutcome::Cancelled,
            };
            SendOutcome::Error(
                classify_http_error(label, status, &raw_headers, &body),
                Some(HttpErrorMeta {
                    status: status_code,
                    headers: redacted_headers,
                }),
            )
        }
        Err(error) => SendOutcome::Error(classify_transport_error(label, &error), None),
    }
}

fn truncate_snippet(body: &str) -> String {
    const MAX_CHARS: usize = 500;
    if body.chars().count() <= MAX_CHARS {
        body.to_string()
    } else {
        let mut snippet: String = body.chars().take(MAX_CHARS).collect();
        snippet.push_str("...");
        snippet
    }
}

fn provider_error_detail(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = value.get("error");
    if let Some(message) = error
        .and_then(|error| error.get("message"))
        .and_then(|message| message.as_str())
    {
        return Some(message.to_string());
    }
    if let Some(message) = error.and_then(|error| error.as_str()) {
        return Some(message.to_string());
    }
    value
        .get("message")
        .and_then(|message| message.as_str())
        .map(|message| message.to_string())
}

/// Extract the provider's machine-readable error code from a JSON error body.
/// OpenAI puts the specific code in `error.code` and a broader category in
/// `error.type`; Anthropic only sends `error.type`. Prefer the more specific
/// `code` when both exist.
fn provider_code_from_body(body: &str) -> Option<String> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    let error = value.get("error");
    let candidates = [
        error.and_then(|error| error.get("code")),
        error.and_then(|error| error.get("type")),
    ];
    candidates
        .into_iter()
        .flatten()
        .find_map(|candidate| match candidate {
            serde_json::Value::String(code) if !code.is_empty() => Some(code.clone()),
            serde_json::Value::Number(code) => Some(code.to_string()),
            _ => None,
        })
}

pub(crate) fn format_http_error(label: &str, status: StatusCode, body: &str) -> String {
    let detail = provider_error_detail(body).unwrap_or_else(|| truncate_snippet(body.trim()));
    format!("{label} API error (HTTP {}): {detail}", status.as_u16())
}

fn body_codes_indicate_overflow(body: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return false;
    };
    let Some(error) = value.get("error") else {
        return false;
    };
    ["code", "type"].iter().any(|key| {
        error
            .get(*key)
            .and_then(|value| value.as_str())
            .is_some_and(crate::shared::code_indicates_overflow)
    })
}

/// Context-overflow responses arrive as plain HTTP 400s with provider-specific
/// wording; upgrade them so the compaction middleware can recover.
fn reclassify_overflow(
    mut error: LoomError,
    status: u16,
    has_retry_after: bool,
    body: &str,
) -> LoomError {
    let lowered_message = error.message.to_lowercase();
    let code_overflow = body_codes_indicate_overflow(body)
        || error
            .provider_code
            .as_deref()
            .is_some_and(crate::shared::code_indicates_overflow);
    let suppress_message_overflow =
        status == 429 || crate::shared::is_throttle_wording(&lowered_message);
    if error.kind != ErrorKind::ContextOverflow
        && (code_overflow || (!suppress_message_overflow && error.is_context_overflow()))
    {
        error.kind = ErrorKind::ContextOverflow;
        error.retryable = false;
    }
    // Explicit quota/billing exhaustion always classifies as QuotaExhausted
    // and non-retryable, even when a gateway attaches a Retry-After header.
    let _ = has_retry_after;
    if error.kind != ErrorKind::ContextOverflow
        && (status == 402
            || crate::shared::is_quota_exhausted(error.provider_code.as_deref(), &lowered_message))
    {
        error.kind = ErrorKind::QuotaExhausted;
        error.retryable = false;
    }
    error
}

/// Classify a non-success HTTP response using its status code, raw response
/// headers, and body.
pub(crate) fn classify_http_error(
    label: &str,
    status: StatusCode,
    headers: &reqwest::header::HeaderMap,
    body: &str,
) -> LoomError {
    let code = status.as_u16();
    let (kind, retryable) = match code {
        401 | 403 => (ErrorKind::Auth, false),
        402 => (ErrorKind::QuotaExhausted, false),
        429 => (ErrorKind::RateLimit, true),
        408 => (ErrorKind::Timeout, true),
        409 => (ErrorKind::Upstream, true),
        404 => (ErrorKind::NotFound, false),
        // HTTP 413 means the request payload is too large for the provider;
        // classify it as context overflow so compaction can recover.
        413 => (ErrorKind::ContextOverflow, false),
        400..=499 => (ErrorKind::InvalidRequest, false),
        529 => (ErrorKind::Upstream, true),
        500..=599 => (ErrorKind::Upstream, true),
        _ => (ErrorKind::InvalidRequest, false),
    };
    let retry_headers = RetryHeaders::from_header_map(headers);
    let message = format_http_error(label, status, body);
    let mut error = attach_http_status(
        LoomError::new(kind, message)
            .with_retryable(retryable)
            .with_phase(ErrorPhase::Transport),
        code,
    );
    if let Some(request_id) = retry_headers.request_id {
        error = error.with_request_id(request_id);
    }
    let has_retry_after = retry_headers.delay.is_some();
    if let Some(delay) = retry_headers.delay {
        let ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        error = error.with_retry_after_ms(ms);
    }
    if let Some(provider_code) = provider_code_from_body(body) {
        error = error.with_provider_code(provider_code);
    }
    let mut error = reclassify_overflow(error, code, has_retry_after, body);
    // `x-should-retry: false` (fail-closed across duplicates) disables
    // identical-request transient retries. State-changing recoveries (401
    // credential refresh and ContextOverflow compaction) still proceed.
    if retry_headers.should_retry == Some(false) {
        error.retryable = false;
    }
    error
}

/// Failure to reach the provider (DNS, connection refused, TLS, request
/// timeout). Always retryable; the core retry middleware decides how often.
pub(crate) fn classify_transport_error(label: &str, error: &reqwest::Error) -> LoomError {
    let kind = if error.is_timeout() {
        ErrorKind::Timeout
    } else {
        ErrorKind::Network
    };
    LoomError::new(kind, format!("{label} request failed: {error}"))
        .with_phase(ErrorPhase::Transport)
}

/// Failure while reading the response body after the status line succeeded.
pub(crate) fn classify_stream_read_error(label: &str, error: &reqwest::Error) -> LoomError {
    let kind = if error.is_timeout() {
        ErrorKind::Timeout
    } else {
        ErrorKind::Network
    };
    LoomError::new(kind, format!("{label} stream read error: {error}"))
        .with_phase(ErrorPhase::Stream)
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

    use super::*;

    #[test]
    fn classify_http_error_honors_should_retry_false_request_id_and_quota_precedence() {
        let mut headers = HeaderMap::new();
        headers.append(
            HeaderName::from_static("x-should-retry"),
            HeaderValue::from_static("true"),
        );
        headers.append(
            HeaderName::from_static("x-should-retry"),
            HeaderValue::from_static("FALSE"),
        );
        headers.insert("retry-after-ms", HeaderValue::from_static("175"));
        headers.insert("x-request-id", HeaderValue::from_static("req-xyz"));
        let err = classify_http_error(
            "anthropic",
            StatusCode::TOO_MANY_REQUESTS,
            &headers,
            r#"{"error":{"type":"rate_limit_error","message":"slow down"}}"#,
        );
        assert_eq!(err.kind, ErrorKind::RateLimit);
        assert!(!err.retryable);
        assert_eq!(err.retry_after_ms, Some(175));
        assert_eq!(err.request_id.as_deref(), Some("req-xyz"));
        assert_eq!(http_status_of(&err), Some(429));

        // Explicit quota/spend-cap token stays QuotaExhausted even with Retry-After.
        let mut quota_headers = HeaderMap::new();
        quota_headers.insert("retry-after", HeaderValue::from_static("5"));
        quota_headers.insert("request-id", HeaderValue::from_static("req-quota"));
        let err = classify_http_error(
            "openai",
            StatusCode::TOO_MANY_REQUESTS,
            &quota_headers,
            r#"{"error":{"code":"insufficient_quota","message":"You exceeded your current quota"}}"#,
        );
        assert_eq!(err.kind, ErrorKind::QuotaExhausted);
        assert!(!err.retryable);
        assert_eq!(err.request_id.as_deref(), Some("req-quota"));

        let err = classify_http_error(
            "openai",
            StatusCode::TOO_MANY_REQUESTS,
            &quota_headers,
            r#"{"error":{"code":"spend_cap_exceeded","message":"monthly spend cap hit"}}"#,
        );
        assert_eq!(err.kind, ErrorKind::QuotaExhausted);
        assert!(!err.retryable);
    }
}
