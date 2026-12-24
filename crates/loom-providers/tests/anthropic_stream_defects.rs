use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest,
};
use loom_providers::AnthropicMessagesProvider;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

async fn stream_anthropic(sse: &str) -> Vec<ModelEvent> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::new("test-key").with_base_url(server.uri());
    provider
        .stream(request("claude-sonnet-4-5"))
        .collect()
        .await
}

fn message_of(events: &[ModelEvent]) -> &Message {
    events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => Some(message),
            _ => None,
        })
        .expect("terminal message")
}

#[tokio::test]
async fn tool_use_start_input_survives_without_json_deltas() {
    let sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_1\",\"name\":\"read\",\"input\":{\"path\":\"a\"}}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":5}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let events = stream_anthropic(sse).await;
    let message = message_of(&events);
    match &message.content[0] {
        ContentBlock::ToolCall {
            id,
            name,
            arguments,
            ..
        } => {
            assert_eq!(id, "call_1");
            assert_eq!(name, "read");
            assert_eq!(arguments, &serde_json::json!({"path": "a"}));
        }
        other => panic!("expected tool call, got {other:?}"),
    }
}

#[tokio::test]
async fn skipped_block_types_do_not_shift_stream_indices() {
    let sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srv\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let events = stream_anthropic(sse).await;
    let message = message_of(&events);
    assert_eq!(message.content, vec![ContentBlock::text("hi")]);
    let block_ends: Vec<usize> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::BlockEnd { index } => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(block_ends, vec![0], "block_end indices must match content");
    let delta_indices: Vec<usize> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::TextDelta { index, .. } => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(delta_indices, vec![0]);
}

#[tokio::test]
async fn deltas_and_ends_for_unopened_indices_are_ignored() {
    let sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":5,\"delta\":{\"type\":\"text_delta\",\"text\":\"ghost\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":5}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"real\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let events = stream_anthropic(sse).await;
    let message = message_of(&events);
    assert_eq!(message.content, vec![ContentBlock::text("real")]);
    assert!(
        !events.iter().any(|event| matches!(
            event,
            ModelEvent::TextDelta { delta, .. } if delta == "ghost"
        )),
        "delta for unopened index must not be emitted: {events:?}"
    );
    let block_ends: Vec<usize> = events
        .iter()
        .filter_map(|event| match event {
            ModelEvent::BlockEnd { index } => Some(*index),
            _ => None,
        })
        .collect();
    assert_eq!(block_ends, vec![0]);
}

#[tokio::test]
async fn missing_stop_reason_is_a_stream_protocol_error() {
    let sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"call_1\",\"name\":\"read\",\"input\":{\"path\":\"a\"}}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let events = stream_anthropic(sse).await;
    let last = events.last().expect("terminal event");
    assert!(
        matches!(last, ModelEvent::Error(error) if error.message.contains("stop_reason")),
        "missing stop reason must not finalize as a message: {events:?}"
    );
}

#[tokio::test]
async fn anthropic_usage_parses_budget_units_and_omits_absent_field() {
    let sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0,\"budget_units\":2.5}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2,\"budget_units\":4.75}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let events = stream_anthropic(sse).await;
    let usage = message_of(&events).usage.as_ref().expect("usage");
    assert_eq!(usage.budget_units, Some(4.75));

    let sse = concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"hi\"}}\n\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let events = stream_anthropic(sse).await;
    let usage = message_of(&events).usage.as_ref().expect("usage");
    assert_eq!(usage.budget_units, None);
    let value = serde_json::to_value(usage).unwrap();
    assert!(value.get("budget_units").is_none(), "{value}");
}
