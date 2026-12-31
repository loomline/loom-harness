use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest, Role, StopReason, ThinkingConfig, Usage,
};
use loom_providers::{
    AnthropicMessagesProvider, CatalogCacheState, CatalogRefreshOutcome, MemoryCredentialStore,
    ModelCapabilities, ModelCatalog, ModelInfo, OAuthConfig, OAuthToken, OpenAiChatProvider,
    OpenAiResponsesProvider, ProviderAuth, build_anthropic_messages_request,
    build_openai_chat_request, build_openai_responses_request,
};
use serde_json::json;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request(messages: Vec<Message>, params: ModelParams) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: Some("system".into()),
        messages,
        tools: vec![],
        params,
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn stream_request(model: &str) -> ModelRequest {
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

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

// Finding 1: Responses incomplete with tool calls must not look executable.

#[tokio::test]
async fn responses_incomplete_max_output_tokens_with_tool_call_is_max_tokens() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":""}}

data: {"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"path\":\"a.txt\"}"}

data: {"type":"response.incomplete","response":{"id":"resp_1","status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"a.txt\"}"}],"usage":{"input_tokens":4,"output_tokens":2}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    let message = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => Some(message),
            _ => None,
        })
        .expect("expected final message");
    assert_eq!(
        message.stop_reason,
        Some(StopReason::MaxTokens),
        "{events:?}"
    );
    assert!(matches!(message.content[0], ContentBlock::ToolCall { .. }));
}

#[tokio::test]
async fn responses_incomplete_content_filter_is_an_error() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.incomplete","response":{"id":"resp_1","status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":[],"usage":{"input_tokens":4,"output_tokens":2}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    match events.as_slice() {
        [ModelEvent::Error(error)] => {
            assert_eq!(error.kind, ErrorKind::ContentFiltered, "{error:?}");
            assert!(!error.retryable, "{error:?}");
            assert!(
                error.message.contains("content_filter"),
                "message: {}",
                error.message
            );
        }
        other => panic!("expected incomplete content_filter error, got {other:?}"),
    }
}

// Finding 2: Anthropic thinking budget clamp and temperature omission.

#[test]
fn anthropic_clamps_thinking_budget_below_effective_max_tokens() {
    let req = request(
        vec![Message::user("hi")],
        ModelParams {
            max_tokens: None,
            thinking: Some(ThinkingConfig {
                enabled: true,
                budget_tokens: Some(8192),
            }),
            ..Default::default()
        },
    );
    let body = build_anthropic_messages_request(&req).unwrap();
    assert_eq!(body["max_tokens"], 4096);
    let budget = body["thinking"]["budget_tokens"].as_u64().unwrap();
    assert!(budget < 4096, "budget {budget} must stay below max_tokens");
    assert!(
        budget >= 1024,
        "budget {budget} must respect the API minimum"
    );
}

#[test]
fn anthropic_small_max_tokens_keeps_thinking_valid() {
    let req = request(
        vec![Message::user("hi")],
        ModelParams {
            max_tokens: Some(1500),
            thinking: Some(ThinkingConfig {
                enabled: true,
                budget_tokens: Some(4096),
            }),
            ..Default::default()
        },
    );
    let body = build_anthropic_messages_request(&req).unwrap();
    assert_eq!(body["max_tokens"], 1500);
    assert!(
        body.get("thinking").is_none(),
        "thinking cannot fit under max_tokens 1500: {body}"
    );

    let req = request(
        vec![Message::user("hi")],
        ModelParams {
            max_tokens: Some(3000),
            thinking: Some(ThinkingConfig {
                enabled: true,
                budget_tokens: Some(4096),
            }),
            ..Default::default()
        },
    );
    let body = build_anthropic_messages_request(&req).unwrap();
    let budget = body["thinking"]["budget_tokens"].as_u64().unwrap();
    assert!((1024..3000).contains(&budget), "budget {budget}");
}

