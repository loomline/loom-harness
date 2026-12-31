use futures::StreamExt;
use loom_core::{CancellationToken, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest};
use loom_providers::{AnthropicMessagesProvider, OpenAiChatProvider, OpenAiResponsesProvider};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request() -> ModelRequest {
    ModelRequest {
        model: "test-model".into(),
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

#[test]
fn from_api_key_mirrors_env_default_base_urls() {
    assert_eq!(
        AnthropicMessagesProvider::from_api_key("key").base_url(),
        "https://api.anthropic.com"
    );
    assert_eq!(
        OpenAiChatProvider::from_api_key("key").base_url(),
        "https://api.openai.com/v1"
    );
    assert_eq!(
        OpenAiResponsesProvider::from_api_key("key").base_url(),
        "https://api.openai.com/v1"
    );
}

#[tokio::test]
async fn anthropic_from_api_key_with_custom_base_url() {
    let server = MockServer::start().await;
    let sse = r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}

event: message_stop
data: {"type":"message_stop"}

"#;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .and(header("x-api-key", "explicit-anthropic-key"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;

    // Trailing slash on the configured base URL must not double the path separator.
    let provider = AnthropicMessagesProvider::from_api_key("explicit-anthropic-key")
        .with_base_url(format!("{}/", server.uri()));
    let events: Vec<ModelEvent> = provider.stream(request()).collect().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "events: {events:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn openai_from_api_key_with_custom_base_url() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer explicit-openai-key"))
        .respond_with(sse_template(
            "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        ))
        .mount(&server)
        .await;

    let provider = OpenAiChatProvider::from_api_key("explicit-openai-key")
        .with_base_url(format!("{}/v1/", server.uri()));
    let events: Vec<ModelEvent> = provider.stream(request()).collect().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "events: {events:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn responses_from_api_key_with_custom_base_url() {
    let server = MockServer::start().await;
    let sse = r#"data: {"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":1,"output_tokens":2}}}

"#;
    Mock::given(method("POST"))
        .and(path("/v1/responses"))
        .and(header("authorization", "Bearer explicit-responses-key"))
        .respond_with(sse_template(sse))
        .mount(&server)
        .await;

    let provider = OpenAiResponsesProvider::from_api_key("explicit-responses-key")
        .with_base_url(format!("{}/v1", server.uri()));
    let events: Vec<ModelEvent> = provider.stream(request()).collect().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "events: {events:?}"
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
