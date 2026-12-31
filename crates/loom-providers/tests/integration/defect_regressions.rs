use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use loom_core::middleware::BoxFuture;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ErrorPhase, Message, MiddlewareRegistry,
    ModelEvent, ModelParams, ModelProvider, ModelRequest, ModelStream, RetryConfig,
    RetryMiddleware, Role, StopReason, ToolDefinition,
};
use loom_providers::{
    AnthropicMessagesProvider, OpenAiChatProvider, OpenAiResponsesProvider,
    build_anthropic_messages_request, build_anthropic_messages_request_with_cache,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request(model: &str, messages: Vec<Message>) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: None,
        messages,
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

async fn stream_anthropic(server: &MockServer, sse: &str) -> Vec<ModelEvent> {
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(sse))
        .mount(server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    provider
        .stream(request("claude-sonnet-4-5", vec![Message::user("hello")]))
        .collect()
        .await
}

async fn stream_openai(server: &MockServer, sse: &str) -> Vec<ModelEvent> {
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(sse))
        .mount(server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    provider
        .stream(request("gpt-4o", vec![Message::user("hello")]))
        .collect()
        .await
}

async fn stream_responses(server: &MockServer, sse: &str) -> Vec<ModelEvent> {
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    provider
        .stream(request("gpt-4.1", vec![Message::user("hello")]))
        .collect()
        .await
}

fn message_of(events: &[ModelEvent]) -> Option<&Message> {
    events.iter().find_map(|event| match event {
        ModelEvent::Message(message) => Some(message),
        _ => None,
    })
}

fn only_error(events: Vec<ModelEvent>) -> loom_core::LoomError {
    match events.as_slice() {
        [ModelEvent::Error(error)] => error.clone(),
        other => panic!("expected single terminal error event, got {other:?}"),
    }
}

fn error_of_events(events: &[ModelEvent]) -> &loom_core::LoomError {
    assert!(
        message_of(events).is_none(),
        "successful message must not be emitted: {events:?}"
    );
    events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Error(error) => Some(error),
            _ => None,
        })
        .unwrap_or_else(|| panic!("expected terminal error event, got {events:?}"))
}

// --- Finding 2: stop/finish reasons ----------------------------------------

#[tokio::test]
async fn anthropic_refusal_sensitive_and_unknown_stop_reasons_are_terminal_errors() {
    for (reason, expected_kind) in [
        ("refusal", ErrorKind::ContentFiltered),
        ("sensitive", ErrorKind::ContentFiltered),
        ("future_stop_reason", ErrorKind::Upstream),
    ] {
        let server = MockServer::start().await;
        let sse = format!(
            "data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{reason}\"}},\"usage\":{{\"output_tokens\":1}}}}\n\ndata: {{\"type\":\"message_stop\"}}\n\n"
        );
        let events = stream_anthropic(&server, &sse).await;
        let error = error_of_events(&events);
        assert_eq!(error.kind, expected_kind, "reason {reason}: {error:?}");
        assert!(!error.retryable, "reason {reason}: {error:?}");
        assert_eq!(error.phase, Some(ErrorPhase::Stream));
        assert!(
            error.message.contains(reason),
            "reason {reason}: {}",
            error.message
        );
    }
}

#[tokio::test]
async fn openai_content_filter_network_error_and_unknown_finish_reasons_are_terminal_errors() {
    for (reason, expected_kind) in [
        ("content_filter", ErrorKind::ContentFiltered),
        ("network_error", ErrorKind::Upstream),
        ("future_finish_reason", ErrorKind::Upstream),
    ] {
        let server = MockServer::start().await;
        let sse = format!(
            "data: {{\"choices\":[{{\"delta\":{{\"content\":\"partial\"}},\"finish_reason\":\"{reason}\"}}]}}\n\ndata: [DONE]\n\n"
        );
        let events = stream_openai(&server, &sse).await;
        let error = error_of_events(&events);
        assert_eq!(error.kind, expected_kind, "reason {reason}: {error:?}");
        assert!(!error.retryable, "reason {reason}: {error:?}");
        assert_eq!(error.phase, Some(ErrorPhase::Stream));
        assert!(
            error.message.contains(reason),
            "reason {reason}: {}",
            error.message
        );
    }
}

