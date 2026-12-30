use std::sync::Arc;

use loom_core::{LoomError, ModelProvider};

use super::DEFAULT_PROVIDER_NAME;
use super::provider::OpenAiResponsesProvider;
use crate::catalog::{ModelInfo, WireApi};
use crate::factory::WireAdapter;
use crate::openai::DEFAULT_BASE_URL;
use crate::provider_core::ProviderCore;
use crate::spec::{ProviderConfig, ProviderSpec};

#[derive(Debug, Default, Clone, Copy)]
pub struct OpenAiResponsesAdapter;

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
        Some(DEFAULT_BASE_URL)
    }

    fn validate(&self, config: &ProviderConfig) -> Result<(), LoomError> {
        let _ = config.openai_chat_compat()?;
        let _ = config.resolved_cache_retention()?;
        Ok(())
    }

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let core = ProviderCore::from_spec(DEFAULT_PROVIDER_NAME, DEFAULT_BASE_URL, spec)?;
        let compat = spec.config.openai_chat_compat()?;
        let retention = spec.config.resolved_cache_retention()?;
        let mut provider = OpenAiResponsesProvider::from_core(core);
        if let Some(compat) = compat {
            provider = provider
                .with_supports_prompt_cache_retention(compat.supports_prompt_cache_retention)
                .with_supports_developer_role(compat.supports_developer_role);
        }
        if let Some(retention) = retention {
            provider = provider.with_cache_retention(retention);
        }
        Ok(Arc::new(provider))
    }
}
