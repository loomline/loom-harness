use std::path::{Path, PathBuf};
use std::sync::Arc;

use loom_coding_agent::config::{Config, build_catalog, resolve_model_with_env};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{AgentEndReason, AgentEvent, CancellationToken, ErrorKind, ErrorPhase, LoomError};
use loom_providers::{ApiKeyStore, MemoryApiKeyStore};
use tempfile::tempdir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ANTHROPIC_SSE: &str = "event: message_start
data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}

event: content_block_start
data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}

event: content_block_delta
data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"ok\"}}

event: content_block_stop
data: {\"type\":\"content_block_stop\",\"index\":0}

event: message_delta
data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":1}}

event: message_stop
data: {\"type\":\"message_stop\"}

";

const OPENAI_SSE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}

data: [DONE]

";

const RESPONSES_SSE: &str = "event: response.output_text.delta
data: {\"type\":\"response.output_text.delta\",\"output_index\":0,\"delta\":\"ok\"}

event: response.completed
data: {\"type\":\"response.completed\",\"response\":{\"output\":[{\"type\":\"message\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok\"}]}],\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}}

";

fn sse_template(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/event-stream")
}

fn make_workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    (dir, workspace)
}

fn write_script(workspace: &Path, contents: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("headers.lua"), contents).unwrap();
}

fn key_store() -> Arc<MemoryApiKeyStore> {
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("ANTHROPIC_API_KEY", "anthropic-key");
    keys.insert("OPENAI_API_KEY", "openai-key");
    keys
}

fn session(workspace: &Path, config: Config, keys: Arc<MemoryApiKeyStore>) -> CodingSession {
    let catalog = build_catalog(&config);
    let resolved = resolve_model_with_env(&config, &catalog, &|_| None).unwrap();
    let store: Arc<dyn ApiKeyStore> = keys;
    let options = SessionOptions::new().with_api_key_store(store);
    CodingSession::builder(workspace)
        .config(config)
        .resolved(resolved)
        .options(options)
        .build()
        .unwrap()
}

async fn run_turn(session: &mut CodingSession) -> Result<AgentEndReason, LoomError> {
    let cancel = CancellationToken::new();
    let mut on_event = |_: &AgentEvent| {};
    session.run_turn("hello", cancel, &mut on_event).await
}

#[tokio::test]
async fn lua_provider_headers_reach_all_three_provider_wire_requests() {
    let cases = [
        (
            "anthropic",
            "claude-sonnet-4-5",
            "anthropic",
            "anthropic",
            "/v1/messages",
            ANTHROPIC_SSE,
        ),
        (
            "openai",
            "gpt-4o",
            "openai",
            "openai",
            "/chat/completions",
            OPENAI_SSE,
        ),
        (
            "openai",
            "gpt-4.1",
            "openai-responses",
            "openai",
            "/responses",
            RESPONSES_SSE,
        ),
    ];
    for (provider, model, kind, context_provider, request_path, body) in cases {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(request_path))
            .and(wiremock::matchers::header(
                "x-loom-provider",
                context_provider,
            ))
            .and(wiremock::matchers::header("x-loom-model", model))
            .respond_with(sse_template(body))
            .expect(1)
            .mount(&server)
            .await;

        let (_dir, workspace) = make_workspace();
        write_script(
            &workspace,
            r#"
loom.on("provider_headers", function(ev)
  return { ["x-loom-provider"] = ev.provider, ["x-loom-model"] = ev.model }
end)
"#,
        );
        let config: Config = toml::from_str(&format!(
            r#"
model = "{model}"
provider = "{provider}"
trust_project = true

[providers.{provider}]
kind = "{kind}"
base_url = "{}"
"#,
            server.uri()
        ))
        .unwrap();
        let mut session = session(&workspace, config, key_store());
        assert_eq!(
            run_turn(&mut session).await.unwrap(),
            AgentEndReason::Completed,
            "provider case {kind}"
        );
        server.verify().await;
    }
}

#[tokio::test]
async fn provider_headers_rebuild_after_extension_reload() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(sse_template(OPENAI_SSE))
        .expect(2)
        .mount(&server)
        .await;
    let (_dir, workspace) = make_workspace();
    write_script(
        &workspace,
        r#"
loom.on("provider_headers", function()
  return { ["x-version"] = "one" }
end)
"#,
    );
    let config: Config = toml::from_str(&format!(
        r#"
model = "gpt-4o"
provider = "openai"
trust_project = true

[providers.openai]
kind = "openai"
base_url = "{}"
"#,
        server.uri()
    ))
    .unwrap();
    let mut session = session(&workspace, config, key_store());
    run_turn(&mut session).await.unwrap();

    write_script(
        &workspace,
        r#"
loom.on("provider_headers", function()
  return { ["x-version"] = "two" }
end)
"#,
    );
    assert!(session.reload_extensions());
    run_turn(&mut session).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let versions = requests
        .iter()
        .map(|request| {
            request
                .headers
                .get("x-version")
                .and_then(|value| value.to_str().ok())
                .unwrap_or("")
                .to_string()
        })
        .collect::<Vec<_>>();
    assert_eq!(versions, vec!["one".to_string(), "two".to_string()]);
}

#[tokio::test]
async fn invalid_lua_header_fails_closed_without_request() {
    assert_header_failure(
        r#"
loom.on("provider_headers", function()
  return { ["bad name"] = "yes" }
end)
"#,
        ErrorKind::Config,
    )
    .await;
}

#[tokio::test]
async fn lua_header_hook_error_fails_closed_without_request() {
    assert_header_failure(
        r#"
loom.on("provider_headers", function()
  error("header hook exploded")
end)
"#,
        ErrorKind::Internal,
    )
    .await;
}

async fn assert_header_failure(script: &str, expected_kind: ErrorKind) {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(sse_template(OPENAI_SSE))
        .expect(0)
        .mount(&server)
        .await;
    let (_dir, workspace) = make_workspace();
    write_script(&workspace, script);
    let config: Config = toml::from_str(&format!(
        r#"
model = "gpt-4o"
provider = "openai"
trust_project = true

[providers.openai]
kind = "openai"
base_url = "{}"
"#,
        server.uri()
    ))
    .unwrap();
    let mut session = session(&workspace, config, key_store());
    let cancel = CancellationToken::new();
    let mut error = None;
    let reason = session
        .run_turn("hello", cancel, &mut |event| {
            if let AgentEvent::Error { error: event_error } = event {
                error = Some(event_error.clone());
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Error);
    let error = error.expect("error event");
    assert_eq!(error.kind, expected_kind, "{}", error.message);
    assert!(!error.retryable);
    assert_eq!(error.phase, Some(ErrorPhase::Setup));
    assert!(server.received_requests().await.unwrap().is_empty());
}
