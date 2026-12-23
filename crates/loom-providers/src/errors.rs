use crate::retry_after::parse_retry_after;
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

pub(crate) enum SendOutcome {
    Response(reqwest::Response),
    Error(LoomError),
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
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let body = match crate::shared::race_cancel(response.text(), cancel).await {
                Ok(Ok(body)) => body,
                Ok(Err(_)) => String::new(),
                Err(()) => return SendOutcome::Cancelled,
            };
            SendOutcome::Error(classify_http_error(
                label,
                status,
                retry_after.as_deref(),
                &body,
            ))
        }
        Err(error) => SendOutcome::Error(classify_transport_error(label, &error)),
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
    // HTTP 429 with billing/quota exhaustion and no Retry-After header is
    // non-retryable; when a Retry-After hint is present, keep 429 retryable.
    let quota_non_retryable = !(status == 429 && has_retry_after)
        && crate::shared::is_quota_exhausted(error.provider_code.as_deref(), &lowered_message);
    if error.retryable && quota_non_retryable {
        error.retryable = false;
    }
    error
}

/// Classify a non-success HTTP response using its status code, optional
/// `Retry-After` header value, and body.
pub(crate) fn classify_http_error(
    label: &str,
    status: StatusCode,
    retry_after: Option<&str>,
    body: &str,
) -> LoomError {
    let code = status.as_u16();
    let (kind, retryable) = match code {
        401 | 403 => (ErrorKind::Auth, false),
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
    let message = format_http_error(label, status, body);
    let mut error = attach_http_status(
        LoomError::new(kind, message)
            .with_retryable(retryable)
            .with_phase(ErrorPhase::Transport),
        code,
    );
    let has_retry_after = retry_after.is_some_and(|value| !value.trim().is_empty());
    if let Some(retry_after) = retry_after
        && let Some(delay) = parse_retry_after(retry_after)
    {
        let ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
        error = error.with_retry_after_ms(ms);
    }
    if let Some(provider_code) = provider_code_from_body(body) {
        error = error.with_provider_code(provider_code);
    }
    reclassify_overflow(error, code, has_retry_after, body)
}

/// On HTTP 401 during the initial attempt (`attempt <= 1`, since
/// `ModelAttemptContext` is 1-based by default), ask the auth provider to
/// refresh credentials once. If refresh succeeds (`Ok(true)`), mark the 401
/// error retryable so `RetryMiddleware` performs a single retry.
pub(crate) async fn maybe_refresh_on_401(
    mut error: LoomError,
    attempt: u32,
    auth: &crate::auth::ProviderAuth,
    auth_provider: Option<&std::sync::Arc<dyn crate::auth::AuthProvider>>,
    client: &reqwest::Client,
    cancel: &CancellationToken,
) -> LoomError {
    if attempt > 1 || http_status_of(&error) != Some(401) {
        return error;
    }
    let refresh_fut = async {
        if let Some(signer) = auth_provider {
            signer.on_unauthorized().await
        } else {
            auth.force_refresh(client).await
        }
    };
    match crate::shared::race_cancel(refresh_fut, cancel).await {
        Ok(Ok(true)) => {
            error.retryable = true;
            error
        }
        Ok(Ok(false)) => error,
        Ok(Err(refresh_error)) => refresh_error,
        Err(()) => LoomError::cancel(),
    }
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
