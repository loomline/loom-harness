//! Single-attempt provider connectivity probe for onboarding and `/setup`.
//!
//! Makes strictly one lightweight model request (`max_tokens = 1`) bounded by
//! a short timeout and classifies the outcome without retrying or logging any
//! credentials.

use std::time::{Duration, Instant};

use futures::StreamExt;
use loom_core::{
    ContentBlock, ErrorKind, LoomError, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest, Role,
};
use loom_runtime::{ProviderBuildRequest, ResolvedModel, fallback_model_info};

use super::{Config, OnboardingProviderPreset, ProviderSettings};

/// Timeout for a single connectivity probe attempt.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// Classified outcome of one connectivity probe attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// Provider responded without error.
    Ok { latency_ms: u64 },
    /// Authentication or authorization failure (401/403 or `ErrorKind::Auth`).
    AuthError { message: String },
    /// Endpoint/URL or model path failure (404 or invalid URL).
    InvalidEndpoint { message: String },
    /// Transport, DNS, connection refused, or timeout error.
    NetworkError { message: String },
    /// Probe could not be constructed or skipped due to missing credentials.
    Skipped { reason: String },
    /// Any other provider-reported error.
    OtherError { message: String },
}

impl ProbeOutcome {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Ok { .. })
    }

    /// Short single-line summary suitable for CLI or TUI dialogs.
    pub fn summary(&self) -> String {
        match self {
            Self::Ok { latency_ms } => format!("connected ({latency_ms} ms)"),
            Self::AuthError { message } => format!("authentication failed: {message}"),
            Self::InvalidEndpoint { message } => format!("invalid endpoint or model: {message}"),
            Self::NetworkError { message } => format!("network error: {message}"),
            Self::Skipped { reason } => format!("skipped: {reason}"),
            Self::OtherError { message } => format!("probe failed: {message}"),
        }
    }
}

/// Build a transient provider for `preset` and run one lightweight probe call.
pub async fn probe_provider_connection(
    preset: OnboardingProviderPreset,
    model: &str,
    base_url: Option<&str>,
    api_key: Option<&str>,
) -> ProbeOutcome {
    let trimmed_key = api_key.map(str::trim).filter(|s| !s.is_empty());
    if preset.requires_api_key() && trimmed_key.is_none() {
        return ProbeOutcome::Skipped {
            reason: "no API key provided".to_string(),
        };
    }

    let mut cfg = Config {
        provider: Some(preset.slug().to_string()),
        model: Some(model.trim().to_string()),
        base_url: base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string),
        ..Config::default()
    };
    if matches!(
        preset,
        OnboardingProviderPreset::CustomOpenAi | OnboardingProviderPreset::Ollama
    ) {
        cfg.providers.insert(
            preset.slug().to_string(),
            ProviderSettings {
                kind: "openai-compatible".to_string(),
                base_url: cfg.base_url.clone(),
                ..ProviderSettings::default()
            },
        );
    }

    let info = fallback_model_info(model.trim(), preset.slug());
    let resolved = ResolvedModel {
        model: model.trim().to_string(),
        provider: preset.slug().to_string(),
        base_url: cfg.base_url.clone(),
        params: ModelParams::default(),
        info,
    };

    let env_lookup = |key: &str| -> Option<String> {
        if let Some(supplied) = trimmed_key {
            let expected = match preset {
                OnboardingProviderPreset::Anthropic => "ANTHROPIC_API_KEY",
                OnboardingProviderPreset::OpenAi
                | OnboardingProviderPreset::CustomOpenAi
                | OnboardingProviderPreset::Ollama => "OPENAI_API_KEY",
            };
            if key == expected {
                return Some(supplied.to_string());
            }
        }
        std::env::var(key).ok()
    };

    let provider = match super::build_provider(
        &cfg,
        &resolved,
        ProviderBuildRequest::from_env_fn(&env_lookup),
    ) {
        Ok(provider) => provider,
        Err(error) => return classify_probe_error(&error),
    };

    probe_with_provider(provider.as_ref(), model.trim(), PROBE_TIMEOUT).await
}

