use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest,
    StopReason,
};
use loom_providers::{AnthropicMessagesProvider, OpenAiChatProvider, OpenAiResponsesProvider};
use serde_json::Value;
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

fn assert_truncated_message(events: &[ModelEvent]) {
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, ModelEvent::Error(_))),
        "truncated tool arguments must not become a stream error: {events:?}"
    );
    let message = events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => Some(message),
            _ => None,
        })
        .expect("expected terminal message");
    assert_eq!(
        message.stop_reason,
        Some(StopReason::MaxTokens),
        "{events:?}"
    );
    let tool_call = message
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolCall {
                id,
                name,
                arguments,
                ..
            } => Some((id, name, arguments)),
            _ => None,
        })
        .expect("expected tool call block");
    assert_eq!(tool_call.0, "call_1");
    assert_eq!(tool_call.1, "read");
    assert!(matches!(tool_call.2, Value::Object(_)));
}

#[tokio::test]
async fn openai_chat_truncated_tool_arguments_become_max_tokens_message() {
    let server = MockServer::start().await;
    let body = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(body))
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4o")).collect().await;
    assert_truncated_message(&events);
}

#[tokio::test]
async fn anthropic_truncated_tool_arguments_become_max_tokens_message() {
    let server = MockServer::start().await;
    let body = "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_1\",\"name\":\"read\",\"input\":{}}}\n\nevent: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\nevent: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"max_tokens\"},\"usage\":{\"output_tokens\":5}}\n\nevent: message_stop\ndata: {\"type\":\"message_stop\"}\n\n";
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
    assert_truncated_message(&events);
}

#[tokio::test]
async fn openai_responses_truncated_tool_arguments_become_max_tokens_message() {
    let server = MockServer::start().await;
    let body = "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"read\",\"arguments\":\"\"}}\n\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"fc_1\",\"delta\":\"{\\\"path\\\":\"}\n\ndata: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_1\",\"status\":\"incomplete\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"output\":[{\"id\":\"fc_1\",\"type\":\"function_call\",\"call_id\":\"call_1\",\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\"}],\"usage\":{\"input_tokens\":4,\"output_tokens\":2}}}\n\n";
    Mock::given(method("POST"))
        .and(path("/responses"))
        .respond_with(sse_template(body))
        .mount(&server)
        .await;
    let provider = OpenAiResponsesProvider::from_api_key("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(stream_request("gpt-4.1")).collect().await;
    assert_truncated_message(&events);
}
