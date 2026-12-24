//! Wire-protocol adapter registry and provider factory.

use std::collections::BTreeMap;
use std::sync::Arc;

use loom_core::{LoomError, ModelProvider};

use crate::anthropic::AnthropicProvider;
use crate::catalog::{ModelCatalog, ModelInfo, WireApi};
use crate::openai::OpenAiProvider;
use crate::openai_responses::OpenAiResponsesProvider;
use crate::spec::{ProviderAuthSpec, ProviderConfig, ProviderSpec};

/// Factory adapter for one wire protocol.
pub trait WireAdapter: Send + Sync {
    fn api(&self) -> WireApi;

    fn default_models(&self) -> Vec<ModelInfo> {
        Vec::new()
    }

    fn default_api_key_env(&self) -> Option<&'static str> {
        None
    }

    fn default_base_url(&self) -> Option<&'static str> {
        None
    }

    fn validate(&self, _config: &ProviderConfig) -> Result<(), LoomError> {
        Ok(())
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError>;
}

/// Registry mapping canonical [`WireApi`] keys to [`WireAdapter`] builders.
#[derive(Clone, Default)]
pub struct ProviderFactory {
    adapters: BTreeMap<WireApi, Arc<dyn WireAdapter>>,
}

impl ProviderFactory {
    pub fn new() -> Self {
        Self {
            adapters: BTreeMap::new(),
        }
    }

    /// Construct a factory pre-populated with the three built-in wire adapters.
    /// Adapters are stateless so this performs no network or TLS initialization.
    pub fn builtin() -> Self {
        let mut factory = Self::new();
        factory.register(Arc::new(AnthropicMessagesAdapter));
        factory.register(Arc::new(OpenAiChatAdapter));
        factory.register(Arc::new(OpenAiResponsesAdapter));
        factory
    }

    pub fn register(&mut self, adapter: Arc<dyn WireAdapter>) {
        let key = canonicalize_api(&adapter.api());
        self.adapters.insert(key, adapter);
    }

    pub fn remove(&mut self, api: &WireApi) -> Option<Arc<dyn WireAdapter>> {
        let key = canonicalize_api(api);
        self.adapters.remove(&key)
    }

    pub fn adapter(&self, api: &WireApi) -> Option<&Arc<dyn WireAdapter>> {
        let key = canonicalize_api(api);
        self.adapters.get(&key)
    }

    pub fn apis(&self) -> impl Iterator<Item = &WireApi> {
        self.adapters.keys()
    }

    pub fn validate(&self, config: &ProviderConfig) -> Result<(), LoomError> {
        let adapter = self.require_adapter(&config.api)?;
        adapter.validate(config)
    }

    pub fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let adapter = self.require_adapter(&spec.config.api)?;
        adapter.validate(&spec.config)?;
        adapter.build(spec)
    }

    /// Compose default models from all registered adapters in deterministic
    /// `BTreeMap<WireApi, _>` key order (`AnthropicMessages < OpenAiChat <
    /// OpenAiResponses`).
    pub fn builtin_catalog(&self) -> ModelCatalog {
        let mut catalog = ModelCatalog::new();
        for adapter in self.adapters.values() {
            for info in adapter.default_models() {
                catalog.insert(info);
            }
        }
        catalog
    }

    fn require_adapter(&self, api: &WireApi) -> Result<&Arc<dyn WireAdapter>, LoomError> {
        let key = canonicalize_api(api);
        self.adapters.get(&key).ok_or_else(|| {
            LoomError::config(format!(
                "no wire adapter registered for api `{}`",
                key.as_str()
            ))
        })
    }
}

fn canonicalize_api(api: &WireApi) -> WireApi {
    WireApi::parse(api.as_str())
}

fn require_auth(spec: &ProviderSpec) -> Result<&ProviderAuthSpec, LoomError> {
    spec.auth.as_ref().ok_or_else(|| {
        LoomError::config(format!(
            "provider `{}` ({}) requires authentication",
            spec.config.provider, spec.config.api
        ))
    })
}

fn configured_base_url(config: &ProviderConfig) -> Option<&str> {
    config
        .base_url
        .as_deref()
        .map(str::trim)
        .filter(|url| !url.is_empty())
}

struct AnthropicMessagesAdapter;

impl WireAdapter for AnthropicMessagesAdapter {
    fn api(&self) -> WireApi {
        WireApi::AnthropicMessages
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        AnthropicProvider::default_models()
    }

