use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ErrorKind, ErrorPhase, LoomError, Message, ModelEvent, ModelParams,
    ModelProvider, ModelRequest, ThinkingConfig,
};
use loom_providers::{
    AnthropicMessagesProvider, ApiKeyStore, AuthMode, ChainedApiKeyStore, EnvApiKeyStore,
    MemoryApiKeyStore, Modality, ModelCapabilities, ModelCatalog, ModelCatalogOverlay, ModelInfo,
    ModelOverride, ModelPricing, ModelSelection, ModelSelectionDecision, ModelSelectionHook,
    ModelSelectionHookChain, OpenAiChatProvider, OpenAiResponsesProvider, ProviderAuth,
    ProviderRequestContext, RequestHeaderHook, StaticHeaderHook, VirtualModelDefinition,
    build_api_key_auth, resolve_api_key, run_model_selection_hooks, validate_model_capabilities,
    validate_model_selection,
};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ANTHROPIC_SSE: &str = "event: message_start
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":0}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}

event: message_stop
data: {\"type\":\"message_stop\"}

";

const OPENAI_SSE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}

data: [DONE]

";

const RESPONSES_SSE: &str = "event: response.output_text.delta
data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"ok\"}

event: response.completed
data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}

";

fn caps(context_window: usize, max_output_tokens: usize) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        structured_output: Default::default(),
        pricing: Some(ModelPricing {
            input_per_million: Some(1.0),
            output_per_million: Some(2.0),
            cache_read_per_million: None,
            cache_write_per_million: None,
            cache_write_1h_per_million: None,
        }),
        ..Default::default()
    }
}

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

fn request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: None,
        messages: vec![Message::user("hello")],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

async fn collect(provider: &dyn ModelProvider, model: &str) -> Vec<ModelEvent> {
    provider.stream(request(model)).collect().await
}

fn assert_message(events: &[ModelEvent]) {
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "expected assistant message, got {events:?}"
    );
}

#[test]
fn catalog_introspection_is_deterministic() {
    let mut catalog = ModelCatalog::builtin();
    assert_eq!(catalog.models().len(), 9);

    let ids = catalog
        .list()
        .into_iter()
        .map(|model| (model.id, model.provider))
        .collect::<Vec<_>>();
    assert_eq!(
        ids,
        [
            ("claude-haiku-4-5".into(), "anthropic".into()),
            ("claude-opus-4-1".into(), "anthropic".into()),
            ("claude-sonnet-4-5".into(), "anthropic".into()),
            ("gpt-4.1".into(), "openai".into()),
            ("gpt-4.1".into(), "openai-responses".into()),
            ("gpt-4o".into(), "openai".into()),
            ("gpt-4o".into(), "openai-responses".into()),
            ("gpt-4o-mini".into(), "openai".into()),
            ("gpt-4o-mini".into(), "openai-responses".into()),
        ]
    );

    let anthropic = catalog
        .list_for_provider("anthropic")
        .into_iter()
        .map(|model| model.id)
        .collect::<Vec<_>>();
    assert_eq!(
        anthropic,
        ["claude-haiku-4-5", "claude-opus-4-1", "claude-sonnet-4-5",]
    );
    assert!(catalog.list_for_provider("missing").is_empty());
    assert_eq!(
        catalog.providers(),
        vec!["anthropic", "openai", "openai-responses"]
    );

    let searched = catalog
        .search("CLAUDE")
        .into_iter()
        .map(|model| model.id)
        .collect::<Vec<_>>();
    assert_eq!(
        searched,
        ["claude-haiku-4-5", "claude-opus-4-1", "claude-sonnet-4-5",]
    );
    assert_eq!(catalog.search("openai").len(), 6);
    assert_eq!(catalog.search("").len(), 9);
    assert!(catalog.search("no-such-model").is_empty());

    let added = ModelInfo::new("zeta", "custom", caps(4000, 1000));
    assert!(catalog.upsert(added.clone()).is_none());
    assert_eq!(catalog.get("zeta"), Some(&added));
    let replacement = ModelInfo::new("zeta", "custom", caps(8000, 2000));
    let previous = catalog.upsert(replacement.clone()).expect("replaced model");
    assert_eq!(previous, added);
    assert_eq!(catalog.get("zeta"), Some(&replacement));
    assert_eq!(
        catalog.providers(),
        vec!["anthropic", "custom", "openai", "openai-responses"]
    );
}