#[tokio::test]
async fn responses_incomplete_without_reason_and_failed_or_cancelled_status_are_errors() {
    let server = MockServer::start().await;
    let sse = "data: {\"type\":\"response.incomplete\",\"response\":{\"status\":\"incomplete\",\"output\":[],\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n";
    let error = only_error(stream_responses(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::Upstream);
    assert!(!error.retryable);
    assert_eq!(error.phase, Some(ErrorPhase::Stream));
    assert!(
        error.message.contains("incomplete"),
        "message: {}",
        error.message
    );

    for (status, needle) in [("failed", "failed"), ("cancelled", "cancelled")] {
        let server = MockServer::start().await;
        let sse = format!(
            "data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"{status}\",\"output\":[],\"usage\":{{\"input_tokens\":1,\"output_tokens\":1}}}}}}\n\n"
        );
        let error = only_error(stream_responses(&server, &sse).await);
        assert_eq!(
            error.kind,
            ErrorKind::Upstream,
            "status {status}: {error:?}"
        );
        assert!(!error.retryable, "status {status}: {error:?}");
        assert_eq!(error.phase, Some(ErrorPhase::Stream));
        assert!(
            error.message.to_lowercase().contains(needle),
            "status {status}: {}",
            error.message
        );
    }
}

// --- Finding 3: structured stream error classification ----------------------

#[tokio::test]
async fn anthropic_stream_invalid_request_error_is_non_retryable_invalid_request() {
    let server = MockServer::start().await;
    let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"messages: bad request field\"}}\n\n";
    let error = only_error(stream_anthropic(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "error: {error:?}");
    assert!(!error.retryable);
    assert_eq!(error.phase, Some(ErrorPhase::Stream));
    assert_eq!(
        error.provider_code.as_deref(),
        Some("invalid_request_error")
    );
}

#[tokio::test]
async fn stream_error_structured_status_and_type_map_like_http_classification() {
    // Explicit status in the streamed error object.
    let server = MockServer::start().await;
    let sse = "data: {\"error\":{\"status\":401,\"type\":\"invalid_request_error\",\"message\":\"bad key\"}}\n\n";
    let error = only_error(stream_openai(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::Auth, "error: {error:?}");
    assert!(!error.retryable);
    assert_eq!(error.phase, Some(ErrorPhase::Stream));
    assert_eq!(loom_providers::http_status_of(&error), Some(401));

    // Structured error code that does not contain the literal "rate_limit"
    // wording but identifies an auth failure.
    let server = MockServer::start().await;
    let sse = "data: {\"error\":{\"code\":\"invalid_api_key\",\"type\":\"authentication_error\",\"message\":\"Incorrect API key provided\"}}\n\n";
    let error = only_error(stream_openai(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::Auth, "error: {error:?}");
    assert!(!error.retryable);
    assert_eq!(error.provider_code.as_deref(), Some("invalid_api_key"));

    // Structured rate limit code without HTTP status remains retryable.
    let server = MockServer::start().await;
    let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\"message\":\"slow down\"}}\n\n";
    let error = only_error(stream_anthropic(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::RateLimit, "error: {error:?}");
    assert!(error.retryable);
    assert_eq!(error.phase, Some(ErrorPhase::Stream));

    // Context overflow heuristics still win over invalid_request_error.
    let server = MockServer::start().await;
    let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"prompt is too long: 250000 tokens > 200000 maximum\"}}\n\n";
    let error = only_error(stream_anthropic(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::ContextOverflow, "error: {error:?}");
    assert!(!error.retryable);
}

#[tokio::test]
async fn retry_middleware_does_not_retry_streamed_invalid_request_error() {
    let server = MockServer::start().await;
    let sse = "event: error\ndata: {\"type\":\"error\",\"error\":{\"type\":\"invalid_request_error\",\"message\":\"bad request\"}}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = Arc::new(AnthropicMessagesProvider::new("test-key").with_base_url(server.uri()));
    let terminal_provider = provider.clone();
    let terminal = move |req: ModelRequest| -> BoxFuture<'static, ModelStream> {
        let provider = terminal_provider.clone();
        Box::pin(async move { provider.stream(req) })
    };
    let registry = MiddlewareRegistry::new().with(Arc::new(RetryMiddleware::new(
        RetryConfig::new(3, Duration::from_millis(1), Duration::from_millis(10)).with_jitter(false),
    )));
    let stream = registry
        .run_model_call(
            request("claude-sonnet-4-5", vec![Message::user("hello")]),
            terminal,
        )
        .await;
    let events: Vec<ModelEvent> = stream.collect().await;
    let error = error_of_events(&events);
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "error: {error:?}");
    assert!(!error.retryable);
    assert_eq!(
        server.received_requests().await.unwrap().len(),
        1,
        "non-retryable stream error must not be retried: {events:?}"
    );
}

// --- Finding 4: Anthropic empty text filtering and tool result merging -------

#[test]
fn anthropic_filters_empty_text_and_omits_empty_tool_result_text() {
    let req = request(
        "claude-sonnet-4-5",
        vec![
            Message::user("   "),
            Message::assistant(vec![
                ContentBlock::text(""),
                ContentBlock::text(" \n\t "),
                ContentBlock::text("visible"),
            ]),
            Message::assistant(vec![ContentBlock::text("   ")]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_call_id: "call_1".into(),
                tool_name: Some("read".into()),
                content: vec![ContentBlock::text(""), ContentBlock::text("  ")],
                is_error: false,
                synthetic: false,
                failure: None,
            }]),
        ],
    );
    let body = build_anthropic_messages_request(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "{messages:?}");
    assert_eq!(
        messages[0]["content"],
        json!([{"type": "text", "text": "visible"}])
    );
    assert_eq!(messages[1]["role"], "user");
    let content = messages[1]["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    assert_eq!(content[0]["type"], "tool_result");
    assert_eq!(content[0]["content"], json!([]));
    assert!(
        !serde_json::to_string(&body)
            .unwrap()
            .contains("\"text\":\"\""),
        "empty text blocks must not be emitted: {body}"
    );
}

#[test]
fn anthropic_merges_consecutive_tool_messages_with_media_after_all_results() {
    let req = request(
        "claude-sonnet-4-5",
        vec![
            Message::assistant(vec![
                ContentBlock::tool_call("call_1", "read", json!({})),
                ContentBlock::tool_call("call_2", "read", json!({})),
            ]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_call_id: "call_1".into(),
                tool_name: Some("read".into()),
                content: vec![
                    ContentBlock::text("failed"),
                    ContentBlock::image("image/png", "YWJj"),
                ],
                is_error: true,
                synthetic: false,
                failure: None,
            }]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_call_id: "call_2".into(),
                tool_name: Some("read".into()),
                content: vec![ContentBlock::text("ok")],
                is_error: false,
                synthetic: false,
                failure: None,
            }]),
        ],
    );
    let body = build_anthropic_messages_request(&req).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 2, "{messages:?}");
    let content = messages[1]["content"].as_array().unwrap();
    assert_eq!(content.len(), 4, "{content:?}");
    assert_eq!(content[0]["type"], "tool_result");
    assert_eq!(content[0]["tool_use_id"], "call_1");
    assert_eq!(
        content[0]["content"],
        json!([
            {"type": "text", "text": "failed"},
            {"type": "text", "text": "(image attached after the tool results)"}
        ])
    );
    assert_eq!(content[1]["type"], "tool_result");
    assert_eq!(content[1]["tool_use_id"], "call_2");
    assert_eq!(
        content[1]["content"],
        json!([{"type": "text", "text": "ok"}])
    );
    assert_eq!(content[2]["type"], "text");
    assert!(
        content[2]["text"]
            .as_str()
            .unwrap()
            .contains("attached here")
    );
    assert_eq!(content[3]["type"], "image");
    assert_eq!(content[3]["source"]["data"], "YWJj");
}

