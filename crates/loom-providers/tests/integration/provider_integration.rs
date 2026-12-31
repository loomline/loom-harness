use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ErrorPhase, LoomError, Message, ModelEvent,
    ModelParams, ModelProvider, ModelRequest, Role, Usage,
};
use loom_providers::{
    ANTHROPIC_MAX_IMAGE_BYTES, AnthropicMessagesProvider, Modality, ModelCapabilities,
    ModelCatalog, ModelInfo, ModelPricing, OPENAI_MAX_IMAGE_BYTES, OpenAiChatProvider,
    validate_request_images,
};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request_with_content(content: Vec<ContentBlock>) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: None,
        messages: vec![Message::new(Role::User, content)],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn image(media_type: &str, data: &str) -> ContentBlock {
    ContentBlock::image(media_type, data)
}

fn assert_unsupported(err: &LoomError, needle: &str) {
    assert_eq!(err.kind, ErrorKind::UnsupportedMedia, "error: {err:?}");
    assert_eq!(err.phase, Some(ErrorPhase::Setup), "error: {err:?}");
    assert!(!err.retryable, "error: {err:?}");
    assert!(
        err.message.contains(needle),
        "expected {needle:?} in message: {}",
        err.message
    );
}

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

// --- Catalog ---------------------------------------------------------------

#[test]
fn model_info_declared_and_effective_are_separate() {
    let declared = ModelCapabilities {
        context_window: 200_000,
        max_output_tokens: 64_000,
        input_modalities: vec![Modality::Text, Modality::Image],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: true,
        prompt_caching: true,
        structured_output: Default::default(),
        pricing: Some(ModelPricing {
            input_per_million: Some(3.0),
            output_per_million: Some(15.0),
            cache_read_per_million: Some(0.3),
            cache_write_per_million: Some(3.75),
            cache_write_1h_per_million: None,
        }),
        ..Default::default()
    };
    let mut effective = declared.clone();
    effective.context_window = 100_000;
    effective.pricing = None;

    let info = ModelInfo::new("model-x", "custom", declared.clone());
    assert_eq!(info.declared, declared);
    assert_eq!(info.effective, declared);

    let info = info.with_effective(effective.clone());
    assert_eq!(info.declared, declared);
    assert_eq!(info.effective, effective);
    assert_eq!(info.declared_capabilities().context_window, 200_000);
    assert_eq!(info.effective_capabilities().context_window, 100_000);
    assert!(info.effective.estimate_cost(&Usage::default()).is_none());
}

#[test]
fn builtin_catalog_capabilities() {
    let catalog = ModelCatalog::builtin();
    for id in [
        "claude-sonnet-4-5",
        "claude-haiku-4-5",
        "claude-opus-4-1",
        "gpt-4o",
        "gpt-4o-mini",
        "gpt-4.1",
    ] {
        let info = catalog.get(id).unwrap();
        assert_eq!(info.declared, info.effective, "model {id}");
        let expects_file = id.starts_with("claude-");
        let expected_modalities = if expects_file {
            vec![Modality::Text, Modality::Image, Modality::File]
        } else {
            vec![Modality::Text, Modality::Image]
        };
        assert_eq!(info.declared.input_modalities, expected_modalities);
        assert_eq!(info.declared.output_modalities, vec![Modality::Text]);
        assert!(info.declared.supports_input(Modality::Text));
        assert!(info.declared.supports_input(Modality::Image));
        assert!(!info.declared.supports_input(Modality::Audio));
        assert!(!info.declared.supports_input(Modality::Video));
        assert_eq!(info.declared.supports_input(Modality::File), expects_file);
        assert!(info.declared.tool_call);
        assert!(info.declared.prompt_caching);
        assert!(info.declared.pricing.is_some());
    }

    for id in ["claude-sonnet-4-5", "claude-haiku-4-5", "claude-opus-4-1"] {
        let info = catalog.get(id).unwrap();
        assert!(info.declared.reasoning, "model {id}");
        assert!(
            info.declared
                .pricing
                .as_ref()
                .unwrap()
                .cache_write_per_million
                .is_some()
        );
    }
    for id in ["gpt-4o", "gpt-4o-mini", "gpt-4.1"] {
        let info = catalog.get(id).unwrap();
        assert!(!info.declared.reasoning, "model {id}");
        assert!(
            info.declared
                .pricing
                .as_ref()
                .unwrap()
                .cache_write_per_million
                .is_none()
        );
    }

    let sonnet_pricing = catalog
        .get("claude-sonnet-4-5")
        .unwrap()
        .declared
        .pricing
        .clone()
        .unwrap();
    assert_eq!(sonnet_pricing.input_per_million, Some(3.0));
    assert_eq!(sonnet_pricing.output_per_million, Some(15.0));
    assert_eq!(sonnet_pricing.cache_read_per_million, Some(0.3));
    assert_eq!(sonnet_pricing.cache_write_per_million, Some(3.75));

    let gpt41 = catalog.get("gpt-4.1").unwrap();
    assert_eq!(gpt41.declared.context_window, 1_047_576);
    assert_eq!(gpt41.declared.max_output_tokens, 32_768);
    let pricing = gpt41.declared.pricing.clone().unwrap();
    assert_eq!(pricing.input_per_million, Some(2.0));
    assert_eq!(pricing.output_per_million, Some(8.0));
    assert_eq!(pricing.cache_read_per_million, Some(0.5));
}

