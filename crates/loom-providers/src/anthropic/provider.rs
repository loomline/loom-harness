use loom_core::{ModelProvider, ModelRequest, ModelStream};

use super::request::build_anthropic_messages_request_for_provider;
use super::stream::AnthropicState;
use super::{
    ANTHROPIC_EXTENDED_CACHE_TTL_BETA, ANTHROPIC_VERSION, DEFAULT_BASE_URL, DEFAULT_PROVIDER_NAME,
};
use crate::auth::AuthStyle;
use crate::catalog::WireApi;
use crate::images::ANTHROPIC_MEDIA_LIMITS;
use crate::provider_core::{EndpointSpec, ProviderCore, delegate_provider_core};
use crate::spec::CacheRetention;
use crate::transport::stream_sse;

#[derive(Clone)]
pub struct AnthropicMessagesProvider {
    pub(crate) core: ProviderCore,
    pub(crate) cache_retention: CacheRetention,
}

delegate_provider_core!(AnthropicMessagesProvider);

impl AnthropicMessagesProvider {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self::from_api_key(api_key)
    }

    pub fn from_api_key(api_key: impl Into<String>) -> Self {
        Self::from_core(ProviderCore::from_api_key(
            DEFAULT_PROVIDER_NAME,
            DEFAULT_BASE_URL,
            api_key,
        ))
    }

    pub(crate) fn from_core(core: ProviderCore) -> Self {
        Self {
            core,
            cache_retention: CacheRetention::None,
        }
    }

    /// Opt into up to three ephemeral prompt caching breakpoints: the last tool
    /// definition, the rendered system prompt, and the last allowed content
    /// block of S1+S2 (`request.messages`, anchored before `ephemeral_tail`).
    /// Defaults to off so request bodies stay byte-for-byte stable unless a
    /// caller explicitly enables caching.
    pub fn with_prompt_cache(mut self, prompt_cache: bool) -> Self {
        self.cache_retention = if prompt_cache {
            CacheRetention::Short
        } else {
            CacheRetention::None
        };
        self
    }

    /// Configure prompt-cache retention tier (`None`, `Short` = 5m, `Long` = 1h
    /// with the `extended-cache-ttl-2025-04-11` beta header).
    pub fn with_cache_retention(mut self, retention: CacheRetention) -> Self {
        self.cache_retention = retention;
        self
    }

    pub fn cache_retention(&self) -> CacheRetention {
        self.cache_retention
    }
}

impl ModelProvider for AnthropicMessagesProvider {
    fn name(&self) -> &str {
        self.core.provider_name()
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let mut config = self.core.transport_config(EndpointSpec {
            api: &WireApi::AnthropicMessages,
            model: &request.model,
            endpoint_path: "/v1/messages",
            error_label: DEFAULT_PROVIDER_NAME,
            auth_style: AuthStyle::XApiKey,
            default_headers: vec![
                ("anthropic-version", ANTHROPIC_VERSION),
                ("content-type", "application/json"),
            ],
            media_limits: ANTHROPIC_MEDIA_LIMITS,
        });
        if self.cache_retention == CacheRetention::Long {
            config
                .merge_csv_headers
                .push(("anthropic-beta", ANTHROPIC_EXTENDED_CACHE_TTL_BETA));
        }
        let provider_name = config.provider_name.clone();
        let cache_retention = self.cache_retention;
        let body_provider = provider_name.clone();
        stream_sse(
            config,
            request,
            move |req, caps| {
                build_anthropic_messages_request_for_provider(
                    req,
                    cache_retention,
                    caps,
                    &body_provider,
                )
            },
            move |req| AnthropicState::new(provider_name, req.model.clone()),
        )
    }
}