    fn default_api_key_env(&self) -> Option<&'static str> {
        Some("ANTHROPIC_API_KEY")
    }

    fn default_base_url(&self) -> Option<&'static str> {
        Some("https://api.anthropic.com")
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), LoomError> {
        let _ = config.prompt_cache()?;
        Ok(())
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let auth = require_auth(spec)?;
        let prompt_cache = spec.config.prompt_cache()?;
        let mut provider = AnthropicProvider::from_api_key("");
        match auth {
            ProviderAuthSpec::Standard(standard) => provider = provider.with_auth(standard.clone()),
            ProviderAuthSpec::Custom(signer) => {
                provider = provider.with_auth_provider(signer.clone());
            }
        }
        // Apply explicit config base_url after with_auth so it overrides auth.base_url().
        if let Some(base_url) = configured_base_url(&spec.config) {
            provider = provider.with_base_url(base_url);
        }
        if !spec.headers.is_empty() {
            provider = provider.with_headers(spec.headers.clone());
        }
        if let Some(client) = &spec.client {
            provider = provider.with_client(client.clone());
        }
        if let Some(capabilities) = &spec.capabilities {
            provider = provider.with_model_capabilities(capabilities.clone());
        }
        if let Some(catalog) = &spec.catalog {
            provider = provider.with_catalog(catalog.clone());
        }
        if let Some(timeout) = spec.stream_idle_timeout {
            provider = provider.with_stream_idle_timeout(timeout);
        }
        if !spec.header_hooks.is_empty() {
            provider = provider.with_header_hooks(spec.header_hooks.clone());
        }
        if let Some(enabled) = prompt_cache {
            provider = provider.with_prompt_cache(enabled);
        }
        Ok(Arc::new(provider))
    }
}

struct OpenAiChatAdapter;

impl WireAdapter for OpenAiChatAdapter {
    fn api(&self) -> WireApi {
        WireApi::OpenAiChat
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        OpenAiProvider::default_models()
    }

    fn default_api_key_env(&self) -> Option<&'static str> {
        Some("OPENAI_API_KEY")
    }

    fn default_base_url(&self) -> Option<&'static str> {
        Some("https://api.openai.com/v1")
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), LoomError> {
        let _ = config.openai_compat()?;
        Ok(())
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let auth = require_auth(spec)?;
        let compat = spec.config.openai_compat()?;
        let mut provider = OpenAiProvider::from_api_key("");
        match auth {
            ProviderAuthSpec::Standard(standard) => provider = provider.with_auth(standard.clone()),
            ProviderAuthSpec::Custom(signer) => {
                provider = provider.with_auth_provider(signer.clone());
            }
        }
        // Apply explicit config base_url after with_auth so it overrides auth.base_url().
        if let Some(base_url) = configured_base_url(&spec.config) {
            provider = provider.with_base_url(base_url);
        }
        if !spec.headers.is_empty() {
            provider = provider.with_headers(spec.headers.clone());
        }
        if let Some(client) = &spec.client {
            provider = provider.with_client(client.clone());
        }
        if let Some(capabilities) = &spec.capabilities {
            provider = provider.with_model_capabilities(capabilities.clone());
        }
        if let Some(catalog) = &spec.catalog {
            provider = provider.with_catalog(catalog.clone());
        }
        if let Some(timeout) = spec.stream_idle_timeout {
            provider = provider.with_stream_idle_timeout(timeout);
        }
        if !spec.header_hooks.is_empty() {
            provider = provider.with_header_hooks(spec.header_hooks.clone());
        }
        if let Some(compat) = compat {
            provider = provider.with_compat(compat);
        }
        Ok(Arc::new(provider))
    }
}

struct OpenAiResponsesAdapter;

impl WireAdapter for OpenAiResponsesAdapter {
    fn api(&self) -> WireApi {
        WireApi::OpenAiResponses
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        OpenAiResponsesProvider::default_models()
    }

    fn default_api_key_env(&self) -> Option<&'static str> {
        Some("OPENAI_API_KEY")
    }

    fn default_base_url(&self) -> Option<&'static str> {
        Some("https://api.openai.com/v1")
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let auth = require_auth(spec)?;
        let mut provider = OpenAiResponsesProvider::from_api_key("");
        match auth {
            ProviderAuthSpec::Standard(standard) => provider = provider.with_auth(standard.clone()),
            ProviderAuthSpec::Custom(signer) => {
                provider = provider.with_auth_provider(signer.clone());
            }
        }
        // Apply explicit config base_url after with_auth so it overrides auth.base_url().
        if let Some(base_url) = configured_base_url(&spec.config) {
            provider = provider.with_base_url(base_url);
        }
        if !spec.headers.is_empty() {
            provider = provider.with_headers(spec.headers.clone());
        }
        if let Some(client) = &spec.client {
            provider = provider.with_client(client.clone());
        }
        if let Some(capabilities) = &spec.capabilities {
            provider = provider.with_model_capabilities(capabilities.clone());
        }
        if let Some(catalog) = &spec.catalog {
            provider = provider.with_catalog(catalog.clone());
        }
        if let Some(timeout) = spec.stream_idle_timeout {
            provider = provider.with_stream_idle_timeout(timeout);
        }
        if !spec.header_hooks.is_empty() {
            provider = provider.with_header_hooks(spec.header_hooks.clone());
        }
        Ok(Arc::new(provider))
    }
}
