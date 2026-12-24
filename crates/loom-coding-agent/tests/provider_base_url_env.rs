use futures::StreamExt;
use loom_coding_agent::config::{
    Config, ProviderBuildRequest, ProviderSettings, build_catalog, build_provider,
    resolve_model_with_env,
};
use loom_core::{CancellationToken, Message, ModelEvent, ModelParams, ModelRequest};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn loom_base_url_overrides_provider_settings_base_url() {
    let env_server = MockServer::start().await;
    let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sse.as_bytes().to_vec(), "text/event-stream"),
        )
        .mount(&env_server)
        .await;

    let mut providers = std::collections::BTreeMap::new();
    providers.insert(
        "openai".to_string(),
        ProviderSettings {
            kind: "openai".to_string(),
            base_url: Some("http://127.0.0.1:9/v1".to_string()),
            ..Default::default()
        },
    );
    let config = Config {
        model: Some("gpt-4o".to_string()),
        provider: Some("openai".to_string()),
        providers,
        ..Config::default()
    };
    let catalog = build_catalog(&config);
    let env_uri = env_server.uri();
    let env = move |key: &str| match key {
        "OPENAI_API_KEY" => Some("test-key".to_string()),
        "LOOM_BASE_URL" => Some(env_uri.clone()),
        _ => None,
    };
    let resolved = resolve_model_with_env(&config, &catalog, &env).unwrap();
    let provider =
        build_provider(&config, &resolved, ProviderBuildRequest::from_env_fn(&env)).unwrap();
    let request = ModelRequest {
        model: "gpt-4o".into(),
        system: None,
        messages: vec![Message::user("hi")],
        tools: vec![],
        params: ModelParams::default(),
        attempt: loom_core::ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let events: Vec<ModelEvent> = provider.stream(request).collect().await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, ModelEvent::Message(_))),
        "events: {events:?}"
    );
    assert_eq!(env_server.received_requests().await.unwrap().len(), 1);
}
