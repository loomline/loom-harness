//! Phase 4A regression and contract suite for `loom-providers`.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    ArtifactRef, CancellationToken, ContentBlock, ErrorKind, ErrorPhase, ExecutionControl,
    ExecutionRef, MediaKind, MediaSource, Message, Middleware, MiddlewareContext, MiddlewarePoint,
    ModelAttemptContext, ModelEvent, ModelParams, ModelProvider, ModelRequest, Next, RetryConfig,
    RetryMiddleware, Role, ThinkingConfig, ToolDefinition,
};
use loom_providers::{
    AnthropicMessagesProvider, AuthProvider, MaxTokensField, Modality, ModelCapabilities,
    ModelCatalog, ModelInfo, OpenAiChatCompat, OpenAiChatProvider, OpenAiResponsesProvider,
    RequestParts, StructuredOutputSupport, WireApi,
    build_anthropic_messages_request_with_capabilities, build_openai_chat_request_with_compat,
    build_openai_chat_request_with_options, build_openai_responses_request_with_capabilities,
};
use loom_testing::{WireProviderFormat, simulate_wire_cache};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn text_only_caps(structured_output: StructuredOutputSupport) -> ModelCapabilities {
    ModelCapabilities {
        context_window: 100_000,
        max_output_tokens: 4_096,
        input_modalities: vec![Modality::Text],
        output_modalities: vec![Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: true,
        structured_output,
        pricing: None,
        ..Default::default()
    }
}

fn vision_caps(structured_output: StructuredOutputSupport) -> ModelCapabilities {
    ModelCapabilities {
        input_modalities: vec![Modality::Text, Modality::Image],
        ..text_only_caps(structured_output)
    }
}

fn basic_request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: Some("sys".into()),
        messages: vec![Message::user("hi")],
        tools: Vec::new(),
        params: ModelParams {
            max_tokens: Some(256),
            ..Default::default()
        },
        attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

#[test]
fn single_source_token_and_media_constants_match_loom_compaction() {
    assert_eq!(
        loom_providers::CHARS_PER_TOKEN_ESTIMATE,
        loom_compaction::CHARS_PER_TOKEN_ESTIMATE
    );
    assert_eq!(
        loom_providers::IMAGE_TOKEN_ESTIMATE,
        loom_compaction::IMAGE_TOKEN_ESTIMATE
    );
    assert_eq!(
        loom_providers::AUDIO_TOKEN_ESTIMATE,
        loom_compaction::AUDIO_TOKEN_ESTIMATE
    );
    assert_eq!(
        loom_providers::FILE_TOKEN_ESTIMATE,
        loom_compaction::FILE_TOKEN_ESTIMATE
    );
    assert_eq!(
        loom_providers::VIDEO_TOKEN_ESTIMATE,
        loom_compaction::VIDEO_TOKEN_ESTIMATE
    );
    for kind in [
        MediaKind::Image,
        MediaKind::Audio,
        MediaKind::Video,
        MediaKind::File,
    ] {
        assert_eq!(
            loom_providers::media_token_estimate(&kind),
            loom_compaction::media_token_estimate(&kind)
        );
    }
}

#[test]
fn composite_catalog_keys_coexist_without_collision() {
    let mut catalog = ModelCatalog::new();
    let chat = ModelInfo::new(
        "gpt-5",
        "openai",
        vision_caps(StructuredOutputSupport::Native),
    )
    .with_api(WireApi::OpenAiChat);
    let responses = ModelInfo::new(
        "gpt-5",
        "openai-responses",
        ModelCapabilities {
            context_window: 200_000,
            max_output_tokens: 16_384,
            ..vision_caps(StructuredOutputSupport::Native)
        },
    )
    .with_api(WireApi::OpenAiResponses);

    catalog.insert(chat.clone());
    catalog.insert(responses.clone());

    assert_eq!(catalog.len(), 2);
    assert_eq!(
        catalog.get_by_key(&WireApi::OpenAiChat, Some("openai"), "gpt-5"),
        Some(&chat)
    );
    assert_eq!(
        catalog.get_by_key(&WireApi::OpenAiResponses, Some("openai-responses"), "gpt-5"),
        Some(&responses)
    );
    assert_eq!(
        catalog
            .get_for_provider("openai-responses", "gpt-5")
            .unwrap()
            .declared
            .context_window,
        200_000
    );
    assert_eq!(WireApi::AnthropicMessages.as_str(), "anthropic-messages");
    assert_eq!(WireApi::OpenAiChat.as_str(), "openai-chat");
    assert_eq!(WireApi::OpenAiResponses.as_str(), "openai-responses");
    assert_eq!(
        WireApi::parse("custom-wire"),
        WireApi::Custom("custom-wire".to_string())
    );
}

#[test]
fn structured_output_is_capability_driven_across_adapters() {
    let mut req = basic_request("m1");
    req.params.response_schema = Some(json!({
        "type": "object",
        "properties": {"ok": {"type": "boolean"}},
        "required": ["ok"]
    }));

    // Anthropic: Native emits output_format, Tool/None omit it.
    let a_tool = build_anthropic_messages_request_with_capabilities(
        &req,
        false,
        Some(&text_only_caps(StructuredOutputSupport::Tool)),
    )
    .unwrap();
    assert!(a_tool.get("output_format").is_none());
    let a_none = build_anthropic_messages_request_with_capabilities(
        &req,
        false,
        Some(&text_only_caps(StructuredOutputSupport::None)),
    )
    .unwrap();
    assert!(a_none.get("output_format").is_none());
    let a_native = build_anthropic_messages_request_with_capabilities(
        &req,
        false,
        Some(&text_only_caps(StructuredOutputSupport::Native)),
    )
    .unwrap();
    assert_eq!(a_native["output_format"]["type"], "json_schema");

    // OpenAI Chat: Native emits response_format, Tool/None omit it.
    let c_native = build_openai_chat_request_with_options(
        &req,
        &OpenAiChatCompat::openai_default(),
        Some(&text_only_caps(StructuredOutputSupport::Native)),
    )
    .unwrap();
    assert_eq!(c_native["response_format"]["type"], "json_schema");
    let c_tool = build_openai_chat_request_with_options(
        &req,
        &OpenAiChatCompat::openai_default(),
        Some(&text_only_caps(StructuredOutputSupport::Tool)),
    )
    .unwrap();
    assert!(c_tool.get("response_format").is_none());

    // OpenAI Responses: Native emits text.format, Tool/None omit it.
    let r_native = build_openai_responses_request_with_capabilities(
        &req,
        Some(&text_only_caps(StructuredOutputSupport::Native)),
    )
    .unwrap();
    assert_eq!(r_native["text"]["format"]["type"], "json_schema");
    let r_tool = build_openai_responses_request_with_capabilities(
        &req,
        Some(&text_only_caps(StructuredOutputSupport::Tool)),
    )
    .unwrap();
    assert!(r_tool.get("text").is_none());
}

#[tokio::test]
async fn openai_compat_matrix_controls_wire_payload_and_stream_rules() {
    let server = MockServer::start().await;
    let sse_no_finish = "data: {\"choices\":[{\"delta\":{\"reasoning\":\"step\",\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(sse_no_finish.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(&server)
        .await;

    let compat = OpenAiChatCompat {
        supports_developer_role: false,
        max_tokens_field: MaxTokensField::MaxCompletionTokens,
        reasoning_effort: false,
        reasoning_field: Some("reasoning_text".to_string()),
        usage_in_streaming: false,
        require_finish_reason: false,
        tool_result_name: true,
        assistant_after_tool_result: true,
        cache_control_format: true,
        supports_prompt_cache_retention: false,
        thinking_format: Some("enable_thinking".to_string()),
    };

    let mut req = basic_request("hybrid-model");
    req.params.thinking = Some(ThinkingConfig {
        enabled: true,
        budget_tokens: Some(2048),
    });
    req.messages = vec![
        Message::user("start"),
        Message::assistant(vec![ContentBlock::tool_call("call_1", "lookup", json!({}))]),
        Message::tool_results(vec![ContentBlock::tool_result(
            "call_1",
            Some("lookup".to_string()),
            vec![ContentBlock::text("found")],
            false,
        )]),
        Message::user("continue"),
    ];
    req.ephemeral_tail = vec![Message::user("ephemeral")];

    let provider = OpenAiChatProvider::new("test-key")
        .with_base_url(server.uri())
        .with_compat(compat.clone());
    let events: Vec<ModelEvent> = provider.stream(req.clone()).collect().await;
    let final_msg = events
        .into_iter()
        .find_map(|event| match event {
            ModelEvent::Message(msg) => Some(msg),
            _ => None,
        })
        .expect("require_finish_reason=false must allow [DONE] without finish_reason");
    assert!(final_msg.content.iter().any(|block| matches!(
        block,
        ContentBlock::Thinking { thinking, .. } if thinking == "step"
    )));

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let body: Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(body["max_completion_tokens"], 256);
    assert!(body.get("max_tokens").is_none());
    assert!(body.get("stream_options").is_none());
    assert!(body.get("reasoning_effort").is_none());
    assert_eq!(body["enable_thinking"], true);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(
        body["messages"][0]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(body["messages"][2]["reasoning_text"], "");
    assert_eq!(body["messages"][3]["role"], "tool");
    assert_eq!(body["messages"][3]["name"], "lookup");
    assert_eq!(body["messages"][4]["role"], "assistant");
    assert_eq!(body["messages"][4]["content"], "");
    // Cache breakpoint must stay pinned to S1+S2, never on ephemeral_tail.
    assert_eq!(body["messages"][5]["content"][0]["text"], "continue");
    assert_eq!(
        body["messages"][5]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    // Under `cache_control_format = true`, all user messages use canonical array form.
    assert_eq!(
        body["messages"][6]["content"],
        json!([{"type": "text", "text": "ephemeral"}])
    );

    // Sanity check builder matches directly.
    let direct = build_openai_chat_request_with_compat(&req, &compat).unwrap();
    assert_eq!(body, direct);
}

struct HmacSigningAuth {
    token: std::sync::Mutex<String>,
    refresh_once_allowed: AtomicBool,
    refresh_calls: AtomicUsize,
}

impl HmacSigningAuth {
    fn new(initial: &str, allow_refresh: bool) -> Self {
        Self {
            token: std::sync::Mutex::new(initial.to_string()),
            refresh_once_allowed: AtomicBool::new(allow_refresh),
            refresh_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl AuthProvider for HmacSigningAuth {
    async fn apply_auth(&self, parts: &mut RequestParts) -> Result<(), loom_core::LoomError> {
        let token = self.token.lock().unwrap().clone();
        let body_len = parts.body.len();
        parts.set_header("authorization", format!("Bearer {token}"));
        parts.set_header("x-signature", format!("{}:len={body_len}", parts.method));
        Ok(())
    }

    async fn on_unauthorized(&self) -> Result<bool, loom_core::LoomError> {
        self.refresh_calls.fetch_add(1, Ordering::SeqCst);
        if self.refresh_once_allowed.swap(false, Ordering::SeqCst) {
            *self.token.lock().unwrap() = "refreshed-token".to_string();
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

#[tokio::test]
async fn custom_auth_provider_signs_body_and_refreshes_once_on_401() {
    let server = MockServer::start().await;
    let attempt_counter = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&attempt_counter);
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(move |req: &wiremock::Request| {
            let n = counter.fetch_add(1, Ordering::SeqCst);
            let auth = req
                .headers
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if n == 0 && auth == "Bearer stale-token" {
                ResponseTemplate::new(401).set_body_json(json!({"error": {"message": "expired"}}))
            } else {
                ResponseTemplate::new(200)
                    .set_body_raw(sse.as_bytes().to_vec(), "text/event-stream")
            }
        })
        .mount(&server)
        .await;

    let signer = Arc::new(HmacSigningAuth::new("stale-token", true));
    let provider: Arc<dyn ModelProvider> = Arc::new(
        OpenAiChatProvider::new("unused")
            .with_base_url(server.uri())
            .with_auth_provider(signer.clone()),
    );
    let refresh = Arc::new(loom_providers::CredentialRefreshMiddleware::new(
        signer.clone(),
    ));
    let retry = RetryMiddleware::new(RetryConfig {
        max_retries: 1,
        initial_backoff: Duration::from_millis(1),
        max_backoff: Duration::from_millis(5),
        jitter: false,
    });
    let req = basic_request("gpt-4o");
    let attempt = req.attempt.clone();
    let exec = ExecutionRef::new("t", "a", "i");
    let ctrl = ExecutionControl::new(attempt.cancel.clone());
    let ctx = MiddlewareContext::new(&exec, &ctrl, Some(&attempt), MiddlewarePoint::ModelCall, 16);
    let provider_for_refresh = Arc::clone(&provider);
    let inner_exec = exec.clone();
    let inner_ctrl = ExecutionControl::new(attempt.cancel.clone());
    let inner_attempt = attempt.clone();
    let next = Next::new(MiddlewarePoint::ModelCall, "retry", 16, move |req| {
        let provider = Arc::clone(&provider_for_refresh);
        let refresh = Arc::clone(&refresh);
        let inner_exec = inner_exec.clone();
        let inner_ctrl = ExecutionControl::new(inner_ctrl.cancel.clone());
        let inner_attempt = inner_attempt.clone();
        Box::pin(async move {
            let inner_ctx = MiddlewareContext::new(
                &inner_exec,
                &inner_ctrl,
                Some(&inner_attempt),
                MiddlewarePoint::ModelCall,
                4,
            );
            let inner_next = Next::new(
                MiddlewarePoint::ModelCall,
                "credential_refresh",
                4,
                move |inner_req| {
                    let provider = Arc::clone(&provider);
                    Box::pin(async move { provider.stream(inner_req) })
                },
            );
            refresh.model_call(&inner_ctx, req, inner_next).await
        })
    });
    let events: Vec<ModelEvent> = retry.model_call(&ctx, req, next).await.collect().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "events: {events:?}, refresh_calls: {}",
        signer.refresh_calls.load(Ordering::SeqCst)
    );
    assert_eq!(signer.refresh_calls.load(Ordering::SeqCst), 1);

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 2);
    let sig0 = received[0]
        .headers
        .get("x-signature")
        .unwrap()
        .to_str()
        .unwrap();
    assert_eq!(sig0, format!("POST:len={}", received[0].body.len()));
    assert_eq!(
        received[1]
            .headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap(),
        "Bearer refreshed-token"
    );

    // Persistent 401 on retry (attempt == 1) must be non-retryable and must not refresh again.
    let server2 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(401).set_body_json(json!({"error": {"message": "denied"}})),
        )
        .mount(&server2)
        .await;
    let signer2 = Arc::new(HmacSigningAuth::new("bad", true));
    let provider2 = OpenAiChatProvider::new("unused")
        .with_base_url(server2.uri())
        .with_auth_provider(signer2.clone());
    let mut retry_req = basic_request("gpt-4o");
    retry_req.attempt = retry_req.attempt.next_attempt();
    let events2: Vec<ModelEvent> = provider2.stream(retry_req).collect().await;
    match &events2[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::Auth);
            assert!(!error.retryable);
        }
        other => panic!("expected non-retryable auth error, got {other:?}"),
    }
    assert_eq!(signer2.refresh_calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn error_classification_matrix_covers_529_408_409_and_quota_429() {
    let cases = [
        (
            529,
            None,
            json!({"error": {"type": "overloaded_error", "message": "overloaded"}}),
            ErrorKind::Upstream,
            true,
        ),
        (
            408,
            None,
            json!({"error": {"type": "timeout", "message": "request timeout"}}),
            ErrorKind::Timeout,
            true,
        ),
        (
            409,
            None,
            json!({"error": {"type": "conflict", "message": "resource conflict"}}),
            ErrorKind::Upstream,
            true,
        ),
        (
            429,
            None,
            json!({"error": {"code": "billing_hard_limit", "message": "limit reached"}}),
            ErrorKind::QuotaExhausted,
            false,
        ),
        (
            429,
            None,
            json!({"error": {"code": "credit_balance_too_low", "message": "top up"}}),
            ErrorKind::QuotaExhausted,
            false,
        ),
        (
            429,
            Some("3"),
            json!({"error": {"code": "quota_exceeded", "message": "slow down"}}),
            ErrorKind::QuotaExhausted,
            false,
        ),
    ];

    for (status, retry_after, body, expected_kind, expected_retryable) in cases {
        let server = MockServer::start().await;
        let mut response = ResponseTemplate::new(status).set_body_json(body);
        if let Some(value) = retry_after {
            response = response.insert_header("retry-after", value);
        }
        Mock::given(method("POST"))
            .and(path("/chat/completions"))
            .respond_with(response)
            .mount(&server)
            .await;

        let provider = OpenAiChatProvider::new("key").with_base_url(server.uri());
        let events: Vec<ModelEvent> = provider.stream(basic_request("gpt-4o")).collect().await;
        match &events[0] {
            ModelEvent::Error(error) => {
                assert_eq!(error.kind, expected_kind, "status {status}: {error:?}");
                assert_eq!(
                    error.retryable, expected_retryable,
                    "status {status}: {error:?}"
                );
            }
            other => panic!("expected error for status {status}, got {other:?}"),
        }
    }
}

#[tokio::test]
async fn stream_idle_timeout_emits_timeout_error_across_adapters() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let _ = socket.read(&mut buf).await;
                let _ = socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ntransfer-encoding: chunked\r\n\r\n",
                    )
                    .await;
                let _ = socket.flush().await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            });
        }
    });

    let base_url = format!("http://{addr}");
    let timeout = Duration::from_millis(80);
    let providers: Vec<Box<dyn ModelProvider>> = vec![
        Box::new(
            AnthropicMessagesProvider::new("k")
                .with_base_url(&base_url)
                .with_stream_idle_timeout(timeout),
        ),
        Box::new(
            OpenAiChatProvider::new("k")
                .with_base_url(&base_url)
                .with_stream_idle_timeout(timeout),
        ),
        Box::new(
            OpenAiResponsesProvider::new("k")
                .with_base_url(&base_url)
                .with_stream_idle_timeout(timeout),
        ),
    ];

    for provider in providers {
        let events: Vec<ModelEvent> = provider.stream(basic_request("m")).collect().await;
        match events.last() {
            Some(ModelEvent::Error(error)) => {
                assert_eq!(
                    error.kind,
                    ErrorKind::Timeout,
                    "provider {}",
                    provider.name()
                );
                assert_eq!(error.phase, Some(ErrorPhase::Stream));
            }
            other => panic!(
                "expected timeout error for {}, got {other:?}",
                provider.name()
            ),
        }
    }
    handle.abort();
}