#[test]
fn estimate_cost_arithmetic_includes_cache_tokens() {
    let pricing = ModelPricing {
        input_per_million: Some(3.0),
        output_per_million: Some(15.0),
        cache_read_per_million: Some(0.3),
        cache_write_per_million: Some(3.75),
        cache_write_1h_per_million: None,
    };
    let usage = Usage {
        input_tokens: 1_000_000,
        output_tokens: 500_000,
        cache_read_input_tokens: Some(200_000),
        cache_creation_input_tokens: Some(100_000),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    // 3 + 7.5 + 0.06 + 0.375
    let cost = pricing.estimate_cost(&usage);
    assert!((cost - 10.935).abs() < 1e-9, "cost was {cost}");

    let capabilities = ModelCapabilities {
        context_window: 1000,
        max_output_tokens: 100,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: true,
        structured_output: Default::default(),
        pricing: Some(pricing.clone()),
        ..Default::default()
    };
    let via_caps = capabilities.estimate_cost(&usage).unwrap();
    assert!((via_caps - 10.935).abs() < 1e-9);

    // Missing pricing fields contribute zero.
    let partial = ModelPricing {
        input_per_million: Some(2.0),
        ..ModelPricing::default()
    };
    let cost = partial.estimate_cost(&usage);
    assert!((cost - 2.0).abs() < 1e-9, "cost was {cost}");
    assert_eq!(ModelPricing::default().estimate_cost(&usage), 0.0);

    let no_cache = Usage {
        input_tokens: 1_000_000,
        output_tokens: 1_000_000,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    };
    let cost = pricing.estimate_cost(&no_cache);
    assert!((cost - 18.0).abs() < 1e-9, "cost was {cost}");

    // Dual-tier cache write billing: 5m at cache_write_per_million, 1h at
    // cache_write_1h_per_million (or 2.0 * input_per_million when unset).
    let dual_usage = Usage {
        input_tokens: 0,
        output_tokens: 0,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: Some(1_000_000),
        cache_creation_5m_input_tokens: Some(400_000),
        cache_creation_1h_input_tokens: Some(600_000),
        budget_units: None,
        reasoning_tokens: None,
    };
    let explicit_1h = ModelPricing {
        input_per_million: Some(3.0),
        output_per_million: Some(15.0),
        cache_read_per_million: Some(0.3),
        cache_write_per_million: Some(3.75),
        cache_write_1h_per_million: Some(6.0),
    };
    assert!((explicit_1h.estimate_cost(&dual_usage) - 5.10).abs() < 1e-9);

    let fallback_1h = ModelPricing {
        cache_write_1h_per_million: None,
        ..explicit_1h.clone()
    };
    assert!((fallback_1h.estimate_cost(&dual_usage) - 5.10).abs() < 1e-9);

    let mut bad_caps = capabilities.clone();
    bad_caps.pricing = Some(ModelPricing {
        cache_write_1h_per_million: Some(-1.0),
        ..explicit_1h.clone()
    });
    assert!(loom_providers::validate_model_capabilities(&bad_caps).is_err());
    bad_caps.pricing = Some(ModelPricing {
        cache_write_1h_per_million: Some(f64::NAN),
        ..explicit_1h
    });
    assert!(loom_providers::validate_model_capabilities(&bad_caps).is_err());
}

#[test]
fn catalog_serde_round_trip() {
    let capabilities = ModelCapabilities {
        context_window: 128_000,
        max_output_tokens: 16_384,
        input_modalities: vec![Modality::Text, Modality::Image],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: true,
        structured_output: Default::default(),
        pricing: Some(ModelPricing {
            input_per_million: Some(2.5),
            output_per_million: Some(10.0),
            cache_read_per_million: Some(1.25),
            cache_write_per_million: None,
            cache_write_1h_per_million: None,
        }),
        ..Default::default()
    };
    let info = ModelInfo::new("gpt-4o", "openai", capabilities);

    let value = serde_json::to_value(&info).unwrap();
    assert_eq!(value["declared"]["input_modalities"][0], "text");
    assert_eq!(value["declared"]["input_modalities"][1], "image");
    assert_eq!(value["declared"]["output_modalities"][0], "text");
    assert!(
        value["declared"]["pricing"]
            .get("cache_write_per_million")
            .is_none()
    );

    let round_tripped: ModelInfo = serde_json::from_value(value).unwrap();
    assert_eq!(round_tripped, info);

    let modality: Modality = serde_json::from_str("\"image\"").unwrap();
    assert_eq!(modality, Modality::Image);
    let video: Modality = serde_json::from_str("\"video\"").unwrap();
    assert_eq!(video, Modality::Video);
    assert_eq!(serde_json::to_value(Modality::Video).unwrap(), "video");

    let minimal: ModelCapabilities =
        serde_json::from_str(r#"{"context_window":100,"max_output_tokens":10}"#).unwrap();
    assert!(minimal.input_modalities.is_empty());
    assert!(!minimal.tool_call);
    assert!(!minimal.reasoning);
    assert!(!minimal.prompt_caching);
    assert!(minimal.pricing.is_none());
}

// --- Image validation ------------------------------------------------------

#[test]
fn validate_images_accepts_valid_base64_and_trims_whitespace() {
    assert_eq!(ANTHROPIC_MAX_IMAGE_BYTES, 5 * 1024 * 1024);
    assert_eq!(OPENAI_MAX_IMAGE_BYTES, 20 * 1024 * 1024);

    // "YWJj" decodes to 3 bytes.
    let request = request_with_content(vec![
        ContentBlock::text("see"),
        image("image/png", "YWJj"),
        image("image/jpeg", "  ZGF0YQ==\n"),
        image("image/gif", "R0lGODlh"),
        image("image/webp", "UklGRg=="),
    ]);
    assert!(validate_request_images(&request, 6).is_ok());
}

#[test]
fn validate_images_rejects_invalid_inputs() {
    let max = 1024;

    let err = validate_request_images(
        &request_with_content(vec![image("image/svg+xml", "YWJj")]),
        max,
    )
    .unwrap_err();
    assert_unsupported(&err, "unsupported image media type: image/svg+xml");

    let err = validate_request_images(&request_with_content(vec![image("image/png", "   ")]), max)
        .unwrap_err();
    assert_unsupported(&err, "invalid image data");

    let err = validate_request_images(&request_with_content(vec![image("image/png", "!!!!")]), max)
        .unwrap_err();
    assert_unsupported(&err, "invalid image data");

    for bad in ["YWJ", "YW=j", "Y===", "AA=A", "===="] {
        let err =
            validate_request_images(&request_with_content(vec![image("image/png", bad)]), max)
                .unwrap_err();
        assert_unsupported(&err, "invalid image data");
        assert_eq!(err.kind, ErrorKind::UnsupportedMedia, "data {bad:?}");
    }
}

#[test]
fn validate_images_checks_decoded_size_and_nested_tool_results() {
    // "YWJjZGVm" decodes to 6 bytes.
    let request = request_with_content(vec![image("image/png", "YWJjZGVm")]);
    assert!(validate_request_images(&request, 6).is_ok());
    let err = validate_request_images(&request, 5).unwrap_err();
    assert_unsupported(&err, "image exceeds maximum size of 5 bytes");

    // One byte padded: "YQ==" decodes to 1 byte.
    let padded = request_with_content(vec![image("image/png", "YQ==")]);
    assert!(validate_request_images(&padded, 1).is_ok());
    assert!(validate_request_images(&padded, 0).is_err());

    let nested = ModelRequest {
        model: "test-model".into(),
        system: None,
        messages: vec![Message::tool_results(vec![ContentBlock::ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: Some("screenshot".into()),
            content: vec![
                ContentBlock::text("result"),
                ContentBlock::ToolResult {
                    tool_call_id: "call_inner".into(),
                    tool_name: None,
                    content: vec![image("image/svg+xml", "YWJj")],
                    is_error: false,
                    synthetic: false,
                    failure: None,
                },
            ],
            is_error: false,
            synthetic: false,
            failure: None,
        }])],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let err = validate_request_images(&nested, 1024).unwrap_err();
    assert_unsupported(&err, "unsupported image media type: image/svg+xml");
}

#[tokio::test]
async fn providers_reject_invalid_image_without_network() {
    let request = ModelRequest {
        model: "test-model".into(),
        system: None,
        messages: vec![Message::new(Role::User, vec![image("image/bmp", "YWJj")])],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let anthropic = AnthropicMessagesProvider::new("test-key").with_base_url("http://127.0.0.1:9");
    let event = anthropic.stream(request.clone()).next().await.unwrap();
    match event {
        ModelEvent::Error(error) => {
            assert_unsupported(&error, "unsupported image media type");
        }
        other => panic!("expected provider error, got {other:?}"),
    }

    let openai = OpenAiChatProvider::new("test-key").with_base_url("http://127.0.0.1:9/v1");
    let event = openai.stream(request).next().await.unwrap();
    match event {
        ModelEvent::Error(error) => {
            assert_unsupported(&error, "unsupported image media type");
        }
        other => panic!("expected provider error, got {other:?}"),
    }
}

// --- Context overflow classification --------------------------------------

fn text_request(model: &str) -> ModelRequest {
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

#[tokio::test]
async fn http_400_context_overflow_maps_to_context_overflow() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "type": "error",
            "error": {
                "type": "invalid_request_error",
                "message": "This model's maximum context length is 200000 tokens"
            }
        })))
        .mount(&server)
        .await;

    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(text_request("claude-sonnet-4-5"))
        .collect()
        .await;
    assert_eq!(events.len(), 1);
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::ContextOverflow, "error: {error:?}");
            assert!(!error.retryable);
            assert_eq!(loom_providers::http_status_of(error), Some(400));
            assert_eq!(
                error.provider_code.as_deref(),
                Some("invalid_request_error")
            );
            assert!(
                error.message.contains("maximum context length"),
                "message: {}",
                error.message
            );
        }
        other => panic!("expected context overflow, got {other:?}"),
    }

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "error": {"message": "maximum context length exceeded"}
        })))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(text_request("gpt-4o")).collect().await;
    assert!(matches!(
        events.as_slice(),
        [ModelEvent::Error(error)] if error.kind == ErrorKind::ContextOverflow
    ));
}

