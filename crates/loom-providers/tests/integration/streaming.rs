use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest,
    StopReason, Usage,
};
use loom_providers::{AnthropicMessagesProvider, OpenAiChatProvider};
use serde_json::{Value, json};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn anthropic_request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: Some("stream system prompt".into()),
        messages: vec![Message::user("hello")],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

fn openai_request(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: Some("stream system prompt".into()),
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

fn request_json(request: &wiremock::Request) -> Value {
    serde_json::from_slice(&request.body).expect("request body is valid JSON")
}

#[tokio::test]
async fn anthropic_happy_path_streams_events_and_sends_expected_request() {
    let server = MockServer::start().await;
    let sse = r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_1","type":"message","role":"assistant","content":[],"model":"claude-sonnet-4-5","stop_reason":null,"usage":{"input_tokens":10,"output_tokens":1,"cache_read_input_tokens":3,"cache_creation_input_tokens":2}}}

event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Let me "}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"think."}}

event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig123"}}

event: content_block_stop
data: {"type":"content_block_stop","index":0}

event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"text","text":""}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"Hello "}}

event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"text_delta","text":"world"}}

event: content_block_stop
data: {"type":"content_block_stop","index":1}

event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}

event: content_block_delta
data: {"type":"content_block_delta","index":2,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}

event: content_block_stop
data: {"type":"content_block_stop","index":2}

event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},"usage":{"output_tokens":25}}

event: message_stop
data: {"type":"message_stop"}

"#;

    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "test-key"))
        .and(header("anthropic-version", "2023-06-01"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;

    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(anthropic_request("claude-sonnet-4-5"))
        .collect()
        .await;

    let expected = vec![
        ModelEvent::ThinkingDelta {
            index: 0,
            delta: "Let me ".into(),
        },
        ModelEvent::ThinkingDelta {
            index: 0,
            delta: "think.".into(),
        },
        ModelEvent::SignatureDelta {
            index: 0,
            delta: "sig123".into(),
        },
        ModelEvent::BlockEnd { index: 0 },
        ModelEvent::TextDelta {
            index: 1,
            delta: "Hello ".into(),
        },
        ModelEvent::TextDelta {
            index: 1,
            delta: "world".into(),
        },
        ModelEvent::BlockEnd { index: 1 },
        ModelEvent::ToolCallStart {
            index: 2,
            id: "toolu_1".into(),
            name: "read".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 2,
            delta: "{\"path\":".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 2,
            delta: "\"a.txt\"}".into(),
        },
        ModelEvent::BlockEnd { index: 2 },
        ModelEvent::Message(Message {
            provenance: None,
            provider: Some("anthropic".to_string()),
            model: Some("claude-sonnet-4-5".to_string()),
            role: loom_core::Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "Let me think.".into(),
                    signature: Some("sig123".into()),
                },
                ContentBlock::Text {
                    text: "Hello world".into(),
                },
                ContentBlock::ToolCall {
                    id: "toolu_1".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.txt"}),
                    arguments_error: None,
                },
            ],
            stop_reason: Some(StopReason::ToolUse),
            usage: Some(Usage {
                input_tokens: 10,
                output_tokens: 25,
                cache_read_input_tokens: Some(3),
                cache_creation_input_tokens: Some(2),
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
    assert_eq!(body["model"], "claude-sonnet-4-5");
    assert_eq!(body["stream"], true);
    assert_eq!(body["system"], "stream system prompt");
    assert_eq!(body["messages"][0]["content"][0]["text"], "hello");
}

#[tokio::test]
async fn openai_happy_path_streams_events_and_sends_expected_request() {
    let server = MockServer::start().await;
    let sse = r#"data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"role":"assistant","reasoning_content":"Think "},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"reasoning_content":"hard."},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"content":"Hello"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"content":" world"},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"id":"call_a","type":"function","function":{"name":"read","arguments":""}},{"index":1,"id":"call_b","type":"function","function":{"name":"write","arguments":""}}]},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"{\"path\":"}},{"index":1,"function":{"arguments":"{\"path\":"}}]},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a.txt\"}"}},{"index":1,"function":{"arguments":"\"b.txt\"}"}}]},"finish_reason":null}]}

data: {"id":"chatcmpl-1","choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}

data: {"id":"chatcmpl-1","choices":[],"usage":{"prompt_tokens":12,"completion_tokens":34,"prompt_tokens_details":{"cached_tokens":5}}}

data: [DONE]

"#;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;

    let provider =
        OpenAiChatProvider::new("test-key").with_base_url(format!("{}/v1", server.uri()));
    let events: Vec<ModelEvent> = provider.stream(openai_request("gpt-4o")).collect().await;

    let expected = vec![
        ModelEvent::ThinkingDelta {
            index: 0,
            delta: "Think ".into(),
        },
        ModelEvent::ThinkingDelta {
            index: 0,
            delta: "hard.".into(),
        },
        ModelEvent::TextDelta {
            index: 1,
            delta: "Hello".into(),
        },
        ModelEvent::TextDelta {
            index: 1,
            delta: " world".into(),
        },
        ModelEvent::ToolCallStart {
            index: 2,
            id: "call_a".into(),
            name: "read".into(),
        },
        ModelEvent::ToolCallStart {
            index: 3,
            id: "call_b".into(),
            name: "write".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 2,
            delta: "{\"path\":".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 3,
            delta: "{\"path\":".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 2,
            delta: "\"a.txt\"}".into(),
        },
        ModelEvent::ToolCallArgsDelta {
            index: 3,
            delta: "\"b.txt\"}".into(),
        },
        ModelEvent::BlockEnd { index: 0 },
        ModelEvent::BlockEnd { index: 1 },
        ModelEvent::BlockEnd { index: 2 },
        ModelEvent::BlockEnd { index: 3 },
        ModelEvent::Message(Message {
            provenance: None,
            provider: Some("openai".to_string()),
            model: Some("gpt-4o".to_string()),
            role: loom_core::Role::Assistant,
            content: vec![
                ContentBlock::Thinking {
                    thinking: "Think hard.".into(),
                    signature: Some("reasoning_content".into()),
                },
                ContentBlock::Text {
                    text: "Hello world".into(),
                },
                ContentBlock::ToolCall {
                    id: "call_a".into(),
                    name: "read".into(),
                    arguments: json!({"path": "a.txt"}),
                    arguments_error: None,
                },
                ContentBlock::ToolCall {
                    id: "call_b".into(),
                    name: "write".into(),
                    arguments: json!({"path": "b.txt"}),
                    arguments_error: None,
                },
            ],
            stop_reason: Some(StopReason::ToolUse),
            usage: Some(Usage {
                // prompt_tokens (12) includes cached tokens (5); the adapter
                // normalizes to Anthropic-style exclusive input tokens.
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
    assert_eq!(body["model"], "gpt-4o");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": "stream system prompt"})
    );
    assert_eq!(
        body["messages"][1],
        json!({"role": "user", "content": "hello"})
    );
}

#[tokio::test]
async fn pre_cancelled_anthropic_request_yields_no_events() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template("data: {\"type\":\"message_stop\"}\n\n"))
        .mount(&server)
        .await;

    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let request = anthropic_request("claude-sonnet-4-5");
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

#[tokio::test]
async fn pre_cancelled_openai_request_yields_no_events() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(sse_template("data: [DONE]\n\n"))
        .mount(&server)
        .await;

    let provider =
        OpenAiChatProvider::new("test-key").with_base_url(format!("{}/v1", server.uri()));
    let request = openai_request("gpt-4o");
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
