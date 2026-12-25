//! Provider request hook contracts.
//!
//! Header hooks run per request after auth and custom headers are resolved, so
//! hook headers can add or override entries before the HTTP request is built.
//! Hook failures and invalid header names/values become non-retryable errors
//! and no request is sent.

use std::collections::BTreeMap;
use std::sync::Arc;

use loom_core::{ErrorKind, ErrorPhase, LoomError, Usage};
use serde::{Deserialize, Serialize};

use crate::auth::set_header;

const MAX_ERROR_SUMMARY_CHARS: usize = 500;

/// Normalized, non-streaming HTTP response summary emitted to
/// [`ProviderResponseObserver`]s after a provider HTTP response completes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderHttpResponseObservation {
    pub provider: String,
    pub model: String,
    pub status: u16,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_ms: Option<u64>,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_summary: Option<String>,
}

/// Fail-open observer receiving normalized HTTP response metadata without
/// buffering or modifying the SSE stream.
pub trait ProviderResponseObserver: Send + Sync {
    fn on_response(&self, observation: &ProviderHttpResponseObservation);
}

fn is_sensitive_header_name(lower: &str) -> bool {
    const FORBIDDEN_EXACT: &[&str] = &[
        "authorization",
        "proxy-authorization",
        "cookie",
        "set-cookie",
        "x-api-key",
        "api-key",
        "x-auth-token",
        "x-access-token",
        "x-csrf-token",
        "token",
    ];
    if FORBIDDEN_EXACT.contains(&lower) {
        return true;
    }
    const FORBIDDEN_SUBSTRINGS: &[&str] = &[
        "authorization",
        "cookie",
        "api-key",
        "apikey",
        "secret",
        "password",
        "credential",
        "auth-token",
        "access-token",
        "refresh-token",
        "id-token",
        "bearer",
        "signature",
        "csrf",
        "session",
    ];
    if FORBIDDEN_SUBSTRINGS
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return true;
    }
    // Block singular `*-token` / `*_token` headers while keeping plural LLM
    // rate-limit quota headers like `x-ratelimit-remaining-tokens`.
    lower.ends_with("-token") || lower.ends_with("_token")
}

fn is_allowed_response_header(lower: &str) -> bool {
    if is_sensitive_header_name(lower) {
        return false;
    }
    const ALLOWED_EXACT: &[&str] = &[
        "x-request-id",
        "request-id",
        "retry-after",
        "retry-after-ms",
        "content-type",
        "date",
        "cf-ray",
        "x-should-retry",
    ];
    ALLOWED_EXACT.contains(&lower)
        || lower.starts_with("x-ratelimit-")
        || lower.starts_with("anthropic-ratelimit-")
        || lower.starts_with("openai-")
}

/// Strictly allowlist and redact provider HTTP response headers so secret,
/// credential, cookie, and auth headers are never surfaced to observers.
pub fn redact_response_headers(headers: &reqwest::header::HeaderMap) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    for (name, value) in headers {
        let lower = name.as_str().to_ascii_lowercase();
        if !is_allowed_response_header(&lower) {
            continue;
        }
        let Ok(text) = value.to_str() else {
            continue;
        };
        out.entry(lower)
            .and_modify(|existing: &mut String| {
                existing.push_str(", ");
                existing.push_str(text);
            })
            .or_insert_with(|| text.to_string());
    }
    out
}

pub(crate) fn truncate_observation_summary(text: &str) -> String {
    if text.chars().count() <= MAX_ERROR_SUMMARY_CHARS {
        text.to_string()
    } else {
        let mut snippet: String = text.chars().take(MAX_ERROR_SUMMARY_CHARS).collect();
        snippet.push_str("...");
        snippet
    }
}

/// Notify response observers fail-open: panics are caught and logged so an
/// observer can never interrupt or alter a model request.
pub(crate) fn notify_response_observers(
    observers: &[Arc<dyn ProviderResponseObserver>],
    observation: &ProviderHttpResponseObservation,
) {
    if observers.is_empty() {
        return;
    }
    for observer in observers {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            observer.on_response(observation);
        }));
        if result.is_err() {
            tracing::warn!(
                provider = %observation.provider,
                model = %observation.model,
                status = observation.status,
                "provider response observer panicked; ignoring to preserve request flow"
            );
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderRequestContext {
    pub provider: String,
    pub model: String,
}

pub trait RequestHeaderHook: Send + Sync {
    fn headers(&self, context: &ProviderRequestContext)
    -> Result<Vec<(String, String)>, LoomError>;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StaticHeaderHook {
    headers: Vec<(String, String)>,
}

impl StaticHeaderHook {
    pub fn new(headers: impl IntoIterator<Item = (String, String)>) -> Self {
        Self {
            headers: headers.into_iter().collect(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }
}

impl RequestHeaderHook for StaticHeaderHook {
    fn headers(
        &self,
        _context: &ProviderRequestContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        Ok(self.headers.clone())
    }
}

/// Run hooks in order and merge their headers over the existing header list.
pub(crate) fn apply_header_hooks(
    hooks: &[Arc<dyn RequestHeaderHook>],
    provider: &str,
    model: &str,
    headers: &mut Vec<(String, String)>,
) -> Result<(), LoomError> {
    if hooks.is_empty() {
        return Ok(());
    }
    let context = ProviderRequestContext {
        provider: provider.to_string(),
        model: model.to_string(),
    };
    for hook in hooks {
        let extra = hook.headers(&context).map_err(|error| {
            let error = error.with_retryable(false);
            if error.phase.is_none() {
                error.with_phase(ErrorPhase::Setup)
            } else {
                error
            }
        })?;
        for (name, value) in extra {
            reqwest::header::HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
                config_error(format!(
                    "provider request hook returned invalid header name `{name}`: {error}"
                ))
            })?;
            reqwest::header::HeaderValue::from_str(&value).map_err(|error| {
                config_error(format!(
                    "provider request hook returned invalid value for header `{name}`: {error}"
                ))
            })?;
            set_header(headers, &name, &value);
        }
    }
    Ok(())
}

fn config_error(message: String) -> LoomError {
    LoomError::new(ErrorKind::Config, message)
        .with_retryable(false)
        .with_phase(ErrorPhase::Setup)
}