// --- Finding 5: Anthropic cache_control restrictions and tool breakpoint -----

fn cache_breakpoint_count(value: &Value) -> usize {
    serde_json::to_string(value)
        .unwrap()
        .matches("\"cache_control\"")
        .count()
}

#[test]
fn anthropic_prompt_cache_breaks_on_last_allowed_user_block_and_last_tool() {
    let tools = vec![
        ToolDefinition {
            name: "read".into(),
            description: "Read".into(),
            parameters: json!({"type": "object"}),
        },
        ToolDefinition {
            name: "write".into(),
            description: "Write".into(),
            parameters: json!({"type": "object"}),
        },
    ];
    let mut req = request(
        "claude-sonnet-4-5",
        vec![
            Message::new(
                Role::User,
                vec![
                    ContentBlock::text("first"),
                    ContentBlock::image("image/png", "YWJj"),
                ],
            ),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "thought".into(),
                    signature: Some("sig".into()),
                },
                ContentBlock::text("reply"),
                ContentBlock::tool_call("call_1", "read", json!({})),
            ]),
        ],
    );
    req.tools = tools;
    let body = build_anthropic_messages_request_with_cache(&req, true).unwrap();
    let messages = body["messages"].as_array().unwrap();
    // The trailing assistant message has no cacheable user/system blocks, so
    // the breakpoint walks back to the last allowed block of the user message
    // (the image, not the assistant thinking/text blocks).
    assert_eq!(
        messages[0]["content"][1],
        json!({
            "type": "image",
            "source": {"type": "base64", "media_type": "image/png", "data": "YWJj"},
            "cache_control": {"type": "ephemeral"}
        })
    );
    assert!(messages[1]["content"][0].get("cache_control").is_none());
    assert!(messages[1]["content"][1].get("cache_control").is_none());
    let mapped_tools = body["tools"].as_array().unwrap();
    assert!(mapped_tools[0].get("cache_control").is_none());
    assert_eq!(
        mapped_tools[1]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(cache_breakpoint_count(&body), 2);
}

