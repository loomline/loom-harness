use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ErrorPhase, MediaKind, MediaSource, Message,
    ModelEvent, ModelParams, ModelProvider, ModelRequest, Role, StopReason, ThinkingConfig,
    ToolDefinition, Usage,
};
use loom_providers::{OpenAiResponsesProvider, build_openai_responses_request};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request_with_system(
    system: Option<&str>,
    messages: Vec<Message>,
    tools: Vec<ToolDefinition>,
    params: ModelParams,
) -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
        system: system.map(str::to_string),
        messages,
        tools,
        params,
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn request(messages: Vec<Message>) -> ModelRequest {
    request_with_system(None, messages, vec![], ModelParams::default())
}

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

fn request_json(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).expect("request body is valid JSON")
}

fn stream_request(model: &str) -> ModelRequest {
    let mut req = request_with_system(
        Some("stream system prompt"),
        vec![Message::user("hello")],
        vec![],
        ModelParams::default(),
    );
    req.model = model.into();
    req
}

#[test]
fn responses_request_mapping_full() {
    let messages = vec![
        Message::system("legacy system"),
        Message::user("hello"),
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::User,
            content: vec![
                ContentBlock::text("look"),
                ContentBlock::image("image/png", "YWJj"),
                ContentBlock::media(
                    MediaKind::Image,
                    "image/jpeg",
                    MediaSource::Url {
                        url: "https://example.com/a.jpg".into(),
                    },
                ),
            ],
            stop_reason: None,
            usage: None,
        },
        Message::assistant(vec![
            ContentBlock::thinking("hidden"),
            ContentBlock::text("calling"),
            ContentBlock::tool_call("call_1", "read", json!({"path": "a.txt"})),
        ]),
        Message::assistant(vec![ContentBlock::tool_call(
            "call_2",
            "glob",
            json!({"pattern": "*.rs"}),
        )]),
        Message::tool_results(vec![
            ContentBlock::ToolResult {
                tool_call_id: "call_1".into(),
                tool_name: Some("read".into()),
                content: vec![ContentBlock::text("contents")],
                is_error: false,
                synthetic: false,
                failure: None,
            },
            ContentBlock::ToolResult {
                tool_call_id: "call_2".into(),
                tool_name: Some("glob".into()),
                content: vec![ContentBlock::text("a.rs"), ContentBlock::text("b.rs")],
                is_error: false,
                synthetic: false,
                failure: None,
            },
        ]),
        // Tool message with no ToolResult blocks is skipped.
        Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::Tool,
            content: vec![ContentBlock::text("ignored")],
            stop_reason: None,
            usage: None,
        },
    ];
    let tools = vec![ToolDefinition {
        name: "read".into(),
        description: "Read a file".into(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    }];
    let params = ModelParams {
        max_tokens: Some(512),
        temperature: Some(0.2),
        thinking: Some(ThinkingConfig {
            enabled: true,
            budget_tokens: None,
        }),
        response_schema: None,
        ..Default::default()
    };
    let req = request_with_system(Some("canonical system"), messages, tools, params);
    let body = build_openai_responses_request(&req).unwrap();

    assert_eq!(body["model"], "test-model");
    assert_eq!(body["stream"], true);
    assert_eq!(body["instructions"], "canonical system");
    assert_eq!(body["max_output_tokens"], 512);
    assert_eq!(body["temperature"], 0.2);
    assert_eq!(body["store"], false);
    assert_eq!(
        body["reasoning"],
        json!({"effort": "medium", "summary": "auto"})
    );
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    assert!(body.get("max_tokens").is_none());
    assert!(body.get("messages").is_none());

    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 7);
    assert_eq!(
        input[0],
        json!({"role": "user", "content": [{"type": "input_text", "text": "hello"}]})
    );
    assert_eq!(
        input[1],
        json!({
            "role": "user",
            "content": [
                {"type": "input_text", "text": "look"},
                {"type": "input_image", "image_url": "data:image/png;base64,YWJj"},
                {"type": "input_image", "image_url": "https://example.com/a.jpg"}
            ]
        })
    );
    assert_eq!(
        input[2],
        json!({
            "role": "assistant",
            "content": [{"type": "output_text", "text": "calling"}]
        })
    );
    assert_eq!(
        input[3],
        json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": "read",
            "arguments": "{\"path\":\"a.txt\"}"
        })
    );
    assert_eq!(
        input[4],
        json!({
            "type": "function_call",
            "call_id": "call_2",
            "name": "glob",
            "arguments": "{\"pattern\":\"*.rs\"}"
        })
    );
    assert_eq!(
        input[5],
        json!({
            "type": "function_call_output",
            "call_id": "call_1",
            "output": "contents"
        })
    );
    assert_eq!(
        input[6],
        json!({
            "type": "function_call_output",
            "call_id": "call_2",
            "output": "a.rs\nb.rs"
        })
    );

    let tools = body["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 1);
    assert_eq!(
        tools[0],
        json!({
            "type": "function",
            "name": "read",
            "description": "Read a file",
            "parameters": {
                "type": "object",
                "properties": {"path": {"type": "string"}}
            }
        })
    );
}

