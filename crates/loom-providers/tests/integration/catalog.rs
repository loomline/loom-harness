use loom_core::ModelParams;
use loom_providers::{
    CatalogKey, ModelCapabilities, ModelCatalog, ModelCatalogOverlay, ModelInfo, ModelOverride,
    ModelSelection, StructuredOutputSupport, VirtualModelDefinition, WireApi,
    validate_model_selection,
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
        ..Default::default()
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

#[test]
fn validate_model_selection_accepts_same_name_model_across_protocol_providers() {
    let catalog = ModelCatalog::builtin();

    let chat_selection = ModelSelection {
        provider: "openai".into(),
        model: "gpt-4o".into(),
        params: ModelParams::default(),
        trigger: None,
    };
    validate_model_selection(&catalog, &chat_selection)
        .expect("openai/gpt-4o must be valid in builtin catalog");

    let responses_selection = ModelSelection {
        provider: "openai-responses".into(),
        model: "gpt-4o".into(),
        params: ModelParams::default(),
        trigger: None,
    };
    validate_model_selection(&catalog, &responses_selection)
        .expect("openai-responses/gpt-4o must be valid in builtin catalog");

    let mismatched = ModelSelection {
        provider: "anthropic".into(),
        model: "gpt-4o".into(),
        params: ModelParams::default(),
        trigger: None,
    };
    let error = validate_model_selection(&catalog, &mismatched).unwrap_err();
    assert!(
        error.message.contains("belongs to provider"),
        "unexpected error: {error}"
    );
}

#[test]
fn catalog_overlay_preserves_sibling_composite_keys_on_override_and_virtual_model() {
    let mut catalog = ModelCatalog::builtin();
    let overlay = ModelCatalogOverlay {
        removals: vec![],
        remove_keys: vec![],
        virtual_models: vec![
            VirtualModelDefinition::inheriting("gpt-4o-resp-alias", "openai-responses/gpt-4o"),
            VirtualModelDefinition {
                id: "gpt-4o".into(),
                provider: "custom-gateway".into(),
                api: Some(WireApi::OpenAiResponses),
                base_model: None,
                capabilities: capabilities(32_000, 4_000),
            },
        ],
        overrides: vec![ModelOverride {
            id: "gpt-4o".into(),
            api: None,
            provider: Some("openai-responses".into()),
            declared: None,
            effective: Some(capabilities(64_000, 8_000)),
        }],
    };
    catalog.apply_overlay(&overlay).unwrap();

    // OpenAI Chat entry must remain completely intact.
    let chat = catalog
        .get_by_key(&WireApi::OpenAiChat, Some("openai"), "gpt-4o")
        .expect("openai Chat gpt-4o must not be clobbered");
    assert_eq!(chat.effective.context_window, 128_000);
    assert_eq!(chat.effective.max_output_tokens, 16_384);

    // OpenAI Responses entry must receive the targeted override.
    let responses = catalog
        .get_by_key(
            &WireApi::OpenAiResponses,
            Some("openai-responses"),
            "gpt-4o",
        )
        .expect("openai-responses gpt-4o must remain present");
    assert_eq!(responses.effective.context_window, 64_000);
    assert_eq!(responses.effective.max_output_tokens, 8_000);

    // Custom virtual model sharing bare id `gpt-4o` must coexist cleanly.
    let custom = catalog
        .get_by_key(&WireApi::OpenAiResponses, Some("custom-gateway"), "gpt-4o")
        .expect("custom-gateway virtual gpt-4o must coexist");
    assert_eq!(custom.effective.context_window, 32_000);

    // Inherited alias from prefixed base_model must preserve provider and WireApi.
    let alias = catalog
        .get_by_key(
            &WireApi::OpenAiResponses,
            Some("openai-responses"),
            "gpt-4o-resp-alias",
        )
        .expect("prefixed virtual alias must preserve openai-responses composite key");
    assert_eq!(alias.provider, "openai-responses");
    assert_eq!(alias.api, Some(WireApi::OpenAiResponses));

    // Scoped removal removes only the targeted provider variant.
    let scoped_removal = ModelCatalogOverlay {
        removals: vec!["openai-responses/gpt-4o".into()],
        remove_keys: vec![],
        virtual_models: vec![],
        overrides: vec![],
    };
    catalog.apply_overlay(&scoped_removal).unwrap();
    assert!(
        catalog
            .get_by_key(
                &WireApi::OpenAiResponses,
                Some("openai-responses"),
                "gpt-4o"
            )
            .is_none()
    );
    assert!(
        catalog
            .get_by_key(&WireApi::OpenAiChat, Some("openai"), "gpt-4o")
            .is_some()
    );
}

#[test]
fn catalog_overlay_supports_three_axis_remove_keys_and_api_scoped_provider_rebind() {
    let mut catalog = ModelCatalog::builtin();
    catalog.insert(
        ModelInfo::new("gpt-4o", "shared-gw", capabilities(40_000, 4_000))
            .with_api(WireApi::OpenAiChat),
    );
    catalog.insert(
        ModelInfo::new("gpt-4o", "shared-gw", capabilities(50_000, 5_000))
            .with_api(WireApi::OpenAiResponses),
    );

    // 3-axis remove_keys removes only `(OpenAiResponses, shared-gw, gpt-4o)`,
    // keeping `(OpenAiChat, shared-gw, gpt-4o)` intact.
    let remove_one_api = ModelCatalogOverlay {
        remove_keys: vec![CatalogKey::new(
            WireApi::OpenAiResponses,
            Some("shared-gw"),
            "gpt-4o",
        )],
        ..Default::default()
    };
    catalog.apply_overlay(&remove_one_api).unwrap();
    assert!(
        catalog
            .get_by_key(&WireApi::OpenAiResponses, Some("shared-gw"), "gpt-4o")
            .is_none()
    );
    assert!(
        catalog
            .get_by_key(&WireApi::OpenAiChat, Some("shared-gw"), "gpt-4o")
            .is_some()
    );

    // Ambiguous provider rebind without `api` fails closed when multiple
    // providers own `gpt-4o`.
    let ambiguous = ModelCatalogOverlay {
        overrides: vec![ModelOverride {
            id: "gpt-4o".into(),
            api: None,
            provider: Some("partner".into()),
            declared: None,
            effective: None,
        }],
        ..Default::default()
    };
    let error = catalog.apply_overlay(&ambiguous).unwrap_err();
    assert!(
        error.message.contains("matches multiple providers"),
        "{error}"
    );

    // Specifying `api` with a single matching entry unambiguously rebinds only
    // that protocol entry without touching sibling wire APIs.
    let scoped_rebind = ModelCatalogOverlay {
        overrides: vec![ModelOverride {
            id: "gpt-4o".into(),
            api: Some(WireApi::OpenAiResponses),
            provider: Some("partner-responses".into()),
            declared: None,
            effective: Some(capabilities(72_000, 8_000)),
        }],
        ..Default::default()
    };
    catalog.apply_overlay(&scoped_rebind).unwrap();
    let rebound = catalog
        .get_by_key(
            &WireApi::OpenAiResponses,
            Some("partner-responses"),
            "gpt-4o",
        )
        .expect("api-scoped provider rebind must succeed");
    assert_eq!(rebound.effective.context_window, 72_000);
    assert!(
        catalog
            .get_by_key(&WireApi::OpenAiChat, Some("openai"), "gpt-4o")
            .is_some()
    );

    // Rebinding a model whose `api` field was `None` (inferred from provider)
    // must pin `api` explicitly so `effective_api()` is preserved after the
    // provider rename.
    catalog.insert(ModelInfo::new(
        "custom-resp",
        "openai-responses",
        capabilities(60_000, 6_000),
    ));
    assert_eq!(catalog.get("custom-resp").unwrap().api, None);
    let rebind_inferred = ModelCatalogOverlay {
        overrides: vec![ModelOverride {
            id: "custom-resp".into(),
            api: Some(WireApi::OpenAiResponses),
            provider: Some("partner-responses".into()),
            declared: None,
            effective: None,
        }],
        ..Default::default()
    };
    catalog.apply_overlay(&rebind_inferred).unwrap();
    let rebound_inferred = catalog
        .get_by_key(
            &WireApi::OpenAiResponses,
            Some("partner-responses"),
            "custom-resp",
        )
        .expect("rebound inferred-api entry must preserve OpenAiResponses wire API");
    assert_eq!(rebound_inferred.api, Some(WireApi::OpenAiResponses));
    assert_eq!(rebound_inferred.effective_api(), WireApi::OpenAiResponses);
}
