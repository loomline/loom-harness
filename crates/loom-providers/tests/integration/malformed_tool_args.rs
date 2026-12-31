use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest,
    StopReason,
};
use loom_providers::{
    AnthropicMessagesProvider, OpenAiChatProvider, OpenAiResponsesProvider,
    build_anthropic_messages_request, build_openai_chat_request, build_openai_responses_request,
};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

fn assert_malformed_tool_call_message(events: &[ModelEvent]) {
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ModelEvent::Error(_))),
        "malformed tool arguments must not become a stream error: {events:?}"
    );
    let message = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => Some(message),
            _ => None,
        })
        .expect("expected terminal message");
    assert_eq!(message.stop_reason, Some(StopReason::ToolUse), "{events:?}");
    match message.content.as_slice() {
        [
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                arguments_error: Some(err),
            },
        ] => {
            assert_eq!(id, "call_1");
            assert_eq!(name, "read");
            assert_eq!(arguments, &json!({}));
            assert!(err.contains("invalid tool arguments JSON"), "{err}");
            assert!(err.contains("{bad"), "{err}");
        }
        other => panic!("expected malformed ToolCall block, got {other:?}"),
    }
}

#[tokio::test]
async fn anthropic_malformed_tool_arguments_become_structured_error_block() {
    let server = MockServer::start().await;
    let body = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_1\",\"name\":\"read\",\"input\":{}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{bad\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(body))
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider
        .stream(stream_request("claude-sonnet-4-5"))
        .collect()
        .await;
    assert_malformed_tool_call_message(&events);
}

#[tokio::test]
async fn openai_chat_malformed_tool_arguments_become_structured_error_block() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{bad\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(body))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4o")).collect().await;
    assert_malformed_tool_call_message(&events);
}

#[tokio::test]
async fn openai_responses_malformed_tool_arguments_become_structured_error_block() {
    let server = MockServer::start().await;
    let body = "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"read\",\"arguments\":\"\"}}\n\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_1\",\"delta\":\"{bad\"}\n\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_1\",\"status\":\"completed\",\"output\":[{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"read\",\"arguments\":\"{bad\"}],\"usage\":{\"input_tokens\":4,\"output_tokens\":2}}}\n\n";
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(body))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    assert_malformed_tool_call_message(&events);
}

#[test]
fn outbound_providers_coerce_non_object_tool_args_and_skip_empty_signatures_and_ids() {
    let request = ModelRequest {
        model: "claude-sonnet-4-5".into(),
        system: None,
        messages: vec![
            Message::user("hi"),
            Message::assistant(vec![
                ContentBlock::Thinking {
                    thinking: "empty sig".into(),
                    signature: Some("   ".into()),
                },
                ContentBlock::Thinking {
                    thinking: "[Reasoning redacted]".into(),
                    signature: Some("".into()),
                },
                ContentBlock::Thinking {
                    thinking: "valid".into(),
                    signature: Some("sig_ok".into()),
                },
                ContentBlock::tool_call("", "read", json!({"path": "a"})),
                ContentBlock::tool_call("c_empty_name", " ", json!({"path": "a"})),
                ContentBlock::tool_call("c_legacy", "read", json!("raw-string-not-object")),
            ]),
        ],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };

    let anthropic = build_anthropic_messages_request(&request).unwrap();
    let content = anthropic["messages"][1]["content"].as_array().unwrap();
    assert_eq!(
        content.len(),
        2,
        "expected only valid thinking + tool_use: {content:?}"
    );
    assert_eq!(content[0]["type"], "thinking");
    assert_eq!(content[0]["signature"], "sig_ok");
    assert_eq!(content[1]["type"], "tool_use");
    assert_eq!(content[1]["id"], "c_legacy");
    assert_eq!(content[1]["input"], json!({}));

    let openai = build_openai_chat_request(&request).unwrap();
    let tool_calls = openai["messages"][1]["tool_calls"].as_array().unwrap();
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0]["id"], "c_legacy");
    assert_eq!(tool_calls[0]["function"]["arguments"], "{}");

    let responses = build_openai_responses_request(&request).unwrap();
    let input = responses["input"].as_array().unwrap();
    let fn_calls: Vec<_> = input
        .iter()
        .filter(|item| item["type"] == "function_call")
        .collect();
    assert_eq!(fn_calls.len(), 1);
    assert_eq!(fn_calls[0]["call_id"], "c_legacy");
    assert_eq!(fn_calls[0]["arguments"], "{}");
}
