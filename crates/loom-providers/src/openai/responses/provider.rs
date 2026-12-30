use std::sync::Arc;
use std::time::Duration;

use loom_core::{ModelProvider, ModelRequest, ModelStream};

use super::DEFAULT_PROVIDER_NAME;
use super::request::build_openai_responses_request_for_provider;
use super::stream::ResponsesState;
use crate::auth::{AuthProvider, AuthStyle, ProviderAuth};
use crate::catalog::{ModelCapabilities, ModelCatalog, WireApi};
use crate::hooks::{ProviderResponseObserver, RequestHeaderHook};
use crate::images::OPENAI_MEDIA_LIMITS;
use crate::openai::DEFAULT_BASE_URL;
use crate::provider_core::ProviderCore;
use crate::spec::CacheRetention;
use crate::transport::stream_sse;

#[derive(Clone)]
pub struct OpenAiResponsesProvider {
    core: ProviderCore,
    cache_retention: CacheRetention,
    supports_prompt_cache_retention: Option<bool>,
    supports_developer_role: Option<bool>,
}

impl OpenAiResponsesProvider {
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
            cache_retention: CacheRetention::Short,
            supports_prompt_cache_retention: None,
            supports_developer_role: None,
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

    /// Configure prompt-cache retention tier (`None` omits cache routing keys,
    /// `Short` keeps default retention, `Long` emits
    /// `prompt_cache_retention: "24h"` when endpoint compat allows it).
    pub fn with_cache_retention(mut self, retention: CacheRetention) -> Self {
        self.cache_retention = retention;
        self
    }

    pub fn cache_retention(&self) -> CacheRetention {
        self.cache_retention
    }

    /// Override whether this endpoint accepts `prompt_cache_retention: "24h"`.
    /// When unset, inferred lazily from `base_url` (`api.openai.com`).
    pub fn with_supports_prompt_cache_retention(mut self, supported: bool) -> Self {
        self.supports_prompt_cache_retention = Some(supported);
        self
    }

    pub fn supports_prompt_cache_retention(&self) -> bool {
        self.supports_prompt_cache_retention.unwrap_or_else(|| {
            self.core
                .base_url()
                .to_ascii_lowercase()
                .contains("api.openai.com")
        })
    }

    /// Override whether trusted text-only S3 context projects as
    /// `role: "developer"`; when unset, inferred lazily from `base_url`.
    pub fn with_supports_developer_role(mut self, supported: bool) -> Self {
        self.supports_developer_role = Some(supported);
        self
    }

    pub fn supports_developer_role(&self) -> bool {
        self.supports_developer_role.unwrap_or_else(|| {
            self.core
                .base_url()
                .to_ascii_lowercase()
                .contains("api.openai.com")
        })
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

impl ModelProvider for OpenAiResponsesProvider {
    fn name(&self) -> &str {
        self.core.provider_name()
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let config = self.core.transport_config(
            &WireApi::OpenAiResponses,
            &request.model,
            "/responses",
            DEFAULT_PROVIDER_NAME,
            AuthStyle::Bearer,
            vec![("content-type", "application/json")],
            OPENAI_MEDIA_LIMITS,
        );
        let provider_name = config.provider_name.clone();
        let body_provider = provider_name.clone();
        let cache_retention = self.cache_retention;
        let supports_prompt_cache_retention = self.supports_prompt_cache_retention();
        let supports_developer_role = self.supports_developer_role();
        stream_sse(
            config,
            request,
            move |req, caps| {
                build_openai_responses_request_for_provider(
                    req,
                    caps,
                    &body_provider,
                    cache_retention,
                    supports_prompt_cache_retention,
                    supports_developer_role,
                )
            },
            move |req| ResponsesState::new(provider_name, req.model.clone()),
        )
    }
}