#[test]
fn catalog_overlay_applies_removals_virtual_models_and_overrides() {
    let mut catalog = ModelCatalog::builtin();
    let overlay = ModelCatalogOverlay {
        removals: vec!["gpt-4o".into()],
        remove_keys: vec![],
        virtual_models: vec![VirtualModelDefinition {
            id: "sonnet-fast".into(),
            provider: "anthropic".into(),
            api: None,
            base_model: Some("claude-sonnet-4-5".into()),
            capabilities: caps(64_000, 8_000),
        }],
        overrides: vec![ModelOverride {
            id: "claude-haiku-4-5".into(),
            api: None,
            provider: Some("partner".into()),
            declared: Some(caps(100_000, 4_000)),
            effective: Some(caps(50_000, 2_000)),
        }],
    };
    let stats = catalog.apply_overlay(&overlay).unwrap();
    assert_eq!(stats.added, 1);
    assert_eq!(stats.replaced, 1);

    assert!(catalog.get("gpt-4o").is_none());
    assert_eq!(
        catalog.get("claude-sonnet-4-5").unwrap().provider,
        "anthropic"
    );
    let virtual_model = catalog.get("sonnet-fast").unwrap();
    assert_eq!(virtual_model.provider, "anthropic");
    assert_eq!(virtual_model.declared.context_window, 64_000);
    assert_eq!(virtual_model.effective.max_output_tokens, 8_000);

    let overridden = catalog.get("claude-haiku-4-5").unwrap();
    assert_eq!(overridden.provider, "partner");
    assert_eq!(overridden.declared.context_window, 100_000);
    assert_eq!(overridden.effective.context_window, 50_000);
    assert_eq!(overridden.effective.max_output_tokens, 2_000);
}

#[test]
fn catalog_overlay_serializes_and_from_overlay_starts_from_builtin() {
    let overlay = ModelCatalogOverlay {
        removals: vec!["gpt-4.1".into()],
        remove_keys: vec![],
        virtual_models: vec![VirtualModelDefinition {
            id: "claude-sonnet-preview".into(),
            provider: "anthropic".into(),
            api: None,
            base_model: Some("claude-sonnet-4-5".into()),
            capabilities: caps(100_000, 10_000),
        }],
        overrides: vec![],
    };
    let json = serde_json::to_value(&overlay).unwrap();
    let decoded: ModelCatalogOverlay = serde_json::from_value(json).unwrap();
    assert_eq!(decoded, overlay);

    let catalog = ModelCatalog::from_overlay(&decoded).unwrap();
    assert!(catalog.get("gpt-4.1").is_none());
    assert!(catalog.get("claude-sonnet-4-5").is_some());
    assert!(catalog.get("claude-sonnet-preview").is_some());
}