#[test]
fn anthropic_prompt_cache_tool_result_block_is_allowed() {
    let req = request(
        "claude-sonnet-4-5",
        vec![
            Message::assistant(vec![ContentBlock::tool_call("call_1", "read", json!({}))]),
            Message::tool_results(vec![ContentBlock::ToolResult {
                tool_call_id: "call_1".into(),
                tool_name: Some("read".into()),
                content: vec![ContentBlock::text("contents")],
                is_error: false,
                synthetic: false,
                failure: None,
            }]),
        ],
    );
    let body = build_anthropic_messages_request_with_cache(&req, true).unwrap();
    let messages = body["messages"].as_array().unwrap();
    assert_eq!(
        messages[1]["content"][0]["cache_control"],
        json!({"type": "ephemeral"})
    );
    assert_eq!(cache_breakpoint_count(&body), 1);
}

// --- Finding 6: OpenAI tool-call metadata correlation -----------------------

#[tokio::test]
async fn openai_tool_call_arguments_before_id_and_name_flush_after_start() {
    let server = MockServer::start().await;
    let sse = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"\"a.txt\"}"}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
    let events = stream_openai(&server, sse).await;
    let start_position = events
        .iter()
        .position(|event| {
            matches!(
                event,
                ModelEvent::ToolCallStart { index: 0, id, name }
                    if id == "call_1" && name == "read"
            )
        })
        .unwrap_or_else(|| panic!("missing ToolCallStart with metadata: {events:?}"));
    for event in &events[..start_position] {
        assert!(
            !matches!(
                event,
                ModelEvent::ToolCallStart { .. } | ModelEvent::ToolCallArgsDelta { .. }
            ),
            "tool events must wait for metadata: {events:?}"
        );
    }
    let tool_events: Vec<&ModelEvent> = events
        .iter()
        .filter(|event| {
            matches!(
                event,
                ModelEvent::ToolCallStart { .. }
                    | ModelEvent::ToolCallArgsDelta { .. }
                    | ModelEvent::BlockEnd { .. }
            )
        })
        .collect();
    assert_eq!(
        tool_events,
        vec![
            &ModelEvent::ToolCallStart {
                index: 0,
                id: "call_1".into(),
                name: "read".into(),
            },
            &ModelEvent::ToolCallArgsDelta {
                index: 0,
                delta: "{\"path\":".into(),
            },
            &ModelEvent::ToolCallArgsDelta {
                index: 0,
                delta: "\"a.txt\"}".into(),
            },
            &ModelEvent::BlockEnd { index: 0 },
        ]
    );
    let message = message_of(&events).unwrap_or_else(|| panic!("missing message: {events:?}"));
    assert_eq!(
        message.content,
        vec![ContentBlock::ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: json!({"path": "a.txt"}),
            arguments_error: None,
        }]
    );
}