#[tokio::test]
async fn normal_http_400_stays_invalid_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "type": "error",
            "error": {"type": "invalid_request_error", "message": "invalid model name"}
        })))
        .mount(&server)
        .await;

    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(text_request("claude-sonnet-4-5"))
        .collect()
        .await;
    assert!(matches!(
        events.as_slice(),
        [ModelEvent::Error(error)]
            if error.kind == ErrorKind::InvalidRequest
                && !error.retryable
                && loom_providers::http_status_of(error) == Some(400)
                && error.phase == Some(ErrorPhase::Transport)
    ));
}

#[tokio::test]
async fn sse_error_frames_classify_context_overflow() {
    let server = MockServer::start().await;
    let sse = "data: {\"error\":{\"message\":\"maximum context length exceeded\"}}\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(text_request("gpt-4o")).collect().await;
    match events.as_slice() {
        [ModelEvent::Error(error)] => {
            assert_eq!(error.kind, ErrorKind::ContextOverflow, "error: {error:?}");
            assert!(!error.retryable);
            assert_eq!(error.phase, Some(ErrorPhase::Stream));
            assert!(error.message.contains("openai stream error"));
        }
        other => panic!("expected context overflow, got {other:?}"),
    }

    let server = MockServer::start().await;
    let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 250000 tokens > 200000 maximum\"}}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(text_request("claude-sonnet-4-5"))
        .collect()
        .await;
    match events.as_slice() {
        [ModelEvent::Error(error)] => {
            assert_eq!(error.kind, ErrorKind::ContextOverflow, "error: {error:?}");
            assert!(!error.retryable);
            assert_eq!(
                error.provider_code.as_deref(),
                Some("invalid_request_error")
            );
            assert!(error.message.contains("anthropic stream error"));
        }
        other => panic!("expected context overflow, got {other:?}"),
    }
}

#[tokio::test]
async fn normal_sse_error_stays_upstream_error() {
    let server = MockServer::start().await;
    let sse = "data: {\"error\":{\"message\":\"server exploded\"}}\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(text_request("gpt-4o")).collect().await;
    match events.as_slice() {
        [ModelEvent::Error(error)] => {
            assert_eq!(error.kind, ErrorKind::Upstream, "error: {error:?}");
            assert_eq!(error.phase, Some(ErrorPhase::Stream));
            assert!(error.message.contains("server exploded"));
        }
        other => panic!("expected provider error, got {other:?}"),
    }
}