#[test]
fn catalog_overlay_fails_closed_without_partial_mutation() {
    let mut catalog = ModelCatalog::builtin();
    let before = catalog.list();
    let base_overlay = |virtual_models, overrides| ModelCatalogOverlay {
        removals: vec!["gpt-4o".into()],
        remove_keys: vec![],
        virtual_models,
        overrides,
    };

    let missing_base = base_overlay(
        vec![VirtualModelDefinition {
            id: "virtual".into(),
            provider: "anthropic".into(),
            api: None,
            base_model: Some("removed-or-missing".into()),
            capabilities: caps(10_000, 1_000),
        }],
        vec![],
    );
    let error = catalog.apply_overlay(&missing_base).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert_eq!(catalog.list(), before);

    let empty_provider = base_overlay(
        vec![VirtualModelDefinition {
            id: "virtual".into(),
            provider: "  ".into(),
            api: None,
            base_model: None,
            capabilities: caps(10_000, 1_000),
        }],
        vec![],
    );
    let error = catalog.apply_overlay(&empty_provider).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert_eq!(catalog.list(), before);

    let bad_caps = base_overlay(
        vec![VirtualModelDefinition {
            id: "virtual".into(),
            provider: "anthropic".into(),
            api: None,
            base_model: None,
            capabilities: caps(1_000, 2_000),
        }],
        vec![],
    );
    let error = catalog.apply_overlay(&bad_caps).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert_eq!(catalog.list(), before);

    let unknown_override = base_overlay(
        vec![],
        vec![ModelOverride {
            id: "missing-model".into(),
            api: None,
            provider: Some("anthropic".into()),
            declared: None,
            effective: None,
        }],
    );
    let error = catalog.apply_overlay(&unknown_override).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert_eq!(catalog.list(), before);

    let invalid_override = base_overlay(
        vec![],
        vec![ModelOverride {
            id: "gpt-4o".into(),
            api: None,
            provider: None,
            declared: Some(caps(100, 200)),
            effective: None,
        }],
    );
    let error = catalog.apply_overlay(&invalid_override).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert_eq!(catalog.list(), before);
}

#[test]
fn catalog_overlay_last_duplicate_definition_wins() {
    let mut catalog = ModelCatalog::new();
    let overlay = ModelCatalogOverlay {
        removals: vec![],
        remove_keys: vec![],
        virtual_models: vec![
            VirtualModelDefinition {
                id: "dup".into(),
                provider: "first".into(),
                api: None,
                base_model: None,
                capabilities: caps(1_000, 100),
            },
            VirtualModelDefinition {
                id: "dup".into(),
                provider: "first".into(),
                api: None,
                base_model: None,
                capabilities: caps(2_000, 200),
            },
            VirtualModelDefinition {
                id: "dup".into(),
                provider: "second".into(),
                api: None,
                base_model: None,
                capabilities: caps(3_000, 300),
            },
        ],
        overrides: vec![],
    };
    let stats = catalog.apply_overlay(&overlay).unwrap();
    assert_eq!(stats.added, 2);
    assert_eq!(stats.replaced, 1);
    assert_eq!(
        catalog
            .get_for_provider("first", "dup")
            .unwrap()
            .declared
            .context_window,
        2_000
    );
    assert_eq!(
        catalog
            .get_for_provider("second", "dup")
            .unwrap()
            .declared
            .context_window,
        3_000
    );
}

