use futures::StreamExt;
use loom_coding_agent::config::{
    Config, ProviderBuildRequest, build_catalog, build_provider, resolve_model_with_env,
};
use loom_core::{
    CancellationToken, Message, ModelEvent, ModelParams, ModelRequest, ThinkingConfig,
};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sse_ok() -> &'static str {
    "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
}

async fn mount_chat(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(sse_ok().as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(server)
        .await;
}

fn request() -> ModelRequest {
    ModelRequest {
        model: "gateway-model".into(),
        system: Some("sys".into()),
        messages: vec![Message::user("hi")],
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

fn config_for(base_url: &str, flavor: Option<&str>) -> Config {
    let flavor_line = flavor
        .map(|flavor| format!("request_flavor = \"{flavor}\"\n"))
        .unwrap_or_default();
    toml::from_str(&format!(
        r#"
model = "gateway-model"

[providers.gateway]
kind = "openai-compatible"
base_url = "{base_url}"
api_key_env = "GATEWAY_KEY"
{flavor_line}
[[providers.gateway.models]]
id = "gateway-model"
"#
    ))
    .expect("valid config")
}

fn env_for(key: &str) -> Option<String> {
    match key {
        "GATEWAY_KEY" => Some("test-key".to_string()),
        _ => None,
    }
}

#[tokio::test]
async fn configured_request_flavor_controls_openai_request_shape() {
    let server = MockServer::start().await;
    mount_chat(&server).await;
    let config = config_for(&server.uri(), Some("openai"));
    let catalog = build_catalog(&config);
    let resolved = resolve_model_with_env(&config, &catalog, &env_for).unwrap();
    let provider = build_provider(
        &config,
        &resolved,
        ProviderBuildRequest::from_env_fn(&env_for),
    )
    .unwrap();

    let events: Vec<ModelEvent> = provider.stream(request()).collect().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "events: {events:?}"
    );
    let received = server.received_requests().await.unwrap();
    let body: serde_json::Value = serde_json::from_slice(&received[0].body).unwrap();
    assert_eq!(body["max_completion_tokens"], 512);
    assert!(body.get("max_tokens").is_none());
    assert_eq!(
        body["messages"][0],
        serde_json::json!({"role": "developer", "content": "sys"})
    );
}

#[tokio::test]
async fn omitted_auto_request_flavor_keeps_base_url_inference() {
    let server = MockServer::start().await;
    mount_chat(&server).await;
    let config = config_for(&server.uri(), None);
    let catalog = build_catalog(&config);
    let resolved = resolve_model_with_env(&config, &catalog, &env_for).unwrap();
    let provider = build_provider(
        &config,
        &resolved,
        ProviderBuildRequest::from_env_fn(&env_for),
    )
    .unwrap();

    let events: Vec<ModelEvent> = provider.stream(request()).collect().await;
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
        serde_json::json!({"role": "system", "content": "sys"})
    );
}

#[test]
fn config_load_rejects_unknown_request_flavor() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.toml");
    let project = dir.path().join("project.toml");
    std::fs::write(&user, "trust_project = true\n").unwrap();
    std::fs::write(
        &project,
        r#"
[providers.gateway]
kind = "openai-compatible"
base_url = "https://gateway.example/v1"
request_flavor = "mystery"
"#,
    )
    .unwrap();
    let error = Config::load_paths(Some(&project), Some(&user)).unwrap_err();
    assert!(error.message.contains("gateway"), "{}", error.message);
    assert!(error.message.contains("mystery"), "{}", error.message);
}