#[tokio::test]
async fn openai_parallel_tool_calls_with_omitted_and_duplicate_indices_stay_separate() {
    let server = MockServer::start().await;
    let sse = r#"data: {"choices":[{"delta":{"tool_calls":[{"id":"call_a","function":{"name":"read","arguments":""}},{"id":"call_b","function":{"name":"write","arguments":""}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{"tool_calls":[{"function":{"arguments":"{\"a\":1}"}},{"function":{"arguments":"{\"b\":2}"}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
    let events = stream_openai(&server, sse).await;
    let starts: Vec<(usize, &str, &str)> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::ToolCallStart { index, id, name } => {
                Some((*index, id.as_str(), name.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(starts, vec![(0, "call_a", "read"), (1, "call_b", "write")]);
    let message = message_of(&events).unwrap_or_else(|| panic!("missing message: {events:?}"));
    assert_eq!(
        message.content,
        vec![
            ContentBlock::ToolCall {
                id: "call_a".into(),
                name: "read".into(),
                arguments: json!({"a": 1}),
                arguments_error: None,
            },
            ContentBlock::ToolCall {
                id: "call_b".into(),
                name: "write".into(),
                arguments: json!({"b": 2}),
                arguments_error: None,
            },
        ]
    );

    let server = MockServer::start().await;
    let sse = r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_x","function":{"name":"read","arguments":""}},{"index":0,"id":"call_y","function":{"name":"write","arguments":""}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"x\":1}"}},{"index":0,"function":{"arguments":"{\"y\":2}"}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
    let events = stream_openai(&server, sse).await;
    let starts: Vec<(usize, &str, &str)> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::ToolCallStart { index, id, name } => {
                Some((*index, id.as_str(), name.as_str()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(starts, vec![(0, "call_x", "read"), (1, "call_y", "write")]);
    let message = message_of(&events).unwrap_or_else(|| panic!("missing message: {events:?}"));
    assert_eq!(
        message.content,
        vec![
            ContentBlock::ToolCall {
                id: "call_x".into(),
                name: "read".into(),
                arguments: json!({"x": 1}),
                arguments_error: None,
            },
            ContentBlock::ToolCall {
                id: "call_y".into(),
                name: "write".into(),
                arguments: json!({"y": 2}),
                arguments_error: None,
            },
        ]
    );
}

// --- Finding 7: BlockEnd parity across OpenAI adapters ----------------------

fn assert_block_end_parity(events: &[ModelEvent], expected_blocks: usize) {
    let blocks: Vec<usize> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::BlockEnd { index } => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(
        blocks,
        (0..expected_blocks).collect::<Vec<_>>(),
        "block end indices must match final content order: {events:?}"
    );
    let message_position = events
        .iter()
        .position(|event| matches!(event, ModelEvent::Message(_)))
        .expect("message");
    let last_end_position = events
        .iter()
        .rposition(|event| matches!(event, ModelEvent::BlockEnd { .. }))
        .unwrap();
    assert!(last_end_position < message_position);
}

#[tokio::test]
async fn openai_and_responses_emit_block_end_for_streamed_blocks() {
    let server = MockServer::start().await;
    let sse = r#"data: {"choices":[{"delta":{"reasoning_content":"think"},"finish_reason":null}]}

data: {"choices":[{"delta":{"content":"hi"},"finish_reason":null}]}

data: {"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","function":{"name":"read","arguments":"{}"}}]},"finish_reason":null}]}

data: {"choices":[{"delta":{},"finish_reason":"tool_calls"}]}

data: [DONE]

"#;
    let events = stream_openai(&server, sse).await;
    assert_block_end_parity(&events, 3);
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::TextDelta { index, .. } => Some(("text", *index)),
                ModelEvent::ThinkingDelta { index, .. } => Some(("thinking", *index)),
                ModelEvent::ToolCallStart { index, .. } => Some(("tool", *index)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![("thinking", 0), ("text", 1), ("tool", 2)]
    );

    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"think"}

data: {"type":"response.output_text.delta","output_index":1,"content_index":0,"delta":"hi"}

data: {"type":"response.output_item.added","output_index":2,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":""}}

data: {"type":"response.function_call_arguments.delta","output_index":2,"item_id":"fc_1","delta":"{}"}

data: {"type":"response.completed","response":{"status":"completed","output":[{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"think"}]},{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]},{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":"{}"}],"usage":{"input_tokens":1,"output_tokens":1}}}

"#;
    let events = stream_responses(&server, sse).await;
    assert_block_end_parity(&events, 3);
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                ModelEvent::TextDelta { index, .. } => Some(("text", *index)),
                ModelEvent::ThinkingDelta { index, .. } => Some(("thinking", *index)),
                ModelEvent::ToolCallStart { index, .. } => Some(("tool", *index)),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![("thinking", 0), ("text", 1), ("tool", 2)]
    );
}

// --- Finding 8: Responses reasoning/message part canonicalization ------------

#[tokio::test]
async fn responses_reasoning_summary_parts_have_single_inner_separator_and_no_trailing() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"first"}

data: {"type":"response.reasoning_summary_part.done","output_index":0,"summary_index":0}

data: {"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":1,"delta":"second"}

data: {"type":"response.reasoning_summary_part.done","output_index":0,"summary_index":1}