#[test]
fn catalog_overlay_virtual_base_model_inherits_provider_and_capabilities() {
    let base_catalog = ModelCatalog::builtin();
    let base = base_catalog.get("claude-sonnet-4-5").cloned().unwrap();
    let overlay = ModelCatalogOverlay {
        removals: vec![],
        remove_keys: vec![],
        virtual_models: vec![VirtualModelDefinition::inheriting(
            "sonnet-alias",
            "claude-sonnet-4-5",
        )],
        overrides: vec![],
    };
    let catalog = ModelCatalog::from_overlay(&overlay).unwrap();
    let alias = catalog.get("sonnet-alias").unwrap();
    assert_eq!(alias.provider, base.provider);
    assert_eq!(alias.declared, base.declared);
    assert_eq!(alias.effective, base.declared);

    // Config-defined virtual models resolve inheritance into an explicit
    // provider and declared capabilities before applying the overlay; direct
    // overlay inheritance must produce the same entry.
    let runtime_style = ModelCatalogOverlay {
        removals: vec![],
        remove_keys: vec![],
        virtual_models: vec![VirtualModelDefinition {
            id: "sonnet-alias".into(),
            provider: base.provider.clone(),
            api: base.api.clone(),
            base_model: Some("claude-sonnet-4-5".into()),
            capabilities: base.declared.clone(),
        }],
        overrides: vec![],
    };
    let runtime_catalog = ModelCatalog::from_overlay(&runtime_style).unwrap();
    assert_eq!(runtime_catalog.get("sonnet-alias"), Some(alias));

    // Omitted provider/capabilities in serialized overlays inherit as well.
    let json_overlay: ModelCatalogOverlay = serde_json::from_value(serde_json::json!({
        "virtual_models": [{"id": "json-alias", "base_model": "claude-sonnet-4-5"}]
    }))
    .unwrap();
    let json_catalog = ModelCatalog::from_overlay(&json_overlay).unwrap();
    let json_alias = json_catalog.get("json-alias").unwrap();
    assert_eq!(json_alias.provider, base.provider);
    assert_eq!(json_alias.declared, base.declared);

    let explicit_overlay = ModelCatalogOverlay {
        removals: vec![],
        remove_keys: vec![],
        virtual_models: vec![
            VirtualModelDefinition::inheriting("explicit", "claude-sonnet-4-5")
                .with_provider("partner")
                .with_capabilities(caps(64_000, 8_000)),
            VirtualModelDefinition::inheriting("chained", "explicit"),
        ],
        overrides: vec![],
    };
    let catalog = ModelCatalog::from_overlay(&explicit_overlay).unwrap();
    let explicit = catalog.get("explicit").unwrap();
    assert_eq!(explicit.provider, "partner");
    assert_eq!(explicit.declared.context_window, 64_000);
    let chained = catalog.get("chained").unwrap();
    assert_eq!(chained.provider, "partner");
    assert_eq!(chained.declared, explicit.declared);
}