#[test]
fn anthropic_omits_temperature_when_thinking_enabled() {
    let req = request(
        vec![Message::user("hi")],
        ModelParams {
            max_tokens: Some(4096),
            temperature: Some(0.5),
            thinking: Some(ThinkingConfig {
                enabled: true,
                budget_tokens: Some(1024),
            }),
            ..Default::default()
        },
    );
    let body = build_anthropic_messages_request(&req).unwrap();
    assert!(
        body.get("temperature").is_none(),
        "temperature is incompatible with extended thinking: {body}"
    );
}

#[test]
fn anthropic_omits_top_p_when_thinking_enabled() {
    let req = request(
        vec![Message::user("hi")],
        ModelParams {
            max_tokens: Some(4096),
            top_p: Some(0.9),
            thinking: Some(ThinkingConfig {
                enabled: true,
                budget_tokens: Some(1024),
            }),
            ..Default::default()
        },
    );
    let body = build_anthropic_messages_request(&req).unwrap();
    assert!(
        body.get("top_p").is_none(),
        "top_p is incompatible with extended thinking: {body}"
    );

    let req = request(
        vec![Message::user("hi")],
        ModelParams {
            top_p: Some(0.9),
            ..Default::default()
        },
    );
    let body = build_anthropic_messages_request(&req).unwrap();
    assert_eq!(body["top_p"], 0.9);
}

// Finding 3: Responses reasoning output and block-index alignment.

#[tokio::test]
async fn responses_streams_reasoning_and_keeps_block_indices_aligned() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[]}}

data: {"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":"rs_1","summary_index":0,"delta":"step "}

data: {"type":"response.reasoning_summary_text.delta","output_index":0,"item_id":"rs_1","summary_index":0,"delta":"one"}

data: {"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"step one"}]}}

data: {"type":"response.output_item.added","output_index":1,"item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}

data: {"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"answer"}

data: {"type":"response.output_item.done","output_index":1,"item":{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}}

data: {"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"step one"}]},{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"answer"}]}],"usage":{"input_tokens":10,"output_tokens":5}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-5")).collect().await;
    assert_eq!(
        events,
        vec![
            ModelEvent::ThinkingDelta {
                index: 0,
                delta: "step ".into(),
            },
            ModelEvent::ThinkingDelta {
                index: 0,
                delta: "one".into(),
            },
            ModelEvent::TextDelta {
                index: 1,
                delta: "answer".into(),
            },
            ModelEvent::BlockEnd { index: 0 },
            ModelEvent::BlockEnd { index: 1 },
            ModelEvent::Message(Message {
                provenance: None,
                provider: Some("openai-responses".into()),
                model: Some("gpt-5".into()),
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "step one".into(),
                        signature: Some(
                            serde_json::json!({
                                "id": "rs_1",
                                "type": "reasoning",
                                "summary": [{"type": "summary_text", "text": "step one"}]
                            })
                            .to_string()
                        ),
                    },
                    ContentBlock::Text {
                        text: "answer".into(),
                    },
                ],
                stop_reason: Some(StopReason::EndTurn),
                usage: Some(Usage {
                    input_tokens: 10,
                    output_tokens: 5,
                    cache_read_input_tokens: None,
                    cache_creation_input_tokens: None,
                    cache_creation_5m_input_tokens: None,
                    cache_creation_1h_input_tokens: None,
                    budget_units: None,
                    reasoning_tokens: None,
                }),
            }),
        ]
    );
}

#[tokio::test]
async fn responses_empty_reasoning_item_does_not_shift_tool_block_index() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[]}}