#[test]
fn responses_request_optional_params_omitted_and_media_rejected() {
    let body = build_openai_responses_request(&request(vec![Message::user("only text")])).unwrap();
    assert_eq!(
        body["input"],
        json!([{"role": "user", "content": [{"type": "input_text", "text": "only text"}]}])
    );
    for key in [
        "instructions",
        "max_output_tokens",
        "temperature",
        "reasoning",
        "tools",
    ] {
        assert!(body.get(key).is_none(), "unexpected key {key}");
    }

    let cases = [
        ContentBlock::media(
            MediaKind::Audio,
            "audio/mpeg",
            MediaSource::Base64 {
                data: "YWJj".into(),
            },
        ),
        ContentBlock::media(
            MediaKind::File,
            "application/pdf",
            MediaSource::Base64 {
                data: "JVBERg==".into(),
            },
        ),
        ContentBlock::media(
            MediaKind::Image,
            "image/png",
            MediaSource::Artifact(loom_core::ArtifactRef {
                id: "blob_1".into(),
                location: ".loom/blobs/blob_1".into(),
                bytes: 3,
                sha256: None,
            }),
        ),
    ];
    for block in cases {
        let err = build_openai_responses_request(&request(vec![Message {
            provenance: None,
            provider: None,
            model: None,
            role: Role::User,
            content: vec![block],
            stop_reason: None,
            usage: None,
        }]))
        .unwrap_err();
        assert_eq!(err.kind, ErrorKind::UnsupportedMedia, "error: {err:?}");
        assert_eq!(err.phase, Some(ErrorPhase::Setup));
    }
}

#[test]
fn responses_tool_result_with_nested_image_uses_content_parts() {
    let req = request(vec![
        Message::assistant(vec![ContentBlock::tool_call("call_1", "read", json!({}))]),
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_call_id: "call_1".into(),
            tool_name: Some("read".into()),
            content: vec![
                ContentBlock::text("screenshot"),
                ContentBlock::image("image/png", "YWJj"),
            ],
            is_error: false,
            synthetic: false,
            failure: None,
        }]),
    ]);
    let body = build_openai_responses_request(&req).unwrap();
    assert_eq!(
        body["input"][1],
        json!({
            "type": "function_call_output",
            "call_id": "call_1",
            "output": [
                {"type": "input_text", "text": "screenshot"},
                {"type": "input_image", "image_url": "data:image/png;base64,YWJj"}
            ]
        })
    );
}

#[tokio::test]
async fn responses_streams_text_and_maps_usage() {
    let server = MockServer::start().await;
    let sse = r#"event: response.output_item.added
data: {"type":"response.output_item.added","output_index":0,"item":{"id":"msg_1","type":"message","role":"assistant","content":[]}}

event: response.output_text.delta
data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"Hello "}

event: response.output_text.delta
data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"world"}

event: response.output_text.done
data: {"type":"response.output_text.done","output_index":0,"content_index":0,"text":"Hello world"}

event: response.completed
data: {"type":"response.completed","response":{"id":"resp_1","status":"completed","output":[{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"Hello world"}]}],"usage":{"input_tokens":12,"output_tokens":34,"input_tokens_details":{"cached_tokens":5}}}}

