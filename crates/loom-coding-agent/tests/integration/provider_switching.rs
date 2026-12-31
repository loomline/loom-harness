use loom_app_server::{BackendRequest, SessionBackend};
use loom_coding_agent::app_server::app_server_factory;
use loom_coding_agent::config::Config;
use loom_core::{AgentEndReason, AgentEvent, AgentInput, CancellationToken};
use serde_json::Value;
use tempfile::tempdir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn sse_text(text: &str) -> ResponseTemplate {
    let body = format!(
        "data: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{\"content\":\"{text}\"}},\"finish_reason\":null}}]}}\n\ndata: {{\"id\":\"chatcmpl-1\",\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}]}}\n\ndata: [DONE]\n\n"
    );
    ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/event-stream")
}

async fn mount_server(text: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_text(text))
        .mount(&server)
        .await;
    server
}

fn two_provider_config(server_a: &MockServer, server_b: &MockServer) -> Config {
    let text = format!(
        r#"
model = "model-a"

[providers.a]
kind = "openai-compatible"
base_url = "{}"
api_key_env = "PATH"

[[providers.a.models]]
id = "model-a"

[providers.b]
kind = "openai-compatible"
base_url = "{}"
api_key_env = "PATH"

[[providers.b.models]]
id = "model-b"
"#,
        server_a.uri(),
        server_b.uri()
    );
    toml::from_str(&text).expect("valid provider config")
}

async fn run_turn(backend: &mut Box<dyn SessionBackend>, input: &str) {
    let cancel = CancellationToken::new();
    let mut on_event = |_: &AgentEvent| {};
    let reason = backend
        .run_turn(AgentInput::from(input), cancel, &mut on_event)
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
}

fn received_models(requests: &[wiremock::Request]) -> Vec<String> {
    requests
        .iter()
        .map(|request| {
            let body: Value = serde_json::from_slice(&request.body).unwrap();
            body["model"].as_str().unwrap_or("").to_string()
        })
        .collect()
}

#[tokio::test]
async fn set_model_rebuilds_provider_for_new_model_provider() {
    let server_a = mount_server("a").await;
    let server_b = mount_server("b").await;
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = two_provider_config(&server_a, &server_b);
    let factory = app_server_factory(workspace, config, None);
    let mut backend = factory(BackendRequest::default()).unwrap();

    backend
        .control_facet_mut()
        .expect("control facet")
        .set_model("model-b")
        .await
        .unwrap();
    run_turn(&mut backend, "hello").await;

    assert!(
        server_a.received_requests().await.unwrap().is_empty(),
        "model-a provider must not receive requests after switching to model-b"
    );
    let requests = server_b.received_requests().await.unwrap();
    assert_eq!(received_models(&requests), vec!["model-b".to_string()]);
}

#[tokio::test]
async fn resume_then_switch_to_another_provider_adapter() {
    let server_a = mount_server("a").await;
    let server_b = mount_server("b").await;
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = two_provider_config(&server_a, &server_b);
    let factory = app_server_factory(workspace.clone(), config.clone(), None);
    let mut backend = factory(BackendRequest::default()).unwrap();
    let session_id = backend.session_id();
    backend
        .control_facet_mut()
        .expect("control facet")
        .set_model("model-b")
        .await
        .unwrap();
    drop(backend);

    let factory = app_server_factory(workspace, config, None);
    let mut resumed = factory(BackendRequest {
        session_id: Some(session_id),
        model: None,
        ..Default::default()
    })
    .unwrap();
    resumed
        .control_facet_mut()
        .expect("control facet")
        .set_model("model-a")
        .await
        .unwrap();
    run_turn(&mut resumed, "back to a").await;

    assert!(
        server_b.received_requests().await.unwrap().is_empty(),
        "switching to model-a must not stay on provider b"
    );
    let requests = server_a.received_requests().await.unwrap();
    assert_eq!(received_models(&requests), vec!["model-a".to_string()]);
}

#[tokio::test]
async fn resume_uses_persisted_model_provider_adapter() {
    let server_a = mount_server("a").await;
    let server_b = mount_server("b").await;
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = two_provider_config(&server_a, &server_b);
    let factory = app_server_factory(workspace.clone(), config.clone(), None);
    let mut backend = factory(BackendRequest::default()).unwrap();
    let session_id = backend.session_id();
    backend
        .control_facet_mut()
        .expect("control facet")
        .set_model("model-b")
        .await
        .unwrap();
    drop(backend);

    let factory = app_server_factory(workspace, config, None);
    let mut resumed = factory(BackendRequest {
        session_id: Some(session_id),
        model: None,
        ..Default::default()
    })
    .unwrap();
    run_turn(&mut resumed, "hello again").await;

    assert!(
        server_a.received_requests().await.unwrap().is_empty(),
        "resumed session must use the persisted model's provider"
    );
    let requests = server_b.received_requests().await.unwrap();
    assert_eq!(received_models(&requests), vec!["model-b".to_string()]);
}