data: {"type":"response.output_item.done","output_index":0,"item":{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"first"},{"type":"summary_text","text":"second"}]}}

data: {"type":"response.completed","response":{"status":"completed","output":[{"id":"rs_1","type":"reasoning","summary":[{"type":"summary_text","text":"first"},{"type":"summary_text","text":"second"}]}],"usage":{"input_tokens":1,"output_tokens":1}}}

"#;
    let events = stream_responses(&server, sse).await;
    let thinking_deltas: String = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::ThinkingDelta { index: 0, delta } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(thinking_deltas, "first\n\nsecond", "events: {events:?}");
    let message = message_of(&events).unwrap_or_else(|| panic!("missing message: {events:?}"));
    assert_eq!(
        message.content,
        vec![ContentBlock::Thinking {
            thinking: "first\n\nsecond".into(),
            signature: Some(
                serde_json::json!({
                    "id": "rs_1",
                    "type": "reasoning",
                    "summary": [
                        {"type": "summary_text", "text": "first"},
                        {"type": "summary_text", "text": "second"}
                    ]
                })
                .to_string()
            ),
        }]
    );
    assert!(
        !thinking_deltas.ends_with("\n\n"),
        "trailing separator: {thinking_deltas:?}"
    );
}

#[tokio::test]
async fn responses_multipart_message_done_uses_canonical_text_and_overwrites_interim() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"Hel"}

data: {"type":"response.output_text.delta","output_index":0,"content_index":1,"delta":"wor"}

data: {"type":"response.output_text.done","output_index":0,"content_index":0,"text":"Hello"}

data: {"type":"response.output_text.done","output_index":0,"content_index":1,"text":"world"}

data: {"type":"response.output_item.done","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello"},{"type":"output_text","text":"world"}]}}

data: {"type":"response.completed","response":{"status":"completed","output":[{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello"},{"type":"output_text","text":"world"}]}],"usage":{"input_tokens":1,"output_tokens":1}}}

"#;
    let events = stream_responses(&server, sse).await;
    let text_deltas: String = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::TextDelta { index: 0, delta } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert!(text_deltas.contains("Hel"), "events: {events:?}");
    assert!(text_deltas.contains("\nwor"), "events: {events:?}");
    let message = message_of(&events).unwrap_or_else(|| panic!("missing message: {events:?}"));
    assert_eq!(
        message.content,
        vec![ContentBlock::Text {
            text: "Hello\nworld".into(),
        }]
    );

    // A canonical done event that does not extend the interim text is still
    // authoritative for the final content.
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"draft"}

data: {"type":"response.output_text.done","output_index":0,"content_index":0,"text":"final"}

data: {"type":"response.completed","response":{"status":"completed","output":[{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"final"}]}],"usage":{"input_tokens":1,"output_tokens":1}}}

"#;
    let events = stream_responses(&server, sse).await;
    let message = message_of(&events).unwrap_or_else(|| panic!("missing message: {events:?}"));
    assert_eq!(
        message.content,
        vec![ContentBlock::Text {
            text: "final".into(),
        }]
    );
}

#[tokio::test]
async fn responses_status_failed_with_structured_error_classifies_it() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.completed","response":{"status":"failed","error":{"code":"invalid_request_error","message":"bad request"},"output":[],"usage":{"input_tokens":1,"output_tokens":0}}}

"#;
    let error = only_error(stream_responses(&server, sse).await);
    assert_eq!(error.kind, ErrorKind::InvalidRequest, "error: {error:?}");
    assert!(!error.retryable);
    assert_eq!(error.phase, Some(ErrorPhase::Stream));
}

#[tokio::test]
async fn anthropic_stop_sequence_and_pause_turn_remain_successful() {
    for (reason, expected) in [
        ("stop_sequence", StopReason::StopSequence),
        ("pause_turn", StopReason::EndTurn),
        ("end_turn", StopReason::EndTurn),
    ] {
        let server = MockServer::start().await;
        let sse = format!(
            "data: {{\"type\":\"message_delta\",\"delta\":{{\"stop_reason\":\"{reason}\"}},\"usage\":{{\"output_tokens\":1}}}}\n\ndata: {{\"type\":\"message_stop\"}}\n\n"
        );
        let events = stream_anthropic(&server, &sse).await;
        let message = message_of(&events).unwrap_or_else(|| panic!("reason {reason}: {events:?}"));
        assert_eq!(message.stop_reason, Some(expected), "reason {reason}");
    }
}
