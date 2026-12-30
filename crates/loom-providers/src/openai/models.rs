use super::chat::OpenAiChatProvider;
use super::responses::OpenAiResponsesProvider;
use crate::catalog::{
    Modality, ModelCapabilities, ModelInfo, ModelPricing, PromptCachingMode,
    StructuredOutputSupport, WireApi,
};

fn openai_capabilities(
    context_window: usize,
    max_output_tokens: usize,
    pricing: ModelPricing,
) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text, Modality::Image],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        reasoning_levels: Vec::new(),
        prompt_caching: true,
        prompt_caching_mode: PromptCachingMode::Implicit,
        structured_output: StructuredOutputSupport::Native,
        pricing: Some(pricing),
    }
}

fn openai_default_models(provider: &str, api: WireApi) -> Vec<ModelInfo> {
    vec![
        ModelInfo::new(
            "gpt-4o",
            provider,
            openai_capabilities(
                128_000,
                16_384,
                ModelPricing {
                    input_per_million: Some(2.5),
                    output_per_million: Some(10.0),
                    cache_read_per_million: Some(1.25),
                    cache_write_per_million: None,
                    cache_write_1h_per_million: None,
                },
            ),
        )
        .with_api(api.clone()),
        ModelInfo::new(
            "gpt-4o-mini",
            provider,
            openai_capabilities(
                128_000,
                16_384,
                ModelPricing {
                    input_per_million: Some(0.15),
                    output_per_million: Some(0.6),
                    cache_read_per_million: Some(0.075),
                    cache_write_per_million: None,
                    cache_write_1h_per_million: None,
                },
            ),
        )
        .with_api(api.clone()),
        ModelInfo::new(
            "gpt-4.1",
            provider,
            openai_capabilities(
                1_047_576,
                32_768,
                ModelPricing {
                    input_per_million: Some(2.0),
                    output_per_million: Some(8.0),
                    cache_read_per_million: Some(0.5),
                    cache_write_per_million: None,
                    cache_write_1h_per_million: None,
                },
            ),
        )
        .with_api(api),
    ]
}

impl OpenAiChatProvider {
    pub fn default_models() -> Vec<ModelInfo> {
        openai_default_models(super::chat::DEFAULT_PROVIDER_NAME, WireApi::OpenAiChat)
    }
}

impl OpenAiResponsesProvider {
    /// Responses entries register under their own `(openai-responses, ...)`
    /// composite catalog key so they coexist with OpenAI Chat entries.
    pub fn default_models() -> Vec<ModelInfo> {
        openai_default_models(
            super::responses::DEFAULT_PROVIDER_NAME,
            WireApi::OpenAiResponses,
        )
    }
}
