use std::sync::Arc;

use loom_core::{LoomError, ModelProvider};

use super::DEFAULT_BASE_URL;
use super::provider::AnthropicMessagesProvider;
use crate::catalog::{ModelInfo, WireApi};
use crate::factory::WireAdapter;
use crate::provider_core::ProviderCore;
use crate::spec::{ProviderConfig, ProviderSpec};

#[derive(Debug, Default, Clone, Copy)]
pub struct AnthropicMessagesAdapter;

impl WireAdapter for AnthropicMessagesAdapter {
    fn api(&self) -> WireApi {
        WireApi::AnthropicMessages
    }

    fn default_models(&self) -> Vec<ModelInfo> {
        AnthropicMessagesProvider::default_models()
    }

    fn default_api_key_env(&self) -> Option<&'static str> {
        Some("ANTHROPIC_API_KEY")
    }

    fn default_base_url(&self) -> Option<&'static str> {
        Some(DEFAULT_BASE_URL)
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), LoomError> {
        let _ = config.resolved_cache_retention()?;
        Ok(())
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let core = ProviderCore::from_spec("anthropic", DEFAULT_BASE_URL, spec)?;
        let retention = spec.config.resolved_cache_retention()?;
        let mut provider = AnthropicMessagesProvider::from_core(core);
        if let Some(retention) = retention {
            provider = provider.with_cache_retention(retention);
        }
        Ok(Arc::new(provider))
    }
}
