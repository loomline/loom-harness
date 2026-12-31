use loom_core::{ModelProvider, ModelRequest, ModelStream};

use super::DEFAULT_PROVIDER_NAME;
use super::compat::OpenAiChatCompat;
use super::request::build_openai_chat_request_for_provider;
use super::stream::OpenAiState;
use crate::auth::AuthStyle;
use crate::catalog::WireApi;
use crate::images::OPENAI_MEDIA_LIMITS;
use crate::openai::DEFAULT_BASE_URL;
use crate::provider_core::{EndpointSpec, ProviderCore, delegate_provider_core};
use crate::spec::CacheRetention;
use crate::transport::stream_sse;

#[derive(Clone)]
pub struct OpenAiChatProvider {
    core: ProviderCore,
    compat: Option<OpenAiChatCompat>,
    cache_retention: CacheRetention,
}

delegate_provider_core!(OpenAiChatProvider);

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
}

impl ModelProvider for OpenAiChatProvider {
    fn name(&self) -> &str {
        self.core.provider_name()
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        let config = self.core.transport_config(EndpointSpec {
            api: &WireApi::OpenAiChat,
            model: &request.model,
            endpoint_path: "/chat/completions",
            error_label: DEFAULT_PROVIDER_NAME,
            auth_style: AuthStyle::Bearer,
            default_headers: vec![("content-type", "application/json")],
            media_limits: OPENAI_MEDIA_LIMITS,
        });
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
