use std::sync::Arc;

use loom_core::{LoomError, ModelProvider};

use super::DEFAULT_PROVIDER_NAME;
use super::provider::OpenAiResponsesProvider;
use crate::catalog::{ModelInfo, WireApi};
use crate::factory::WireAdapter;
use crate::openai::DEFAULT_BASE_URL;
use crate::provider_core::ProviderCore;
use crate::spec::ProviderSpec;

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

    fn build(&self, spec: &ProviderSpec) -> Result<Arc<dyn ModelProvider>, LoomError> {
        let core = ProviderCore::from_spec(DEFAULT_PROVIDER_NAME, DEFAULT_BASE_URL, spec)?;
        Ok(Arc::new(OpenAiResponsesProvider::from_core(core)))
    }
}
