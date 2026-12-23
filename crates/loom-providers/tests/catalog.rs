use loom_providers::{
    ModelCapabilities, ModelCatalog, ModelInfo, StructuredOutputSupport, WireApi,
};

fn capabilities(context_window: usize, max_output_tokens: usize) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![],
        output_modalities: vec![],
        tool_call: false,
        reasoning: false,
        prompt_caching: false,
        structured_output: StructuredOutputSupport::Tool,
        pricing: None,
    }
}

#[test]
fn builtin_catalog_lookups_and_override() {
    let mut catalog = ModelCatalog::builtin();
    // 3 Anthropic + 3 OpenAI Chat + 3 OpenAI Responses (coexisting by composite key).
    assert_eq!(catalog.len(), 9);
    assert!(!catalog.is_empty());

    let sonnet = catalog.get("claude-sonnet-4-5").unwrap();
    assert_eq!(sonnet.provider, "anthropic");
    assert_eq!(sonnet.api, Some(WireApi::AnthropicMessages));
    assert_eq!(sonnet.declared.context_window, 200_000);
    assert_eq!(sonnet.declared.max_output_tokens, 64_000);

    let haiku = catalog.get("claude-haiku-4-5").unwrap();
    assert_eq!(haiku.provider, "anthropic");
    assert_eq!(haiku.declared.max_output_tokens, 64_000);

    let opus = catalog.get("claude-opus-4-1").unwrap();
    assert_eq!(opus.declared.max_output_tokens, 32_000);

    let gpt4o_chat = catalog
        .get_by_key(&WireApi::OpenAiChat, Some("openai"), "gpt-4o")
        .unwrap();
    assert_eq!(gpt4o_chat.provider, "openai");
    assert_eq!(gpt4o_chat.declared.context_window, 128_000);
    assert_eq!(gpt4o_chat.declared.max_output_tokens, 16_384);

    let gpt4o_resp = catalog
        .get_by_key(
            &WireApi::OpenAiResponses,
            Some("openai-responses"),
            "gpt-4o",
        )
        .unwrap();
    assert_eq!(gpt4o_resp.provider, "openai-responses");

    assert_eq!(
        catalog.get("gpt-4o-mini").unwrap().declared.context_window,
        128_000
    );
    let gpt41 = catalog.get("gpt-4.1").unwrap();
    assert_eq!(gpt41.declared.context_window, 1_047_576);
    assert_eq!(gpt41.declared.max_output_tokens, 32_768);

    assert!(catalog.get("missing").is_none());
    assert_eq!(catalog.iter().count(), 9);

    // Same composite key replaces in place.
    catalog.insert(
        ModelInfo::new("claude-sonnet-4-5", "anthropic", capabilities(1_000, 100))
            .with_api(WireApi::AnthropicMessages),
    );
    assert_eq!(catalog.len(), 9);
    let overridden = catalog.get("claude-sonnet-4-5").unwrap();
    assert_eq!(overridden.provider, "anthropic");
    assert_eq!(overridden.declared.context_window, 1_000);

    catalog.insert(ModelInfo::new(
        "my-model",
        "custom",
        capabilities(4096, 1024),
    ));
    assert_eq!(catalog.len(), 10);
    assert!(catalog.remove("my-model"));
    assert!(!catalog.remove("my-model"));
    assert_eq!(catalog.len(), 9);

    let empty = ModelCatalog::new();
    assert!(empty.is_empty());
    assert_eq!(empty.len(), 0);
    assert!(ModelCatalog::default().is_empty());
}