#[tokio::test]
async fn provider_boundary_rejects_unsupported_media_and_artifacts_before_http() {
    let server = MockServer::start().await;
    let provider = OpenAiChatProvider::new("key")
        .with_base_url(server.uri())
        .with_model_capabilities(text_only_caps(StructuredOutputSupport::Native));

    // Unsupported image modality on text-only model fails closed before HTTP.
    let mut img_req = basic_request("text-only");
    img_req.messages = vec![Message::new(
        Role::User,
        vec![ContentBlock::image("image/png", "AAAA")],
    )];
    let events: Vec<ModelEvent> = provider.stream(img_req).collect().await;
    match &events[0] {
        ModelEvent::Error(error) => {
            assert_eq!(error.kind, ErrorKind::UnsupportedMedia);
            assert_eq!(error.phase, Some(ErrorPhase::Setup));
        }
        other => panic!("expected UnsupportedMedia, got {other:?}"),
    }

    // Unresolved Artifact fails closed before HTTP.
    let mut art_req = basic_request("text-only");
    art_req.messages = vec![Message::new(
        Role::User,
        vec![ContentBlock::Media {
            kind: MediaKind::Image,
            media_type: "image/png".into(),
            source: MediaSource::Artifact(ArtifactRef {
                id: "deadbeef".into(),
                location: "blob://deadbeef".into(),
                bytes: 4,
                sha256: None,
            }),
            name: None,
        }],
    )];
    let art_events: Vec<ModelEvent> = provider.stream(art_req).collect().await;
    match &art_events[0] {
        ModelEvent::Error(error) => assert_eq!(error.kind, ErrorKind::UnsupportedMedia),
        other => panic!("expected UnsupportedMedia for artifact, got {other:?}"),
    }

    assert!(server.received_requests().await.unwrap().is_empty());
}