data: {"type":"response.output_item.added","output_index":1,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":""}}

data: {"type":"response.function_call_arguments.delta","output_index":1,"item_id":"fc_1","delta":"{\"path\":\"a.txt\"}"}

data: {"type":"response.completed","response":{"id":"resp_2","status":"completed","output":[{"id":"rs_1","type":"reasoning","summary":[]},{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"a.txt\"}"}],"usage":{"input_tokens":9,"output_tokens":4}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-5")).collect().await;
    assert_eq!(
        events,
        vec![
            ModelEvent::ToolCallStart {
                index: 0,
                id: "call_1".into(),
                name: "read".into(),
            },
            ModelEvent::ToolCallArgsDelta {
                index: 0,
                delta: "{\"path\":\"a.txt\"}".into(),
            },
            ModelEvent::BlockEnd { index: 0 },
            ModelEvent::Message(Message {
                provenance: None,
                provider: Some("openai-responses".into()),
                model: Some("gpt-5".into()),
                role: Role::Assistant,
                content: vec![ContentBlock::ToolCall {
                    id: "call_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.txt"}),
                    arguments_error: None,
                }],
                stop_reason: Some(StopReason::ToolUse),
                usage: Some(Usage {
                    input_tokens: 9,
                    output_tokens: 4,
                    cache_read_input_tokens: None,
                    cache_creation_input_tokens: None,
                    cache_creation_5m_input_tokens: None,
                    cache_creation_1h_input_tokens: None,
                    budget_units: None,
                    reasoning_tokens: None,
                }),
            }),
        ]
    );
}

// Finding 4: OpenAI Chat final content order matches assigned block indices.

fn assistant_message(events: &[ModelEvent]) -> Message {
    events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => Some(message.clone()),
            _ => None,
        })
        .expect("expected final message")
}

#[tokio::test]
async fn openai_chat_text_before_reasoning_keeps_final_block_order() {
    let server = MockServer::start().await;
    let sse = r#"data: {"choices":[{"delta":{"content":"Hello"},"finish_reason":null}]}

data: {"choices":[{"delta":{"reasoning_content":"think"},"finish_reason":null}]}

data: {"choices":[{"delta":{},"finish_reason":"stop"}]}

data: [DONE]

"#;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4o")).collect().await;
    let message = assistant_message(&events);
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::TextDelta { index, .. } => Some(("text", *index)),
                ModelEvent::ThinkingDelta { index, .. } => Some(("thinking", *index)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![("text", 0), ("thinking", 1)]
    );
    assert_eq!(
        message.content,
        vec![
            ContentBlock::Text {
                text: "Hello".into(),
            },
            ContentBlock::Thinking {
                thinking: "think".into(),
                signature: Some("reasoning_content".into()),
            },
        ]
    );
}

#[tokio::test]
async fn openai_chat_out_of_order_tool_indexes_keep_final_block_order() {
    let server = MockServer::start().await;
    let sse = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":2,"id":"call_b","type":"function","function":{"name":"write","arguments":"{}"}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":"{}"}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4o")).collect().await;
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::ToolCallStart { index, id, .. } => Some((*index, id.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![(0, "call_b"), (1, "call_a")]
    );
    let message = assistant_message(&events);
    assert_eq!(
        message.content,
        vec![
            ContentBlock::ToolCall {
                id: "call_b".into(),
                name: "write".into(),
                arguments: json!({}),
                arguments_error: None,
            },
            ContentBlock::ToolCall {
                id: "call_a".into(),
                name: "read".into(),
                arguments: json!({}),
                arguments_error: None,
            },
        ]
    );
}

// Finding 5: thinking levels map to provider reasoning effort fields.

#[test]
fn responses_thinking_budget_maps_to_distinct_effort_levels() {
    let effort_for = |budget: u32| {
        let body = build_openai_responses_request(&request(
            vec![Message::user("hi")],
            ModelParams {
                thinking: Some(ThinkingConfig {
                    enabled: true,
                    budget_tokens: Some(budget),
                }),
                ..Default::default()
            },
        ))
        .unwrap();
        body["reasoning"]["effort"].as_str().unwrap().to_string()
    };
    let low = effort_for(1024);
    let high = effort_for(8192);
    assert_eq!(low, "low");
    assert_eq!(high, "high");
    assert_ne!(low, high);
}

