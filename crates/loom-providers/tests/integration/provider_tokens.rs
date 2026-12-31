use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ErrorPhase, MediaKind, MediaSource, Message,
    ModelEvent, ModelParams, ModelProvider, ModelRequest, Role,
};
use loom_providers::{
    AUDIO_TOKEN_ESTIMATE, AnthropicMessagesProvider, CHARS_PER_TOKEN_ESTIMATE, FILE_TOKEN_ESTIMATE,
    HeuristicTokenCounter, IMAGE_TOKEN_ESTIMATE, Modality, ModelCapabilities, ModelInfo,
    TokenCounter, TokenEstimate, VIDEO_TOKEN_ESTIMATE, estimate_request_tokens,
};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn model(input_modalities: Vec<Modality>) -> ModelInfo {
    ModelInfo::new(
        "test-model",
        "test",
        ModelCapabilities {
            context_window: 100_000,
            max_output_tokens: 4_096,
            input_modalities,
            output_modalities: vec![Modality::Text],
            tool_call: true,
            reasoning: false,
            prompt_caching: false,
            structured_output: Default::default(),
            pricing: None,
            ..Default::default()
        },
    )
}

fn request(messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: Some("abcd".into()),
        messages,
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn image_block() -> ContentBlock {
    ContentBlock::Media {
        kind: MediaKind::Image,
        media_type: "image/png".into(),
        source: MediaSource::Base64 {
            data: "YWJj".into(),
        },
        name: None,
    }
}

#[test]
fn heuristic_estimates_text_at_four_chars_per_token_rounded_up() {
    assert_eq!(CHARS_PER_TOKEN_ESTIMATE, 4);
    assert_eq!(IMAGE_TOKEN_ESTIMATE, 1200);
    assert_eq!(AUDIO_TOKEN_ESTIMATE, 2000);
    assert_eq!(VIDEO_TOKEN_ESTIMATE, 4000);
    assert_eq!(FILE_TOKEN_ESTIMATE, 1000);

    let model = model(vec![Modality::Text, Modality::Image]);
    // system 4 chars + message text 6 chars = 10 chars -> ceil(10/4) = 3.
    let request = request(vec![Message::user("efghij")]);
    assert_eq!(estimate_request_tokens(&model, &request), 3);
    let counter = HeuristicTokenCounter::new();
    assert_eq!(
        counter.estimate(&model, &request),
        TokenEstimate { input_tokens: 3 }
    );
    let dynamic: &dyn TokenCounter = &HeuristicTokenCounter;
    assert_eq!(dynamic.count_request_tokens(&model, &request), 3);
}

#[test]
fn heuristic_uses_flat_media_budgets_and_nested_tool_media() {
    let image_model = model(vec![Modality::Text, Modality::Image]);
    let text_only_model = model(vec![Modality::Text]);

    let image_request = ModelRequest {
        system: None,
        ..request(vec![Message::new(Role::User, vec![image_block()])])
    };
    assert_eq!(
        estimate_request_tokens(&image_model, &image_request),
        IMAGE_TOKEN_ESTIMATE
    );
    assert_eq!(
        estimate_request_tokens(&text_only_model, &image_request),
        IMAGE_TOKEN_ESTIMATE
    );

    let nested = ModelRequest {
        system: None,
        ..request(vec![Message::tool_results(vec![
            ContentBlock::ToolResult {
                tool_call_id: "call_1".into(),
                tool_name: Some("read".into()),
                content: vec![image_block()],
                is_error: false,
                synthetic: false,
                failure: None,
            },
        ])])
    };
    assert_eq!(
        estimate_request_tokens(&image_model, &nested),
        IMAGE_TOKEN_ESTIMATE
    );

    let audio = ContentBlock::Media {
        kind: MediaKind::Audio,
        media_type: "audio/mpeg".into(),
        source: MediaSource::Base64 {
            data: "YWJj".into(),
        },
        name: None,
    };
    let audio_request = ModelRequest {
        system: None,
        ..request(vec![Message::new(Role::User, vec![audio])])
    };
    assert_eq!(
        estimate_request_tokens(&image_model, &audio_request),
        AUDIO_TOKEN_ESTIMATE
    );
}

#[test]
fn heuristic_counts_tool_definitions() {
    let model = model(vec![Modality::Text]);
    let parameters = serde_json::json!({
        "type": "object",
        "properties": {"query": {"type": "string"}}
    });
    let request = ModelRequest {
        system: None,
        tools: vec![loom_core::ToolDefinition {
            name: "search".into(),
            description: "search the docs".into(),
            parameters: parameters.clone(),
        }],
        ..request(vec![])
    };
    let expected_chars = "search".len() + "search the docs".len() + parameters.to_string().len();
    assert_eq!(
        estimate_request_tokens(&model, &request),
        expected_chars.div_ceil(4)
    );
}

#[tokio::test]
async fn anthropic_count_tokens_calls_endpoint_and_parses_result() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .and(header("x-api-key", "test-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "input_tokens": 42
        })))
        .expect(1)
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::from_api_key("test-key").with_base_url(server.uri());
    let estimate = provider
        .count_tokens(&request(vec![Message::user("hello")]))
        .await
        .unwrap();
    assert_eq!(estimate, TokenEstimate { input_tokens: 42 });
    server.verify().await;

    let requests = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    assert!(body.get("stream").is_none(), "{body}");
    assert!(body.get("messages").is_some(), "{body}");
}

#[tokio::test]
async fn anthropic_count_tokens_classifies_http_and_parse_errors() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "3")
                .set_body_string("{\"error\":{\"message\":\"slow down\"}}"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::from_api_key("test-key").with_base_url(server.uri());
    let error = provider
        .count_tokens(&request(vec![Message::user("hello")]))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::RateLimit, "{error:?}");
    assert!(error.retryable);
    assert_eq!(error.retry_after_ms, Some(3000));
    server.verify().await;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
        .expect(1)
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::from_api_key("test-key").with_base_url(server.uri());
    let error = provider
        .count_tokens(&request(vec![Message::user("hello")]))
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Upstream, "{error:?}");
    assert!(!error.retryable);
    assert_eq!(error.phase, Some(ErrorPhase::Stream));
    server.verify().await;
}

#[tokio::test]
async fn streaming_still_works_with_token_helpers_enabled() {
    let server = MockServer::start().await;
    let sse = "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> =
        futures::StreamExt::collect(provider.stream(request(vec![Message::user("hi")]))).await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_)))
    );
}
