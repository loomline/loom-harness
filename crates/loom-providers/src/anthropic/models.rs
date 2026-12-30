use super::provider::AnthropicMessagesProvider;
use crate::catalog::{
    Modality, ModelCapabilities, ModelInfo, ModelPricing, PromptCachingMode,
    StructuredOutputSupport, WireApi,
};

fn anthropic_capabilities(
    context_window: usize,
    max_output_tokens: usize,
    pricing: ModelPricing,
) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text, Modality::Image, Modality::File],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: true,
        reasoning_levels: vec!["low".to_string(), "medium".to_string(), "high".to_string()],
        prompt_caching: true,
        prompt_caching_mode: PromptCachingMode::ExplicitBreakpoints,
        structured_output: StructuredOutputSupport::Tool,
        pricing: Some(pricing),
    }
}

impl AnthropicMessagesProvider {
    pub fn default_models() -> Vec<ModelInfo> {
        vec![
            ModelInfo::new(
                "claude-sonnet-4-5",
                "anthropic",
                anthropic_capabilities(
                    200_000,
                    64_000,
                    ModelPricing {
                        input_per_million: Some(3.0),
                        output_per_million: Some(15.0),
                        cache_read_per_million: Some(0.3),
                        cache_write_per_million: Some(3.75),
                        cache_write_1h_per_million: Some(6.0),
                    },
                ),
            )
            .with_api(WireApi::AnthropicMessages),
            ModelInfo::new(
                "claude-haiku-4-5",
                "anthropic",
                anthropic_capabilities(
                    200_000,
                    64_000,
                    ModelPricing {
                        input_per_million: Some(1.0),
                        output_per_million: Some(5.0),
                        cache_read_per_million: Some(0.1),
                        cache_write_per_million: Some(1.25),
                        cache_write_1h_per_million: Some(2.0),
                    },
                ),
            )
            .with_api(WireApi::AnthropicMessages),
            ModelInfo::new(
                "claude-opus-4-1",
                "anthropic",
                anthropic_capabilities(
                    200_000,
                    32_000,
                    ModelPricing {
                        input_per_million: Some(15.0),
                        output_per_million: Some(75.0),
                        cache_read_per_million: Some(1.5),
                        cache_write_per_million: Some(18.75),
                        cache_write_1h_per_million: Some(30.0),
                    },
                ),
            )
            .with_api(WireApi::AnthropicMessages),
        ]
    }
}