"#;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;

    let provider = OpenAiResponsesProvider::from_api_key("test-key")
        .with_base_url(format!("{}/v1/", server.uri()));
    assert_eq!(provider.name(), "openai-responses");
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;

    let expected = vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "Hello ".into(),
        },
        ModelEvent::TextDelta {
            index: 0,
            delta: "world".into(),
        },
        ModelEvent::BlockEnd { index: 0 },
        ModelEvent::Message(Message {
            provenance: None,
            provider: Some("openai-responses".to_string()),
            model: Some("gpt-4.1".to_string()),
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "Hello world".into(),
            }],
            stop_reason: Some(StopReason::EndTurn),
            usage: Some(Usage {
                // input_tokens (12) includes cached tokens (5); normalized to
                // the harness's exclusive input convention.
                input_tokens: 7,
                output_tokens: 34,
                cache_read_input_tokens: Some(5),
                cache_creation_input_tokens: None,
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                budget_units: None,
                reasoning_tokens: None,
            }),
        }),
    ];
    assert_eq!(events, expected);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body = request_json(&requests[0]);
    assert_eq!(body["model"], "gpt-4.1");
    assert_eq!(body["stream"], true);
    assert_eq!(body["instructions"], "stream system prompt");
    assert_eq!(
        body["input"][0],
        json!({"role": "user", "content": [{"type": "input_text", "text": "hello"}]})
    );
}

#[tokio::test]
async fn responses_streams_function_call() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":""}}

data: {"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"path\":"}

data: {"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"\"a.txt\"}"}

data: {"type":"response.function_call_arguments.done","output_index":0,"item_id":"fc_1","arguments":"{\"path\":\"a.txt\"}"}

data: {"type":"response.output_item.done","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"a.txt\"}"}}

data: {"type":"response.completed","response":{"id":"resp_2","status":"completed","output":[{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"a.txt\"}"}],"usage":{"input_tokens":9,"output_tokens":4}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;

    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;

    let expected = vec![
        ModelEvent::ToolCallStart {
            index: 0,
            id: "call_1".into(),
            name: "read".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 0,
            delta: "{\"path\":".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 0,
            delta: "\"a.txt\"}".into(),
        },
        ModelEvent::BlockEnd { index: 0 },
        ModelEvent::Message(Message {
            provenance: None,
            provider: Some("openai-responses".to_string()),
            model: Some("gpt-4.1".to_string()),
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
    ];
    assert_eq!(events, expected);
}

async fn responses_error_for(status: u16, body: Value) -> loom_core::LoomError {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    assert_eq!(
        events.len(),
        1,
        "expected one terminal event, got {events:?}"
    );
    match events.into_iter().next().unwrap() {
        ModelEvent::Error(error) => error,
        other => panic!("expected error event, got {other:?}"),
    }
}

#[tokio::test]
async fn responses_http_errors_are_classified() {
    let err = responses_error_for(
        429,
        json!({
            "error": {
                "message": "Rate limit reached",
                "type": "requests",
                "code": "rate_limit_exceeded"
            }
        }),
    )
    .await;
    assert_eq!(err.kind, ErrorKind::RateLimit, "error: {err:?}");
    assert!(err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(429));
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
    assert_eq!(err.provider_code.as_deref(), Some("rate_limit_exceeded"));
    assert!(
        err.message
            .contains("openai-responses API error (HTTP 429)"),
        "message: {}",
        err.message
    );

    let err = responses_error_for(
        401,
        json!({"error": {"message": "Invalid API key", "type": "invalid_request_error"}}),
    )
    .await;
    assert_eq!(err.kind, ErrorKind::Auth, "error: {err:?}");
    assert!(!err.retryable);
    assert_eq!(loom_providers::http_status_of(&err), Some(401));
    assert_eq!(err.phase, Some(ErrorPhase::Transport));
}

#[tokio::test]
async fn responses_failed_and_error_events_use_structured_classification() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.failed","response":{"status":"failed","error":{"code":"rate_limit_exceeded","message":"Rate limit reached"}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::RateLimit, "error: {err:?}");
            assert!(err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
            assert_eq!(err.provider_code.as_deref(), Some("rate_limit_exceeded"));
            assert!(err.message.contains("openai-responses stream error"));
        }
        other => panic!("expected rate limit error, got {other:?}"),
    }

    let server = MockServer::start().await;
    let sse = r#"data: {"type":"error","code":"context_length_exceeded","message":"maximum context length exceeded"}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::ContextOverflow, "error: {err:?}");
            assert!(!err.retryable);
            assert_eq!(err.phase, Some(ErrorPhase::Stream));
        }
        other => panic!("expected context overflow error, got {other:?}"),
    }
}

