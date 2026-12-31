use loom_core::{ErrorKind, ErrorPhase, LoomError, ModelRequest};
use serde::Deserialize;

use super::provider::AnthropicMessagesProvider;
use super::request::build_anthropic_messages_request_for_provider;
use super::{ANTHROPIC_EXTENDED_CACHE_TTL_BETA, ANTHROPIC_VERSION};
use crate::auth::{AuthStyle, apply_headers, merge_csv_header};
use crate::errors::{classify_http_error, classify_stream_read_error, classify_transport_error};
use crate::shared::race_cancel;
use crate::spec::CacheRetention;
use crate::tokens::TokenEstimate;
use crate::transport::{HeaderRequestSpec, prepare_request_headers_for_spec};

#[derive(Deserialize)]
struct CountTokensResponse {
    input_tokens: u64,
}

impl AnthropicMessagesProvider {
    /// Count request input tokens with Anthropic's `POST
    /// /v1/messages/count_tokens` endpoint, which knows the target model's
    /// tokenizer. Errors classify like normal requests; the body is a single
    /// attempt and retries remain with core middleware.
    pub async fn count_tokens(&self, request: &ModelRequest) -> Result<TokenEstimate, LoomError> {
        let mut body = build_anthropic_messages_request_for_provider(
            request,
            self.cache_retention,
            None,
            self.core.provider_name(),
        )?;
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
        let body_text = serde_json::to_string(&body).unwrap_or_else(|_| "{}".to_string());
        let url = format!(
            "{}/v1/messages/count_tokens",
            self.core.base_url().trim_end_matches('/')
        );
        let cancel = &request.attempt.cancel;
        let mut headers = prepare_request_headers_for_spec(
            HeaderRequestSpec {
                auth: self.core.auth(),
                extra_headers: self.core.extra_headers(),
                client: self.core.client(),
                style: AuthStyle::XApiKey,
                defaults: &[
                    ("anthropic-version", ANTHROPIC_VERSION),
                    ("content-type", "application/json"),
                ],
                url: &url,
                body_bytes: body_text.as_bytes(),
            },
            cancel,
        )
        .await?;
        if self.cache_retention == CacheRetention::Long {
            merge_csv_header(
                &mut headers,
                "anthropic-beta",
                ANTHROPIC_EXTENDED_CACHE_TTL_BETA,
            );
        }
        let response = match race_cancel(
            apply_headers(self.core.client().post(&url), &headers)
                .body(body_text)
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
        let raw_headers = response.headers().clone();
        let text = match race_cancel(response.text(), cancel).await {
            Ok(result) => result
                .map_err(|error| classify_stream_read_error("anthropic count_tokens", &error))?,
            Err(()) => return Err(LoomError::cancel()),
        };
        if !status.is_success() {
            return Err(classify_http_error(
                "anthropic count_tokens",
                status,
                &raw_headers,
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