#[test]
fn openai_chat_thinking_enabled_sends_reasoning_effort() {
    let effort_for = |budget: u32| {
        let body = build_openai_chat_request(&request(
            vec![Message::user("hi")],
            ModelParams {
                thinking: Some(ThinkingConfig {
                    enabled: true,
                    budget_tokens: Some(budget),
                }),
                ..Default::default()
            },
        ))
        .unwrap();
        body["reasoning_effort"].as_str().unwrap().to_string()
    };
    assert_eq!(effort_for(1024), "low");
    assert_eq!(effort_for(4096), "medium");
    assert_eq!(effort_for(8192), "high");
}

// Finding 6: cancellation interrupts OAuth refresh/header resolution and error-body reads.

#[tokio::test]
async fn cancel_interrupts_oauth_refresh_during_header_resolution() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(json!({"access_token": "new", "expires_in": 3600})),
        )
        .mount(&server)
        .await;

    let store = Arc::new(MemoryCredentialStore::new());
    store.insert(
        "client-id",
        OAuthToken {
            access_token: "old".into(),
            refresh_token: Some("refresh".into()),
            expires_at_ms: Some(now_ms().saturating_sub(1_000)),
            token_type: None,
        },
    );
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("{}/oauth/token", server.uri()), "client-id"),
        store,
    );
    let provider = AnthropicMessagesProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());
    let request = stream_request("claude-sonnet-4-5");
    let cancel = request.attempt.cancel.clone();
    let task = tokio::spawn(async move { provider.stream(request).collect::<Vec<_>>().await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel.cancel();
    let events = tokio::time::timeout(Duration::from_millis(750), task)
        .await
        .expect("cancellation interrupted OAuth refresh")
        .unwrap();
    assert!(events.is_empty(), "{events:?}");
}

#[tokio::test]
async fn cancel_interrupts_provider_error_body_read() {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf);
        let _ = stream.write_all(
            b"HTTP/1.1 500 Internal Server Error\r\ncontent-type: text/plain\r\ncontent-length: 5\r\n\r\n",
        );
        let _ = stream.flush();
        std::thread::sleep(Duration::from_secs(5));
        let _ = stream.write_all(b"error");
        let _ = stream.flush();
    });
    let provider =
        AnthropicMessagesProvider::new("test-key").with_base_url(format!("http://{addr}"));
    let request = stream_request("claude-sonnet-4-5");
    let cancel = request.attempt.cancel.clone();
    let task = tokio::spawn(async move { provider.stream(request).collect::<Vec<_>>().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    cancel.cancel();
    let events = tokio::time::timeout(Duration::from_millis(750), task)
        .await
        .expect("cancellation interrupted error body read")
        .unwrap();
    assert!(events.is_empty(), "{events:?}");
}

#[tokio::test]
async fn cancel_interrupts_count_tokens_header_resolution() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(5))
                .set_body_json(json!({"access_token": "new", "expires_in": 3600})),
        )
        .mount(&server)
        .await;

    let store = Arc::new(MemoryCredentialStore::new());
    store.insert(
        "client-id",
        OAuthToken {
            access_token: "old".into(),
            refresh_token: Some("refresh".into()),
            expires_at_ms: Some(now_ms().saturating_sub(1_000)),
            token_type: None,
        },
    );
    let auth = ProviderAuth::oauth(
        OAuthConfig::new(format!("{}/oauth/token", server.uri()), "client-id"),
        store,
    );
    let provider = AnthropicMessagesProvider::from_api_key("ignored")
        .with_auth(auth)
        .with_base_url(server.uri());
    let req = stream_request("claude-sonnet-4-5");
    let cancel = req.attempt.cancel.clone();
    let task = tokio::spawn(async move { provider.count_tokens(&req).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_millis(750), task)
        .await
        .expect("cancellation interrupted count_tokens header resolution")
        .unwrap();
    let error = result.expect_err("cancelled count_tokens must fail");
    assert_eq!(error.kind, ErrorKind::Cancelled, "{error:?}");
}

