use futures::StreamExt;
use loom_core::{CancellationToken, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest};
use loom_providers::OpenAiChatProvider;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request() -> ModelRequest {
    ModelRequest {
        model: "gpt-4o".into(),
        system: None,
        messages: vec![Message::user("hello")],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

async fn stream_openai(sse: &str) -> Vec<ModelEvent> {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(&server)
        .await;
    let provider = OpenAiChatProvider::new("test-key").with_base_url(server.uri());
    provider.stream(request()).collect().await
}

#[tokio::test]
async fn missing_finish_reason_is_a_stream_protocol_error() {
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"read\",\"arguments\":\"{\\\"path\\\":\\\"a\\\"}\"}}]}}]}\n\n",
        "data: [DONE]\n\n"
    );
    let events = stream_openai(sse).await;
    let last = events.last().expect("terminal event");
    assert!(
        matches!(last, ModelEvent::Error(error) if error.message.contains("finish_reason")),
        "missing finish reason must not finalize as a message: {events:?}"
    );
}

fn terminal_usage(events: &[ModelEvent]) -> &loom_core::Usage {
    events
        .iter()
        .find_map(|event| match event {
            ModelEvent::Message(message) => message.usage.as_ref(),
            _ => None,
        })
        .expect("terminal message usage")
}

#[tokio::test]
async fn openai_usage_parses_budget_units_and_omits_absent_field() {
    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4,\"budget_units\":7.5}}\n\n",
        "data: [DONE]\n\n"
    );
    let events = stream_openai(sse).await;
    assert_eq!(terminal_usage(&events).budget_units, Some(7.5));

    let sse = concat!(
        "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hi\"},\"finish_reason\":null}]}\n\n",
        "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":4}}\n\n",
        "data: [DONE]\n\n"
    );
    let events = stream_openai(sse).await;
    let usage = terminal_usage(&events);
    assert_eq!(usage.budget_units, None);
    let value = serde_json::to_value(usage).unwrap();
    assert!(value.get("budget_units").is_none(), "{value}");
}