#[test]
fn offline_wire_cache_simulator_exceeds_ninety_percent_warm_hit_ratio() {
    let system = (0..40)
        .map(|idx| {
            format!(
                "Instruction {idx:02}: keep stable S0 prefix and preserve tool schema ordering."
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let tools = vec![ToolDefinition {
        name: "query_item".into(),
        description: "Look up a structured record by opaque identifier.".into(),
        parameters: json!({
            "type": "object",
            "properties": {"id": {"type": "string"}},
            "required": ["id"]
        }),
    }];
    let mut history = vec![Message::user("Start controlled cache evaluation.")];
    let mut requests = Vec::new();
    for step in 0..24 {
        if step > 0 {
            let call_id = format!("call-{step:02}");
            history.push(Message::assistant(vec![ContentBlock::tool_call(
                &call_id,
                "query_item",
                json!({"id": format!("item-{step:02}")}),
            )]));
            history.push(Message::tool_results(vec![ContentBlock::tool_result(
                &call_id,
                Some("query_item".into()),
                vec![ContentBlock::text(format!("record payload {step:02}"))],
                false,
            )]));
        }
        requests.push(ModelRequest {
            model: "test-model".into(),
            system: Some(system.clone()),
            messages: history.clone(),
            ephemeral_tail: vec![Message::user(format!("[s3] step={step}"))],
            tools: tools.clone(),
            params: ModelParams::default(),
            attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
            prompt_cache_key: Some("session:phase4a-cache".into()),
            ..Default::default()
        });
    }

    let anthropic: Vec<Value> = requests
        .iter()
        .map(|req| build_anthropic_messages_request_with_capabilities(req, true, None).unwrap())
        .collect();
    let openai_chat: Vec<Value> = requests
        .iter()
        .map(|req| {
            build_openai_chat_request_with_compat(req, &OpenAiChatCompat::openai_default()).unwrap()
        })
        .collect();
    let openai_responses: Vec<Value> = requests
        .iter()
        .map(|req| build_openai_responses_request_with_capabilities(req, None).unwrap())
        .collect();

    for (label, format, bodies) in [
        ("anthropic", WireProviderFormat::Anthropic, &anthropic),
        ("openai-chat", WireProviderFormat::OpenAiChat, &openai_chat),
        (
            "openai-responses",
            WireProviderFormat::OpenAiResponses,
            &openai_responses,
        ),
    ] {
        let report = simulate_wire_cache(format, bodies, &["[s3]"]);
        assert!(
            report.warm_hit_ratio >= 0.90,
            "{label} warm prefix hit ratio {:.4} below 0.90",
            report.warm_hit_ratio
        );
    }
}
