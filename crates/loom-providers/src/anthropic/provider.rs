use std::sync::Arc;
use std::time::Duration;

use loom_core::{ModelProvider, ModelRequest, ModelStream};

use super::request::build_anthropic_messages_request_for_provider;
use super::stream::AnthropicState;
use super::{
    ANTHROPIC_EXTENDED_CACHE_TTL_BETA, ANTHROPIC_VERSION, DEFAULT_BASE_URL, DEFAULT_PROVIDER_NAME,
};
use crate::auth::{AuthProvider, AuthStyle, ProviderAuth};
use crate::catalog::{ModelCapabilities, ModelCatalog, WireApi};
use crate::hooks::{ProviderResponseObserver, RequestHeaderHook};
use crate::images::ANTHROPIC_MEDIA_LIMITS;
use crate::provider_core::ProviderCore;
use crate::spec::CacheRetention;
use crate::transport::stream_sse;

#[derive(Clone)]
pub struct AnthropicMessagesProvider {
    pub(crate) core: ProviderCore,
    pub(crate) cache_retention: CacheRetention,
}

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

    pub fn with_provider_name(mut self, name: impl Into<String>) -> Self {
        self.core = self.core.with_provider_name(name);
        self
    }

    /// Replace the provider authentication (API key or OAuth). An auth-level
    /// base URL, when set, overrides the provider base URL.
    pub fn with_auth(mut self, auth: ProviderAuth) -> Self {
        self.core = self.core.with_auth(auth);
        self
    }

    /// Plug in a custom request-signing [`AuthProvider`] (SigV4, ADC, HMAC).
    pub fn with_auth_provider(mut self, provider: Arc<dyn AuthProvider>) -> Self {
        self.core = self.core.with_auth_provider(provider);
        self
    }

    /// Add a custom request header; overrides colliding auth/default headers.
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.core = self.core.with_header(name, value);
        self
    }

    /// Add multiple custom request headers.
    pub fn with_headers(mut self, headers: impl IntoIterator<Item = (String, String)>) -> Self {
        self.core = self.core.with_headers(headers);
        self
    }

    pub fn with_base_url(mut self, base_url: impl Into<String>) -> Self {
        self.core = self.core.with_base_url(base_url);
        self
    }

    pub fn with_client(mut self, client: reqwest::Client) -> Self {
        self.core = self.core.with_client(client);
        self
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

    /// Attach effective model capabilities for request-boundary media and
    /// structured-output gating.
    pub fn with_model_capabilities(mut self, capabilities: ModelCapabilities) -> Self {
        self.core = self.core.with_model_capabilities(capabilities);
        self
    }

    /// Attach a catalog used to resolve effective model capabilities at
    /// request time.
    pub fn with_catalog(mut self, catalog: ModelCatalog) -> Self {
        self.core = self.core.with_catalog(catalog);
        self
    }

    /// Configure an idle timeout enforced while awaiting each SSE chunk.
    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.core = self.core.with_stream_idle_timeout(timeout);
        self
    }

    pub fn stream_idle_timeout(&self) -> Option<Duration> {
        self.core.stream_idle_timeout()
    }

    pub fn base_url(&self) -> &str {
        self.core.base_url()
    }

    pub fn with_header_hook(mut self, hook: Arc<dyn RequestHeaderHook>) -> Self {
        self.core = self.core.with_header_hook(hook);
        self
    }

    pub fn with_header_hooks(
        mut self,
        hooks: impl IntoIterator<Item = Arc<dyn RequestHeaderHook>>,
    ) -> Self {
        self.core = self.core.with_header_hooks(hooks);
        self
    }

    pub fn with_response_observer(mut self, observer: Arc<dyn ProviderResponseObserver>) -> Self {
        self.core = self.core.with_response_observer(observer);
        self
    }

    pub fn with_response_observers(
        mut self,
        observers: impl IntoIterator<Item = Arc<dyn ProviderResponseObserver>>,
    ) -> Self {
        self.core = self.core.with_response_observers(observers);
        self
    }
}

impl ModelProvider for AnthropicMessagesProvider {
    fn name(&self) -> &str {
        self.core.provider_name()
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let mut config = self.core.transport_config(
            &WireApi::AnthropicMessages,
            &request.model,
            "/v1/messages",
            DEFAULT_PROVIDER_NAME,
            AuthStyle::XApiKey,
            vec![
                ("anthropic-version", ANTHROPIC_VERSION),
                ("content-type", "application/json"),
            ],
            ANTHROPIC_MEDIA_LIMITS,
        );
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
