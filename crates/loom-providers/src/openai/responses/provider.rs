use loom_core::{ModelProvider, ModelRequest, ModelStream};

use super::DEFAULT_PROVIDER_NAME;
use super::request::build_openai_responses_request_for_provider;
use super::stream::ResponsesState;
use crate::auth::AuthStyle;
use crate::catalog::WireApi;
use crate::images::OPENAI_MEDIA_LIMITS;
use crate::openai::DEFAULT_BASE_URL;
use crate::provider_core::{EndpointSpec, ProviderCore, delegate_provider_core};
use crate::spec::CacheRetention;
use crate::transport::stream_sse;

#[derive(Clone)]
pub struct OpenAiResponsesProvider {
    core: ProviderCore,
    cache_retention: CacheRetention,
    supports_prompt_cache_retention: Option<bool>,
    supports_developer_role: Option<bool>,
}

delegate_provider_core!(OpenAiResponsesProvider);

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
}

impl ModelProvider for OpenAiResponsesProvider {
    fn name(&self) -> &str {
        self.core.provider_name()
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let config = self.core.transport_config(EndpointSpec {
            api: &WireApi::OpenAiResponses,
            model: &request.model,
            endpoint_path: "/responses",
            error_label: DEFAULT_PROVIDER_NAME,
            auth_style: AuthStyle::Bearer,
            default_headers: vec![("content-type", "application/json")],
            media_limits: OPENAI_MEDIA_LIMITS,
        });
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
