use std::sync::Arc;
use std::time::Duration;

use loom_core::{ModelProvider, ModelRequest, ModelStream};

use super::DEFAULT_PROVIDER_NAME;
use super::compat::OpenAiChatCompat;
use super::request::build_openai_chat_request_for_provider;
use super::stream::OpenAiState;
use crate::auth::{AuthProvider, AuthStyle, ProviderAuth};
use crate::catalog::{ModelCapabilities, ModelCatalog, WireApi};
use crate::hooks::{ProviderResponseObserver, RequestHeaderHook};
use crate::images::OPENAI_MEDIA_LIMITS;
use crate::openai::DEFAULT_BASE_URL;
use crate::provider_core::ProviderCore;
use crate::spec::CacheRetention;
use crate::transport::stream_sse;

#[derive(Clone)]
pub struct OpenAiChatProvider {
    core: ProviderCore,
    compat: Option<OpenAiChatCompat>,
    cache_retention: CacheRetention,
}

impl OpenAiChatProvider {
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
            compat: None,
            cache_retention: CacheRetention::Short,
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

    /// Override Chat Completions compatibility switches; when unset, defaults
    /// are inferred lazily from `base_url`.
    pub fn with_compat(mut self, compat: OpenAiChatCompat) -> Self {
        self.compat = Some(compat);
        self
    }

    pub fn compat(&self) -> OpenAiChatCompat {
        self.compat
            .clone()
            .unwrap_or_else(|| OpenAiChatCompat::from_base_url(self.core.base_url()))
    }

    /// Configure prompt-cache retention tier (`None` omits cache routing keys
    /// and breakpoints, `Short` keeps default retention, `Long` emits
    /// `prompt_cache_retention: "24h"` when `compat.supports_prompt_cache_retention`
    /// is enabled).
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

impl ModelProvider for OpenAiChatProvider {
    fn name(&self) -> &str {
        self.core.provider_name()
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let config = self.core.transport_config(
            &WireApi::OpenAiChat,
            &request.model,
            "/chat/completions",
            DEFAULT_PROVIDER_NAME,
            AuthStyle::Bearer,
            vec![("content-type", "application/json")],
            OPENAI_MEDIA_LIMITS,
        );
        let provider_name = config.provider_name.clone();
        let body_provider = provider_name.clone();
        let compat = self.compat();
        let cache_retention = self.cache_retention;
        let require_finish_reason = compat.require_finish_reason;
        let preferred_reasoning_field = compat.reasoning_field.clone();
        stream_sse(
            config,
            request,
            move |req, caps| {
                build_openai_chat_request_for_provider(
                    req,
                    &compat,
                    caps,
                    &body_provider,
                    cache_retention,
                )
            },
            move |req| {
                OpenAiState::new(
                    provider_name,
                    req.model.clone(),
                    require_finish_reason,
                    preferred_reasoning_field,
                )
            },
        )
    }
}