#[test]
fn capability_validation_rejects_inconsistent_bounds_and_pricing() {
    assert!(validate_model_capabilities(&caps(1_000, 100)).is_ok());
    let error = validate_model_capabilities(&caps(0, 100)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    let error = validate_model_capabilities(&caps(1_000, 0)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    let error = validate_model_capabilities(&caps(1_000, 1_001)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);

    let mut negative_pricing = caps(1_000, 100);
    negative_pricing.pricing.as_mut().unwrap().input_per_million = Some(-1.0);
    let error = validate_model_capabilities(&negative_pricing).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
}

type SelectionCallback =
    dyn Fn(&str, &mut ModelSelection) -> Result<ModelSelectionDecision, LoomError> + Send + Sync;

struct RecordingHook {
    name: &'static str,
    log: Arc<Mutex<Vec<String>>>,
    on_call: Box<SelectionCallback>,
}

#[async_trait]
impl ModelSelectionHook for RecordingHook {
    async fn select(
        &self,
        selection: &mut ModelSelection,
    ) -> Result<ModelSelectionDecision, LoomError> {
        self.log.lock().unwrap().push(self.name.to_string());
        (self.on_call)(self.name, selection)
    }
}

fn recording_hook(
    name: &'static str,
    log: &Arc<Mutex<Vec<String>>>,
    on_call: impl Fn(&str, &mut ModelSelection) -> Result<ModelSelectionDecision, LoomError>
    + Send
    + Sync
    + 'static,
) -> Arc<dyn ModelSelectionHook> {
    Arc::new(RecordingHook {
        name,
        log: log.clone(),
        on_call: Box::new(on_call),
    })
}

fn base_selection() -> ModelSelection {
    ModelSelection {
        provider: "anthropic".into(),
        model: "claude-sonnet-4-5".into(),
        params: ModelParams::default(),
        trigger: Some("turn".into()),
    }
}

#[tokio::test]
async fn selection_hooks_run_in_order_and_apply_replacements() {
    let catalog = ModelCatalog::builtin();
    let log = Arc::new(Mutex::new(Vec::new()));
    let hooks = vec![
        recording_hook("first", &log, |_, selection| {
            selection.params.thinking = Some(ThinkingConfig {
                enabled: true,
                budget_tokens: Some(2048),
            });
            Ok(ModelSelectionDecision::Continue)
        }),
        recording_hook("second", &log, |_, selection| {
            assert!(selection.params.thinking.as_ref().unwrap().enabled);
            Ok(ModelSelectionDecision::Replace {
                provider: Some("openai".into()),
                model: "gpt-4o".into(),
                params: Some(ModelParams {
                    temperature: Some(0.2),
                    thinking: Some(ThinkingConfig {
                        enabled: true,
                        budget_tokens: Some(4096),
                    }),
                    ..Default::default()
                }),
            })
        }),
        recording_hook("third", &log, |_, selection| {
            assert_eq!(selection.provider, "openai");
            assert_eq!(selection.model, "gpt-4o");
            assert_eq!(selection.params.temperature, Some(0.2));
            Ok(ModelSelectionDecision::Continue)
        }),
    ];

    let mut selection = base_selection();
    run_model_selection_hooks(&catalog, &hooks, &mut selection)
        .await
        .unwrap();
    assert_eq!(*log.lock().unwrap(), vec!["first", "second", "third"]);
    assert_eq!(selection.provider, "openai");
    assert_eq!(selection.model, "gpt-4o");
    assert_eq!(selection.params.temperature, Some(0.2));
    assert_eq!(selection.trigger.as_deref(), Some("turn"));
    validate_model_selection(&catalog, &selection).unwrap();
}

#[tokio::test]
async fn selection_chain_replaces_without_provider_and_validates_provider_match() {
    let catalog = ModelCatalog::builtin();
    let chain = ModelSelectionHookChain::new().with_hook(Arc::new(RecordingHook {
        name: "same-provider",
        log: Arc::new(Mutex::new(Vec::new())),
        on_call: Box::new(|_, _| {
            Ok(ModelSelectionDecision::Replace {
                provider: None,
                model: "claude-haiku-4-5".into(),
                params: None,
            })
        }),
    }));
    let mut selection = base_selection();
    chain.run(&catalog, &mut selection).await.unwrap();
    assert_eq!(selection.provider, "anthropic");
    assert_eq!(selection.model, "claude-haiku-4-5");

    let mismatch = vec![recording_hook(
        "mismatch",
        &Arc::new(Mutex::new(Vec::new())),
        |_, _| {
            Ok(ModelSelectionDecision::Replace {
                provider: None,
                model: "gpt-4o".into(),
                params: None,
            })
        },
    )];
    let mut selection = base_selection();
    let error = run_model_selection_hooks(&catalog, &mismatch, &mut selection)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "{error:?}");
    assert_eq!(error.phase, Some(ErrorPhase::Setup));
    assert!(!error.retryable);

    let unknown = vec![recording_hook(
        "unknown",
        &Arc::new(Mutex::new(Vec::new())),
        |_, _| {
            Ok(ModelSelectionDecision::Replace {
                provider: Some("anthropic".into()),
                model: "no-such-model".into(),
                params: None,
            })
        },
    )];
    let mut selection = base_selection();
    let error = run_model_selection_hooks(&catalog, &unknown, &mut selection)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "{error:?}");
}

#[tokio::test]
async fn selection_hook_reject_stops_chain_and_errors_propagate() {
    let catalog = ModelCatalog::builtin();
    let log = Arc::new(Mutex::new(Vec::new()));
    let hooks = vec![
        recording_hook("first", &log, |_, _| Ok(ModelSelectionDecision::Continue)),
        recording_hook("reject", &log, |_, _| {
            Ok(ModelSelectionDecision::Reject("policy denied".into()))
        }),
        recording_hook("after", &log, |_, _| {
            panic!("hooks after reject must not run");
        }),
    ];
    let mut selection = base_selection();
    let error = run_model_selection_hooks(&catalog, &hooks, &mut selection)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "{error:?}");
    assert!(error.message.contains("policy denied"), "{error:?}");
    assert_eq!(*log.lock().unwrap(), vec!["first", "reject"]);

    let failing = vec![recording_hook("error", &log, |_, _| {
        Err(LoomError::config("hook backend unavailable"))
    })];
    let mut selection = base_selection();
    let error = run_model_selection_hooks(&catalog, &failing, &mut selection)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert!(error.message.contains("hook backend unavailable"));
}

