use loom_core::{CancellationToken, Message, ModelParams, ModelRequest};
use loom_providers::AnthropicMessagesProvider;
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn count_tokens_request_drops_generation_only_fields() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages/count_tokens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"input_tokens": 7})))
        .mount(&server)
        .await;
    let provider = AnthropicMessagesProvider::from_api_key("test-key").with_base_url(server.uri());
    let request = ModelRequest {
        model: "claude-sonnet-4-5".into(),
        system: Some("system".into()),
        messages: vec![Message::user("hello")],
        tools: vec![],
        params: ModelParams {
            max_tokens: Some(100),
            temperature: Some(0.5),
            top_p: Some(0.9),
            stop: Some(vec!["STOP".into()]),
            extra: Some(serde_json::Map::from_iter([
                ("top_k".to_string(), json!(5)),
                ("service_tier".to_string(), json!("auto")),
            ])),
            ..Default::default()
        },
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let estimate = provider.count_tokens(&request).await.unwrap();
    assert_eq!(estimate.input_tokens, 7);

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
    for key in [
        "stream",
        "max_tokens",
        "temperature",
        "top_p",
        "stop",
        "top_k",
        "service_tier",
    ] {
        assert!(
            body.get(key).is_none(),
            "count_tokens body must not contain {key}: {body}"
        );
    }
    assert_eq!(body["model"], "claude-sonnet-4-5");
    assert_eq!(body["system"], "system");
    assert_eq!(body["messages"][0]["content"][0]["text"], "hello");
}