// Finding 7: cache_write_tokens accounting for both OpenAI adapters.

#[tokio::test]
async fn openai_chat_usage_subtracts_cache_write_tokens() {
    let server = MockServer::start().await;
    let sse = r#"data: {"choices":[{"delta":{"content":"ok"},"finish_reason":"stop"}]}

data: {"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":5,"prompt_tokens_details":{"cached_tokens":10,"cache_write_tokens":20}}}

data: [DONE]

"#;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4o")).collect().await;
    let usage = assistant_message(&events).usage.unwrap();
    assert_eq!(usage.input_tokens, 70);
    assert_eq!(usage.cache_read_input_tokens, Some(10));
    assert_eq!(usage.cache_creation_input_tokens, Some(20));
}

#[tokio::test]
async fn responses_usage_subtracts_cache_write_tokens() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_text.delta","output_index":0,"delta":"ok"}

data: {"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}],"usage":{"input_tokens":100,"output_tokens":5,"input_tokens_details":{"cached_tokens":10,"cache_write_tokens":20}}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    let usage = assistant_message(&events).usage.unwrap();
    assert_eq!(usage.input_tokens, 70);
    assert_eq!(usage.cache_read_input_tokens, Some(10));
    assert_eq!(usage.cache_creation_input_tokens, Some(20));
}

// Finding 8: Anthropic redacted_thinking round-trips.

#[tokio::test]
async fn anthropic_redacted_thinking_is_preserved_and_replayed() {
    let server = MockServer::start().await;
    let sse = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"usage":{"input_tokens":3,"output_tokens":1}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"opaque_blob"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"answer"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":2}}

event: message_stop
data: {"type":"message_stop"}

"#;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(stream_request("claude-sonnet-4-5"))
        .collect()
        .await;
    let message = assistant_message(&events);
    let redacted = message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::Thinking { signature, .. }
                if signature.as_deref() == Some("opaque_blob") =>
            {
                Some(block.clone())
            }
            _ => None,
        })
        .expect("redacted thinking block with opaque signature");
    assert!(matches!(redacted, ContentBlock::Thinking { .. }));

    let mut round_trip = request(vec![Message::user("hi"), message], ModelParams::default());
    // Round-trip requests target the same model so thinking blocks are not
    // treated as foreign-source handoff content.
    round_trip.model = "claude-sonnet-4-5".into();
    let body = build_anthropic_messages_request(&round_trip).unwrap();
    let assistant = body["messages"][1]["content"].as_array().unwrap();
    assert!(
        assistant
            .iter()
            .any(|block| block == &json!({"type":"redacted_thinking","data":"opaque_blob"})),
        "assistant blocks: {assistant:?}"
    );
}

// Finding 9: OpenAI Chat accepts compatible providers' reasoning fields.

#[tokio::test]
async fn openai_chat_accepts_reasoning_and_reasoning_text_deltas() {
    let server = MockServer::start().await;
    let sse = r#"data: {"choices":[{"delta":{"reasoning":"think"},"finish_reason":null}]}

data: {"choices":[{"delta":{"reasoning_text":" more"},"finish_reason":null}]}

data: {"choices":[{"delta":{"content":"ans"},"finish_reason":"stop"}]}

data: [DONE]

"#;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4o")).collect().await;
    assert_eq!(
        events,
        vec![
            ModelEvent::ThinkingDelta {
                index: 0,
                delta: "think".into(),
            },
            ModelEvent::ThinkingDelta {
                index: 0,
                delta: " more".into(),
            },
            ModelEvent::TextDelta {
                index: 1,
                delta: "ans".into(),
            },
            ModelEvent::BlockEnd { index: 0 },
            ModelEvent::BlockEnd { index: 1 },
            ModelEvent::Message(Message {
                provenance: None,
                provider: Some("openai".into()),
                model: Some("gpt-4o".into()),
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Thinking {
                        thinking: "think more".into(),
                        signature: Some("reasoning".into()),
                    },
                    ContentBlock::Text { text: "ans".into() },
                ],
                stop_reason: Some(StopReason::EndTurn),
                usage: Some(Usage::default()),
            }),
        ]
    );
}