#[tokio::test]
async fn selection_validation_rejects_invalid_final_selection() {
    let catalog = ModelCatalog::builtin();
    let mut selection = ModelSelection {
        provider: "anthropic".into(),
        model: "missing".into(),
        params: ModelParams::default(),
        trigger: None,
    };
    let error = run_model_selection_hooks(&catalog, &[], &mut selection)
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "{error:?}");

    let mut empty_provider = base_selection();
    empty_provider.provider = " ".into();
    let error = validate_model_selection(&catalog, &empty_provider).unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "{error:?}");
}

#[test]
fn model_selection_and_decision_serde_roundtrip() {
    let selection = ModelSelection {
        provider: "anthropic".into(),
        model: "claude-sonnet-4-5".into(),
        params: ModelParams {
            temperature: Some(0.5),
            thinking: Some(ThinkingConfig {
                enabled: true,
                budget_tokens: Some(1024),
            }),
            ..Default::default()
        },
        trigger: Some("agent".into()),
    };
    let roundtrip: ModelSelection =
        serde_json::from_value(serde_json::to_value(&selection).unwrap()).unwrap();
    assert_eq!(roundtrip, selection);

    for decision in [
        ModelSelectionDecision::Continue,
        ModelSelectionDecision::Replace {
            provider: Some("openai".into()),
            model: "gpt-4o".into(),
            params: Some(ModelParams::default()),
        },
        ModelSelectionDecision::Replace {
            provider: None,
            model: "gpt-4o".into(),
            params: None,
        },
        ModelSelectionDecision::Reject("nope".into()),
    ] {
        let roundtrip: ModelSelectionDecision =
            serde_json::from_value(serde_json::to_value(&decision).unwrap()).unwrap();
        assert_eq!(roundtrip, decision);
    }
}

struct RecordingHeaderHook {
    contexts: Arc<Mutex<Vec<ProviderRequestContext>>>,
    headers: Vec<(String, String)>,
}

impl RequestHeaderHook for RecordingHeaderHook {
    fn headers(
        &self,
        context: &ProviderRequestContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        self.contexts.lock().unwrap().push(context.clone());
        Ok(self.headers.clone())
    }
}

struct FailingHeaderHook;

impl RequestHeaderHook for FailingHeaderHook {
    fn headers(
        &self,
        _context: &ProviderRequestContext,
    ) -> Result<Vec<(String, String)>, LoomError> {
        Err(LoomError::provider("header hook failed"))
    }
}

