use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, Message, ModelEvent, ModelParams, ModelProvider, ModelRequest,
    Role, ThinkingConfig,
};
use loom_providers::{OpenAiProvider, OpenAiRequestFlavor, build_openai_request_with_flavor};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn request_with_tool_turn() -> ModelRequest {
    let assistant = Message {
        provenance: None,
        provider: None,
        model: None,
        role: Role::Assistant,
        content: vec![ContentBlock::ToolCall {
            id: "call_1".into(),
            name: "read".into(),
            arguments: json!({"path": "a"}),
            arguments_error: None,
        }],
        stop_reason: None,
        usage: None,
    };
    ModelRequest {
        model: "gpt-4o".into(),
        system: Some("sys".into()),
        messages: vec![Message::user("hi"), assistant, Message::user("next")],
        tools: vec![],
        params: ModelParams {
            max_tokens: Some(512),
            thinking: Some(ThinkingConfig {
                enabled: true,
                budget_tokens: None,
            }),
            ..Default::default()
        },
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    }
}

#[test]
fn auto_flavor_preserves_base_url_inference_and_explicit_flavor_overrides_it() {
    let auto = OpenAiRequestFlavor::Auto;
    assert_eq!(
        auto.resolve_for_base_url("https://api.openai.com/v1"),
        OpenAiRequestFlavor::OpenAi
    );
    assert_eq!(
        auto.resolve_for_base_url("https://api.deepseek.com"),
        OpenAiRequestFlavor::DeepSeek
    );
    assert_eq!(
        auto.resolve_for_base_url("https://gateway.example/v1"),
        OpenAiRequestFlavor::OpenAiCompatible
    );

    assert_eq!(
        OpenAiRequestFlavor::OpenAi.resolve_for_base_url("https://gateway.example/v1"),
        OpenAiRequestFlavor::OpenAi
    );
    assert_eq!(
        OpenAiRequestFlavor::OpenAiCompatible.resolve_for_base_url("https://api.openai.com/v1"),
        OpenAiRequestFlavor::OpenAiCompatible
    );
    assert_eq!(
        OpenAiRequestFlavor::DeepSeek.resolve_for_base_url("https://api.openai.com/v1"),
        OpenAiRequestFlavor::DeepSeek
    );
}

#[test]
fn request_builder_applies_selected_flavor_shape() {
    let request = request_with_tool_turn();

    let openai = build_openai_request_with_flavor(&request, OpenAiRequestFlavor::OpenAi).unwrap();
    assert_eq!(openai["max_completion_tokens"], 512);
    assert!(openai.get("max_tokens").is_none());
    assert_eq!(
        openai["messages"][0],
        json!({"role": "developer", "content": "sys"})
    );
    let openai_assistant = &openai["messages"][2];
    assert!(openai_assistant.get("reasoning_content").is_none());

    let compatible =
        build_openai_request_with_flavor(&request, OpenAiRequestFlavor::OpenAiCompatible).unwrap();
    assert_eq!(compatible["max_tokens"], 512);
    assert!(compatible.get("max_completion_tokens").is_none());
    assert_eq!(
        compatible["messages"][0],
        json!({"role": "system", "content": "sys"})
    );
    assert!(compatible["messages"][2].get("reasoning_content").is_none());

    let deepseek =
        build_openai_request_with_flavor(&request, OpenAiRequestFlavor::DeepSeek).unwrap();
    assert_eq!(deepseek["max_tokens"], 512);
    assert!(deepseek.get("max_completion_tokens").is_none());
    assert_eq!(
        deepseek["messages"][0],
        json!({"role": "system", "content": "sys"})
    );
    assert_eq!(deepseek["messages"][2]["reasoning_content"], "");
}

#[tokio::test]
async fn provider_explicit_openai_flavor_overrides_custom_base_url_inference() {
    let server = MockServer::start().await;
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new("test-key")
        .with_base_url(server.uri())
        .with_request_flavor(OpenAiRequestFlavor::OpenAi);
    let events: Vec<ModelEvent> = provider.stream(request_with_tool_turn()).collect().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "events: {events:?}"
    );

    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(body["max_completion_tokens"], 512);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(
        body["messages"][0],
        json!({"role": "developer", "content": "sys"})
    );
}

#[tokio::test]
async fn provider_auto_flavor_keeps_compatible_shape_for_custom_base_url() {
    let server = MockServer::start().await;
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(&server)
        .await;

    let provider = OpenAiProvider::new("test-key").with_base_url(server.uri());
    let events: Vec<ModelEvent> = provider.stream(request_with_tool_turn()).collect().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "events: {events:?}"
    );

    let received = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(body["max_tokens"], 512);
    assert!(body.get("max_completion_tokens").is_none());
    assert_eq!(
        body["messages"][0],
        json!({"role": "system", "content": "sys"})
    );
}