#[tokio::test]
async fn responses_rejects_audio_media_before_network() {
    let req = request(vec![Message::new(
        Role::User,
        vec![ContentBlock::media(
            MediaKind::Audio,
            "audio/mpeg",
            MediaSource::Base64 {
                data: "YWJj".into(),
            },
        )],
    )]);
    let provider =
        OpenAiResponsesProvider::from_api_key("test-key").with_base_url("http://127.0.0.1:9");
    let events: Vec<ModelEvent> = provider.stream(req).collect().await;
    match events.as_slice() {
        [ModelEvent::Error(err)] => {
            assert_eq!(err.kind, ErrorKind::UnsupportedMedia, "error: {err:?}");
            assert_eq!(err.phase, Some(ErrorPhase::Setup));
            assert!(!err.retryable);
            assert!(err.message.contains("audio"), "message: {}", err.message);
        }
        other => panic!("expected unsupported media error, got {other:?}"),
    }
}

#[tokio::test]
async fn responses_incomplete_without_output_uses_streamed_state() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"partial"}

data: {"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[],"usage":{"input_tokens":3,"output_tokens":2}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    let expected = vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: "partial".into(),
        },
        ModelEvent::BlockEnd { index: 0 },
        ModelEvent::Message(Message {
            provenance: None,
            provider: Some("openai-responses".to_string()),
            model: Some("gpt-4.1".to_string()),
            role: Role::Assistant,
            content: vec![ContentBlock::Text {
                text: "partial".into(),
            }],
            stop_reason: Some(StopReason::MaxTokens),
            usage: Some(Usage {
                input_tokens: 3,
                output_tokens: 2,
                cache_read_input_tokens: None,
                cache_creation_input_tokens: None,
                cache_creation_5m_input_tokens: None,
                cache_creation_1h_input_tokens: None,
                budget_units: None,
                reasoning_tokens: None,
            }),
        }),
    ];
    assert_eq!(events, expected);
}

fn terminal_usage(events: &[ModelEvent]) -> &Usage {
    events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => message.usage.as_ref(),
            _ => None,
        })
        .expect("terminal message usage")
}

#[tokio::test]
async fn responses_usage_parses_budget_units_and_omits_absent_field() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"hi"}

data: {"type":"response.completed","response":{"status":"completed","output":[{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}],"usage":{"input_tokens":5,"output_tokens":6,"budget_units":9.25}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    assert_eq!(terminal_usage(&events).budget_units, Some(9.25));

    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_text.delta","output_index":0,"content_index":0,"delta":"hi"}

data: {"type":"response.completed","response":{"status":"completed","output":[{"id":"msg_1","type":"message","role":"assistant","content":[{"type":"output_text","text":"hi"}]}],"usage":{"input_tokens":5,"output_tokens":6}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    let usage = terminal_usage(&events);
    assert_eq!(usage.budget_units, None);
    let value = json!(usage);
    assert!(value.get("budget_units").is_none(), "{value}");
}

#[tokio::test]
async fn pre_cancelled_responses_request_yields_no_events() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(""))
        .mount(&server)
        .await;

    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let request = stream_request("gpt-4.1");
    request.attempt.cancel.cancel();
    let events: Vec<ModelEvent> = provider.stream(request).collect().await;
    assert!(events.is_empty());
    assert!(
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .is_empty()
    );
}

#[test]
fn responses_request_maps_response_schema_to_text_format() {
    let schema = json!({
        "type": "object",
        "properties": {"answer": {"type": "integer"}},
        "required": ["answer"]
    });
    let body = build_openai_responses_request(&request_with_system(
        None,
        vec![Message::user("hello")],
        vec![],
        ModelParams {
            response_schema: Some(schema.clone()),
            ..ModelParams::default()
        },
    ))
    .unwrap();
    assert_eq!(
        body["text"],
        json!({
            "format": {
                "type": "json_schema",
                "name": "response",
                "schema": schema
            }
        })
    );
    assert!(body["text"]["format"].get("strict").is_none());
}

#[test]
fn responses_request_without_response_schema_has_no_text_format() {
    let body = build_openai_responses_request(&request(vec![Message::user("hello")])).unwrap();
    assert!(body.get("text").is_none());
}

#[tokio::test]
async fn responses_buffers_tool_args_until_tool_call_start() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{\"path\":"}

data: {"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":""}}

data: {"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"\"a.txt\"}"}