#[tokio::test]
async fn header_hooks_apply_to_all_adapters_after_auth_and_custom_headers() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "hook-key"))
        .and(header("x-custom", "hook-custom"))
        .and(header("x-hook", "anthropic-hook"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .and(header("authorization", "Bearer openai-key"))
        .and(header("x-hook", "openai-hook"))
        .respond_with(sse_template(OPENAI_SSE))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .and(header("authorization", "Bearer responses-key"))
        .and(header("x-hook", "responses-hook"))
        .respond_with(sse_template(RESPONSES_SSE))
        .expect(1)
        .mount(&server)
        .await;

    let contexts = Arc::new(Mutex::new(Vec::new()));
    let anthropic = AnthropicMessagesProvider::from_api_key("original-key")
        .with_header("x-custom", "custom")
        .with_header_hook(Arc::new(RecordingHeaderHook {
            contexts: contexts.clone(),
            headers: vec![
                ("x-api-key".into(), "hook-key".into()),
                ("x-custom".into(), "hook-custom".into()),
                ("x-hook".into(), "anthropic-hook".into()),
            ],
        }))
        .with_base_url(server.uri());
    let openai = OpenAiChatProvider::from_api_key("openai-key")
        .with_header_hook(Arc::new(RecordingHeaderHook {
            contexts: contexts.clone(),
            headers: vec![("x-hook".into(), "openai-hook".into())],
        }))
        .with_base_url(server.uri());
    let responses = OpenAiResponsesProvider::from_api_key("responses-key")
        .with_header_hook(Arc::new(RecordingHeaderHook {
            contexts: contexts.clone(),
            headers: vec![("x-hook".into(), "responses-hook".into())],
        }))
        .with_base_url(server.uri());

    for events in [
        collect(&anthropic, "claude-sonnet-4-5").await,
        collect(&openai, "gpt-4o").await,
        collect(&responses, "gpt-4.1").await,
    ] {
        assert_message(&events);
    }
    server.verify().await;

    let contexts = contexts.lock().unwrap().clone();
    assert_eq!(
        contexts,
        vec![
            ProviderRequestContext {
                provider: "anthropic".into(),
                model: "claude-sonnet-4-5".into(),
            },
            ProviderRequestContext {
                provider: "openai".into(),
                model: "gpt-4o".into(),
            },
            ProviderRequestContext {
                provider: "openai-responses".into(),
                model: "gpt-4.1".into(),
            },
        ]
    );
}

#[tokio::test]
async fn static_header_hook_adds_headers() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-static", "yes"))
        .and(header("x-api-key", "key"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(1)
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::from_api_key("key")
        .with_header_hook(Arc::new(StaticHeaderHook::new([(
            "x-static".to_string(),
            "yes".to_string(),
        )])))
        .with_base_url(server.uri());
    let events = collect(&provider, "claude-sonnet-4-5").await;
    assert_message(&events);
    server.verify().await;
}

#[tokio::test]
async fn header_hook_errors_end_stream_without_sending_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(0)
        .mount(&server)
        .await;

    let failing = AnthropicMessagesProvider::from_api_key("key")
        .with_header_hook(Arc::new(FailingHeaderHook))
        .with_base_url(server.uri());
    let events = collect(&failing, "claude-sonnet-4-5").await;
    assert_eq!(events.len(), 1, "{events:?}");
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::Upstream, "{error:?}");
            assert!(!error.retryable, "{error:?}");
            assert_eq!(error.phase, Some(ErrorPhase::Setup));
            assert!(error.message.contains("header hook failed"));
        }
        other => panic!("expected error event, got {other:?}"),
    }

    let invalid_name = StaticHeaderHook::new([("bad header".to_string(), "value".into())]);
    let provider = AnthropicMessagesProvider::from_api_key("key")
        .with_header_hook(Arc::new(invalid_name))
        .with_base_url(server.uri());
    let events = collect(&provider, "claude-sonnet-4-5").await;
    assert_eq!(events.len(), 1, "{events:?}");
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
            assert!(!error.retryable, "{error:?}");
        }
        other => panic!("expected error event, got {other:?}"),
    }

    let invalid_value = StaticHeaderHook::new([("x-bad".to_string(), "line\nbreak".into())]);
    let provider = OpenAiChatProvider::from_api_key("key")
        .with_header_hook(Arc::new(invalid_value))
        .with_base_url(server.uri());
    let events = collect(&provider, "gpt-4o").await;
    assert_eq!(events.len(), 1, "{events:?}");
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
            assert!(!error.retryable, "{error:?}");
        }
        other => panic!("expected error event, got {other:?}"),
    }
    server.verify().await;
}

