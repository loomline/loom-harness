//! Optional read-only provider model metadata discovery (`GET {base_url}/v1/models`).
//!
//! Disabled by default and never blocks session startup: hosts opt in with a
//! short timeout, cache results, and fall back to configured/catalog metadata
//! on any network, auth, or parse failure.

use std::time::Duration;

use loom_core::{ErrorKind, LoomError};
use serde_json::Value;

/// Default timeout for optional `/v1/models` metadata discovery.
pub const DEFAULT_MODEL_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

/// Configuration controlling optional `/v1/models` probing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDiscoveryConfig {
    /// Whether probing is enabled. Defaults to `false` (strictly opt-in).
    pub enabled: bool,
    /// Per-request timeout when probing.
    pub timeout: Duration,
}

impl Default for ModelDiscoveryConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            timeout: DEFAULT_MODEL_DISCOVERY_TIMEOUT,
        }
    }
}

/// Model metadata extracted from a provider's `/v1/models` endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub display_name: Option<String>,
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<usize>,
}

/// Build the normalized models endpoint URL without duplicating a trailing `/v1`.
pub fn models_endpoint_url(base_url: &str) -> String {
    let trimmed = base_url.trim().trim_end_matches('/');
    if trimmed.ends_with("/v1") {
        format!("{trimmed}/models")
    } else {
        format!("{trimmed}/v1/models")
    }
}

/// Parse an OpenAI- or Anthropic-compatible `/v1/models` JSON response.
pub fn parse_models_response(body: &str) -> Result<Vec<DiscoveredModel>, LoomError> {
    let value: Value = serde_json::from_str(body).map_err(|error| {
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!("invalid /v1/models JSON: {error}"),
        )
        .with_retryable(false)
    })?;
    let items = value
        .get("data")
        .and_then(Value::as_array)
        .or_else(|| value.as_array())
        .ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                "invalid /v1/models response: expected `data` array",
            )
            .with_retryable(false)
        })?;
    let mut models = Vec::with_capacity(items.len());
    for item in items {
        let Some(id) = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let display_name = item
            .get("display_name")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let context_window = first_positive_usize(
            item,
            &[
                "context_window",
                "context_length",
                "max_context_length",
                "max_input_tokens",
                "input_token_limit",
            ],
        );
        let max_output_tokens = first_positive_usize(
            item,
            &[
                "max_output_tokens",
                "max_completion_tokens",
                "output_token_limit",
            ],
        );
        models.push(DiscoveredModel {
            id: id.to_string(),
            display_name,
            context_window,
            max_output_tokens,
        });
    }
    Ok(models)
}

/// Probe `GET {base_url}/v1/models` when `config.enabled` is true.
///
/// Returns an empty list immediately when disabled so callers can keep this in
/// a single code path without adding conditional branches.
pub async fn discover_models(
    base_url: &str,
    api_key: Option<&str>,
    config: &ModelDiscoveryConfig,
) -> Result<Vec<DiscoveredModel>, LoomError> {
    if !config.enabled {
        return Ok(Vec::new());
    }
    let url = models_endpoint_url(base_url);
    let client = reqwest::Client::builder()
        .timeout(config.timeout)
        .build()
        .map_err(|error| LoomError::new(ErrorKind::Network, error.to_string()))?;
    let mut request = client.get(&url);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        request = request.bearer_auth(key).header("x-api-key", key);
    }
    let response = request
        .send()
        .await
        .map_err(|error| LoomError::new(ErrorKind::Network, error.to_string()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(LoomError::new(
            ErrorKind::Network,
            format!("model discovery failed with HTTP {status}"),
        ));
    }
    let body = response
        .text()
        .await
        .map_err(|error| LoomError::new(ErrorKind::Network, error.to_string()))?;
    parse_models_response(&body)
}

fn first_positive_usize(item: &Value, keys: &[&str]) -> Option<usize> {
    for key in keys {
        if let Some(n) = item.get(*key).and_then(Value::as_u64)
            && n > 0
        {
            return usize::try_from(n).ok();
        }
    }
    None
}