data: {"type":"response.completed","response":{"status":"completed","output":[{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"a.txt\"}"}],"usage":{"input_tokens":4,"output_tokens":2}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;

    let start_pos = events
        .iter()
        .position(|event| matches!(event, ModelEvent::ToolCallStart { index: 0, .. }))
        .expect("ToolCallStart emitted");
    let delta_positions: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(pos, event)| {
            matches!(event, ModelEvent::ToolCallArgsDelta { index: 0, .. }).then_some(pos)
        })
        .collect();
    assert!(
        !delta_positions.is_empty(),
        "args deltas must be forwarded: {events:?}"
    );
    assert!(
        delta_positions.iter().all(|pos| *pos > start_pos),
        "args deltas must follow ToolCallStart: {events:?}"
    );
    let streamed: String = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::ToolCallArgsDelta { index: 0, delta } => Some(delta.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(streamed, "{\"path\":\"a.txt\"}");
    let message = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => Some(message),
            _ => None,
        })
        .expect("terminal message");
    assert!(matches!(
        &message.content[0],
        ContentBlock::ToolCall { arguments, .. } if arguments == &json!({"path": "a.txt"})
    ));
}

#[tokio::test]
async fn responses_canonical_tool_args_override_non_prefix_streamed_args() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.output_item.added","output_index":0,"item":{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":""}}

data: {"type":"response.function_call_arguments.delta","output_index":0,"item_id":"fc_1","delta":"{bad"}

data: {"type":"response.completed","response":{"status":"completed","output":[{"id":"fc_1","type":"function_call","call_id":"call_1","name":"read","arguments":"{\"path\":\"a.txt\"}"}],"usage":{"input_tokens":4,"output_tokens":2}}}

"#;
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ModelEvent::Error(_))),
        "canonical args must not fail validation: {events:?}"
    );
    let message = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => Some(message),
            _ => None,
        })
        .expect("terminal message");
    assert_eq!(message.stop_reason, Some(StopReason::ToolUse));
    assert!(matches!(
        &message.content[0],
        ContentBlock::ToolCall { arguments, .. } if arguments == &json!({"path": "a.txt"})
    ));
}

#[test]
fn responses_request_replays_reasoning_items_and_requests_encrypted_content() {
    let reasoning = json!({
        "id": "rs_1",
        "type": "reasoning",
        "summary": [{"type": "summary_text", "text": "step one"}],
        "encrypted_content": "opaque"
    });
    let message = Message::assistant(vec![
        ContentBlock::Thinking {
            thinking: "step one".into(),
            signature: Some(reasoning.to_string()),
        },
        ContentBlock::text("calling"),
        ContentBlock::tool_call("call_1", "read", json!({"path": "a.txt"})),
    ]);
    let params = ModelParams {
        thinking: Some(ThinkingConfig {
            enabled: true,
            budget_tokens: None,
        }),
        ..Default::default()
    };
    let req = request_with_system(None, vec![message], vec![], params);
    let body = build_openai_responses_request(&req).unwrap();
    assert_eq!(body["store"], false);
    assert_eq!(
        body["reasoning"],
        json!({"effort": "medium", "summary": "auto"})
    );
    assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 3);
    assert_eq!(input[0], reasoning);
    assert_eq!(
        input[1],
        json!({"role": "assistant", "content": [{"type": "output_text", "text": "calling"}]})
    );
    assert_eq!(
        input[2],
        json!({
            "type": "function_call",
            "call_id": "call_1",
            "name": "read",
            "arguments": "{\"path\":\"a.txt\"}"
        })
    );
}

#[test]
fn responses_request_skips_invalid_or_missing_reasoning_signatures() {
    let message = Message::assistant(vec![
        ContentBlock::Thinking {
            thinking: "no signature".into(),
            signature: None,
        },
        ContentBlock::Thinking {
            thinking: "garbage".into(),
            signature: Some("not-json".into()),
        },
        ContentBlock::Thinking {
            thinking: "wrong type".into(),
            signature: Some(json!({"id": "x", "type": "message"}).to_string()),
        },
        ContentBlock::text("answer"),
    ]);
    let body = build_openai_responses_request(&request(vec![message])).unwrap();
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 1, "{input:?}");
    assert_eq!(
        input[0],
        json!({"role": "assistant", "content": [{"type": "output_text", "text": "answer"}]})
    );
}