#[test]
fn api_key_stores_resolve_references_and_reject_empty_values() {
    let memory = MemoryApiKeyStore::new();
    assert_eq!(memory.get("primary"), None);
    memory.insert("primary", "memory-key");
    memory.insert("blank", "   ");
    assert_eq!(memory.get("primary").as_deref(), Some("memory-key"));
    assert_eq!(memory.get("blank"), None);
    assert_eq!(memory.get("missing"), None);

    let fallback = MemoryApiKeyStore::new();
    fallback.insert("secondary", "fallback-key");
    let chained = ChainedApiKeyStore::new(vec![
        Arc::new(memory) as Arc<dyn ApiKeyStore>,
        Arc::new(fallback) as Arc<dyn ApiKeyStore>,
    ]);
    assert_eq!(chained.get("primary").as_deref(), Some("memory-key"));
    assert_eq!(chained.get("secondary").as_deref(), Some("fallback-key"));
    assert_eq!(chained.get("missing"), None);

    let empty_chain = ChainedApiKeyStore::new(vec![]);
    assert_eq!(empty_chain.get("primary"), None);

    let store = MemoryApiKeyStore::new();
    store.insert("CUSTOM_KEY_REF", "custom-key");
    store.insert("DEFAULT_KEY_REF", "default-key");
    assert_eq!(
        resolve_api_key(&store, Some("CUSTOM_KEY_REF"), "DEFAULT_KEY_REF").as_deref(),
        Some("custom-key")
    );
    assert_eq!(
        resolve_api_key(&store, None, "DEFAULT_KEY_REF").as_deref(),
        Some("default-key")
    );
    assert_eq!(
        resolve_api_key(&store, Some("  "), "DEFAULT_KEY_REF").as_deref(),
        Some("default-key")
    );
    assert_eq!(
        resolve_api_key(&store, Some("MISSING"), "DEFAULT_KEY_REF"),
        None
    );

    let auth = build_api_key_auth(&store, "CUSTOM_KEY_REF").unwrap();
    match auth.mode() {
        AuthMode::ApiKey(key) => assert_eq!(key, "custom-key"),
        _ => panic!("expected API key auth"),
    }
    let error = match build_api_key_auth(&store, "MISSING") {
        Err(error) => error,
        Ok(_) => panic!("expected missing API key error"),
    };
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
    assert!(!error.retryable);

    let blank = MemoryApiKeyStore::new();
    blank.insert("BLANK", "  ");
    let error = match build_api_key_auth(&blank, "BLANK") {
        Err(error) => error,
        Ok(_) => panic!("expected blank API key error"),
    };
    assert_eq!(error.kind, ErrorKind::Config, "{error:?}");
}

#[test]
fn env_api_key_store_reads_environment_and_filters_blank_values() {
    let key_name = "LOOM_TEST_ENV_API_KEY_STORE_VALUE";
    let blank_name = "LOOM_TEST_ENV_API_KEY_STORE_BLANK";
    unsafe {
        std::env::set_var(key_name, "env-secret");
        std::env::set_var(blank_name, "   ");
    }
    let store = EnvApiKeyStore::new();
    assert_eq!(store.get(key_name).as_deref(), Some("env-secret"));
    assert_eq!(store.get(blank_name), None);
    assert_eq!(store.get("LOOM_TEST_ENV_API_KEY_STORE_MISSING"), None);
    assert_eq!(store.get(""), None);
    unsafe {
        std::env::remove_var(key_name);
        std::env::remove_var(blank_name);
    }
}

#[tokio::test]
async fn api_key_auth_built_from_store_authenticates_provider_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "stored-key"))
        .respond_with(sse_template(ANTHROPIC_SSE))
        .expect(1)
        .mount(&server)
        .await;
    let store = MemoryApiKeyStore::new();
    store.insert("provider-key", "stored-key");
    let auth: ProviderAuth = build_api_key_auth(&store, "provider-key").unwrap();
    let provider = AnthropicMessagesProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());
    let events = collect(&provider, "claude-sonnet-4-5").await;
    assert_message(&events);
    server.verify().await;
}
