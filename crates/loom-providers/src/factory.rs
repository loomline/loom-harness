//! Wire-protocol adapter registry and provider factory.

use std::collections::BTreeMap;
use std::sync::Arc;

use loom_core::{LoomError, ModelProvider};

use crate::anthropic::AnthropicProvider;
use crate::catalog::{ModelCatalog, ModelInfo, WireApi};
use crate::openai::OpenAiProvider;
use crate::openai_responses::OpenAiResponsesProvider;
use crate::provider_core::ProviderCore;
use crate::spec::{ProviderConfig, ProviderSpec};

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
        Some(crate::anthropic::DEFAULT_BASE_URL)
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), LoomError> {
        let _ = config.prompt_cache()?;
        Ok(())
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let core = ProviderCore::from_spec("anthropic", crate::anthropic::DEFAULT_BASE_URL, spec)?;
        let prompt_cache = spec.config.prompt_cache()?;
        let mut provider = AnthropicProvider::from_core(core);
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
        Some(crate::openai::DEFAULT_BASE_URL)
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), LoomError> {
        let _ = config.openai_compat()?;
        Ok(())
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let core = ProviderCore::from_spec("openai", crate::openai::DEFAULT_BASE_URL, spec)?;
        let compat = spec.config.openai_compat()?;
        let mut provider = OpenAiProvider::from_core(core);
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
        Some(crate::openai_responses::DEFAULT_BASE_URL)
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let core = ProviderCore::from_spec(
            "openai-responses",
            crate::openai_responses::DEFAULT_BASE_URL,
            spec,
        )?;
        Ok(Arc::new(OpenAiResponsesProvider::from_core(core)))
    }
}