// Finding 10: Responses max_output_tokens respects the API minimum.

#[test]
fn responses_max_output_tokens_is_clamped_to_api_minimum() {
    let body = build_openai_responses_request(&request(
        vec![Message::user("hi")],
        ModelParams {
            max_tokens: Some(8),
            ..Default::default()
        },
    ))
    .unwrap();
    let value = body["max_output_tokens"].as_u64().unwrap();
    assert!(value >= 16, "max_output_tokens {value} below minimum");

    let body = build_openai_responses_request(&request(
        vec![Message::user("hi")],
        ModelParams {
            max_tokens: Some(100),
            ..Default::default()
        },
    ))
    .unwrap();
    assert_eq!(body["max_output_tokens"], 100);
}

// Finding 11: catalog 304 responses refresh validators.

fn empty_capabilities() -> ModelCapabilities {
    ModelCapabilities {
        context_window: 1024,
        max_output_tokens: 128,
        input_modalities: vec![],
        output_modalities: vec![],
        tool_call: false,
        reasoning: false,
        prompt_caching: false,
        structured_output: Default::default(),
        pricing: None,
        ..Default::default()
    }
}

#[tokio::test]
async fn catalog_304_updates_cache_validators_for_next_refresh() {
    let server = MockServer::start().await;
    let body = serde_json::to_vec(&loom_providers::CatalogDocument {
        models: vec![ModelInfo::new("m1", "test", empty_capabilities())],
    })
    .unwrap();
    Mock::given(method("GET"))
        .and(path("/catalog.json"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("etag", "\"v1\"")
                .insert_header("last-modified", "Wed, 21 Oct 2015 07:28:00 GMT")
                .set_body_raw(body, "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let url = format!("{}/catalog.json", server.uri());
    let client = reqwest::Client::new();
    let mut catalog = ModelCatalog::new();
    let mut cache = CatalogCacheState::default();
    let outcome = catalog
        .refresh_from_url(&url, &client, &mut cache)
        .await
        .unwrap();
    assert!(matches!(outcome, CatalogRefreshOutcome::Updated(_)));

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/catalog.json"))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(
            ResponseTemplate::new(304)
                .insert_header("etag", "\"v2\"")
                .insert_header("last-modified", "Thu, 22 Oct 2015 07:28:00 GMT"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let outcome = catalog
        .refresh_from_url(&url, &client, &mut cache)
        .await
        .unwrap();
    assert_eq!(outcome, CatalogRefreshOutcome::NotModified);
    assert_eq!(cache.etag.as_deref(), Some("\"v2\""));
    assert_eq!(
        cache.last_modified.as_deref(),
        Some("Thu, 22 Oct 2015 07:28:00 GMT")
    );

    server.reset().await;
    Mock::given(method("GET"))
        .and(path("/catalog.json"))
        .respond_with(ResponseTemplate::new(304))
        .expect(1)
        .mount(&server)
        .await;
    let outcome = catalog
        .refresh_from_url(&url, &client, &mut cache)
        .await
        .unwrap();
    assert_eq!(outcome, CatalogRefreshOutcome::NotModified);
    let requests = server.received_requests().await.unwrap();
    let headers = &requests[0].headers;
    assert_eq!(
        headers
            .get("if-none-match")
            .and_then(|value| value.to_str().ok()),
        Some("\"v2\"")
    );
    assert_eq!(
        headers
            .get("if-modified-since")
            .and_then(|value| value.to_str().ok()),
        Some("Thu, 22 Oct 2015 07:28:00 GMT")
    );
    server.verify().await;
}