/// Run a single bounded request against an injected [`ModelProvider`].
pub async fn probe_with_provider(
    provider: &dyn ModelProvider,
    model: &str,
    timeout: Duration,
) -> ProbeOutcome {
    let request = ModelRequest {
        model: model.to_string(),
        messages: vec![Message::new(
            Role::User,
            vec![ContentBlock::Text {
                text: "ok".to_string(),
            }],
        )],
        params: ModelParams {
            max_tokens: Some(1),
            ..ModelParams::default()
        },
        ..ModelRequest::default()
    };

    let start = Instant::now();
    let mut stream = provider.stream(request);
    let result = tokio::time::timeout(timeout, async {
        while let Some(event) = stream.next().await {
            match event {
                ModelEvent::Error(error) => return Err(error),
                ModelEvent::Message(_) | ModelEvent::TextDelta { .. } => return Ok(()),
                _ => {}
            }
        }
        Ok(())
    })
    .await;

    match result {
        Ok(Ok(())) => ProbeOutcome::Ok {
            latency_ms: start.elapsed().as_millis() as u64,
        },
        Ok(Err(error)) => classify_probe_error(&error),
        Err(_) => ProbeOutcome::NetworkError {
            message: format!("timed out after {}s", timeout.as_secs()),
        },
    }
}

/// Classify a [`LoomError`] into a user-facing [`ProbeOutcome`].
pub fn classify_probe_error(error: &LoomError) -> ProbeOutcome {
    let status = error
        .details
        .as_ref()
        .and_then(|d| d.get("http_status"))
        .and_then(|v| v.as_u64());
    let message = error.message.clone();
    match (error.kind, status) {
        (ErrorKind::Auth, _) | (_, Some(401 | 403)) => ProbeOutcome::AuthError { message },
        (_, Some(404)) | (ErrorKind::Config, _) => ProbeOutcome::InvalidEndpoint { message },
        (ErrorKind::Network, _) | (ErrorKind::Timeout, _) => ProbeOutcome::NetworkError { message },
        _ => ProbeOutcome::OtherError { message },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::ModelStream;

    struct FakeProbeProvider(Result<(), LoomError>);

    impl ModelProvider for FakeProbeProvider {
        fn name(&self) -> &str {
            "fake"
        }

        fn stream(&self, _request: ModelRequest) -> ModelStream {
            let event = match &self.0 {
                Ok(()) => ModelEvent::TextDelta {
                    index: 0,
                    delta: "ok".to_string(),
                },
                Err(error) => ModelEvent::Error(error.clone()),
            };
            Box::pin(futures::stream::iter(vec![event]))
        }
    }

    #[tokio::test]
    async fn probe_classifies_success_auth_and_network_errors() {
        let ok_provider = FakeProbeProvider(Ok(()));
        assert!(
            probe_with_provider(&ok_provider, "demo", Duration::from_secs(2))
                .await
                .is_ok()
        );

        let auth_err = LoomError::new(ErrorKind::Auth, "invalid api key");
        let auth_provider = FakeProbeProvider(Err(auth_err));
        assert!(matches!(
            probe_with_provider(&auth_provider, "demo", Duration::from_secs(2)).await,
            ProbeOutcome::AuthError { .. }
        ));

        let not_found = LoomError::new(ErrorKind::InvalidRequest, "not found")
            .with_details(serde_json::json!({ "http_status": 404 }));
        assert!(matches!(
            classify_probe_error(&not_found),
            ProbeOutcome::InvalidEndpoint { .. }
        ));

        let net_err = LoomError::new(ErrorKind::Network, "connection refused");
        assert!(matches!(
            classify_probe_error(&net_err),
            ProbeOutcome::NetworkError { .. }
        ));
    }

    #[tokio::test]
    async fn probe_skips_when_required_key_is_missing() {
        let outcome = probe_provider_connection(
            OnboardingProviderPreset::Anthropic,
            "claude-sonnet-4-5",
            None,
            None,
        )
        .await;
        assert!(matches!(outcome, ProbeOutcome::Skipped { .. }));
    }
}
