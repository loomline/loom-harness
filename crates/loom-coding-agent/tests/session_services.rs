use std::ffi::OsString;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use loom_artifacts::BlobStore;
use loom_coding_agent::config::{
    CompactionSettings, Config, ModelOverride, build_catalog, resolve_model_with_env,
};
use loom_coding_agent::mcp::McpServerState;
use loom_coding_agent::session::{Clock, CodingSession, SessionOptions, SessionServices};
use loom_core::{
    AgentEndReason, AgentEvent, CancellationToken, LoomError, Message, PermissionDecision,
};
use loom_mcp::{MemoryOAuthTokenStore, OAuthToken};
use loom_policy::PermissionRule;
use loom_session::{EntryKind, Summarizer};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};
use serde_json::{Value, json};
use tempfile::tempdir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const OPENAI_SSE: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1,\"completion_tokens\":1}}\n\ndata: [DONE]\n\n";

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        Self {
            _lock: ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner()),
            saved: Vec::new(),
        }
    }

    fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        let previous = std::env::var_os(key);
        self.saved.push((key, previous));
        // SAFETY: every test in this binary serializes environment access
        // through `ENV_LOCK`.
        unsafe { std::env::set_var(key, value) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.drain(..).rev() {
            // SAFETY: every test in this binary serializes environment access
            // through `ENV_LOCK`.
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

struct FixedClock(u64);

impl Clock for FixedClock {
    fn now_unix_ms(&self) -> u64 {
        self.0
    }
}

struct RecordingSummarizer {
    calls: Mutex<Vec<Vec<Message>>>,
    summary: String,
}

impl RecordingSummarizer {
    fn new(summary: &str) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            summary: summary.to_string(),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn seen_messages(&self) -> Vec<Vec<Message>> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[async_trait]
impl Summarizer for RecordingSummarizer {
    async fn summarize(&self, messages: &[Message]) -> Result<String, LoomError> {
        self.calls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(messages.to_vec());
        Ok(self.summary.clone())
    }
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn write_skill(root: &Path, name: &str, body: &str) {
    write_file(
        &root.join("skills").join(name).join("SKILL.md"),
        &format!("---\nname: {name}\ndescription: Test skill\n---\n{body}\n"),
    );
}

fn extension_script(tool_name: &str) -> String {
    format!(
        r#"
loom.register_tool{{
  name = "{tool_name}",
  description = "Test tool",
  schema = {{ type = "object", properties = {{}} }},
  execute = function() return "{tool_name}" end,
}}
"#
    )
}

fn assistant_text(text: &str) -> Vec<loom_core::ModelEvent> {
    vec![loom_core::ModelEvent::Message(Message::assistant_text(
        text,
    ))]
}

fn test_config() -> Config {
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    config
}

fn tool_names(session: &CodingSession) -> Vec<String> {
    session
        .tools()
        .iter()
        .map(|tool| tool.name().to_string())
        .collect()
}

async fn run_turn(session: &mut CodingSession, input: &str) -> AgentEndReason {
    session
        .run_turn(input, CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .unwrap()
}

fn write_json(path: &Path, value: &Value) {
    write_file(path, &serde_json::to_string_pretty(value).unwrap());
}

#[tokio::test]
async fn injected_memory_services_and_explicit_config_dir_isolate_environment() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("explicit-config");
    let home = dir.path().join("home");
    let env_config_dir = dir.path().join("env-config");
    fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    fs::create_dir_all(&home).unwrap();

    write_skill(&config_dir, "explicit-skill", "EXPLICIT");
    write_file(
        &config_dir.join("extensions").join("explicit.lua"),
        &extension_script("explicit_tool"),
    );
    write_skill(&home.join(".config").join("loom"), "home-skill", "HOME");
    write_file(
        &home
            .join(".config")
            .join("loom")
            .join("extensions")
            .join("home.lua"),
        &extension_script("home_tool"),
    );
    write_skill(&env_config_dir, "env-skill", "ENV");
    write_file(
        &env_config_dir.join("extensions").join("env.lua"),
        &extension_script("env_tool"),
    );

    let mut env = EnvGuard::new();
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &env_config_dir);

    let store = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let keys = Arc::new(loom_providers::MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "memory-key");
    let oauth = Arc::new(MemoryOAuthTokenStore::new());
    let summarizer = Arc::new(RecordingSummarizer::new("injected-summary"));
    let options = SessionOptions::new()
        .with_session_store(store.clone())
        .with_blob_store(blobs.clone())
        .with_summarizer(summarizer.clone())
        .with_api_key_store(keys.clone())
        .with_mcp_oauth_store(oauth.clone())
        .with_clock(Arc::new(FixedClock(123_456_789)))
        .with_config_dir(&config_dir);
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("first")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .options(options.clone())
        .build()
        .unwrap();

    assert_eq!(session.session_id(), "session-1");
    assert_eq!(store.sessions().len(), 1);
    assert_eq!(session.services().workspace(), workspace.as_path());
    assert_eq!(session.services().config_dir(), config_dir.as_path());
    assert_eq!(
        session.services().user_config_path(),
        config_dir.join("config.toml")
    );
    assert_eq!(session.services().clock().now_unix_ms(), 123_456_789);
    assert!(session.services().mcp_oauth_store().is_some());
    assert!(session.services().injected_summarizer().is_some());
    assert_eq!(
        session
            .services()
            .api_key_store()
            .get("OPENAI_API_KEY")
            .as_deref(),
        Some("memory-key")
    );

    assert!(session.resources().skill("explicit-skill").is_some());
    assert!(session.resources().skill("home-skill").is_none());
    assert!(session.resources().skill("env-skill").is_none());
    let names = tool_names(&session);
    assert!(names.contains(&"explicit_tool".to_string()), "{names:?}");
    assert!(!names.contains(&"home_tool".to_string()), "{names:?}");
    assert!(!names.contains(&"env_tool".to_string()), "{names:?}");

    assert_eq!(
        run_turn(&mut session, "hello").await,
        AgentEndReason::Completed
    );
    assert!(!store.entries("session-1").unwrap().is_empty());
    assert!(
        !workspace.join(".loom").join("sessions").exists(),
        "injected session store must prevent disk session writes"
    );

    let artifact = session.blob_store().put(b"payload".to_vec()).await.unwrap();
    assert!(artifact.location.starts_with("memory://blobs/"));
    assert_eq!(
        blobs.read(&artifact, 0, 64).await.unwrap(),
        b"payload".to_vec()
    );
    assert!(
        !workspace.join(".loom").join("blobs").exists(),
        "injected blob store must prevent disk blob writes"
    );

    write_file(
        &config_dir.join("extensions").join("explicit.lua"),
        &format!(
            "{}{}",
            extension_script("explicit_tool"),
            extension_script("reloaded_tool")
        ),
    );
    assert!(session.reload_extensions());
    let names = tool_names(&session);
    assert!(names.contains(&"reloaded_tool".to_string()), "{names:?}");
    assert_eq!(store.sessions().len(), 1);
    assert!(!store.entries("session-1").unwrap().is_empty());
    assert_eq!(session.services().config_dir(), config_dir.as_path());
    assert_eq!(session.services().clock().now_unix_ms(), 123_456_789);
    assert!(session.services().injected_summarizer().is_some());
    drop(session);

    let resumed_provider = Arc::new(ScriptedProvider::new(vec![assistant_text("second")]));
    let mut resumed = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(resumed_provider)
        .options(options)
        .resume("session-1")
        .build()
        .unwrap();
    assert_eq!(resumed.session_id(), "session-1");
    assert_eq!(store.sessions().len(), 1);
    assert_eq!(resumed.services().config_dir(), config_dir.as_path());
    assert_eq!(resumed.services().clock().now_unix_ms(), 123_456_789);
    assert!(resumed.resources().skill("explicit-skill").is_some());
    let projected = resumed.project().unwrap();
    assert!(projected.contains(&Message::user("hello")));
    assert!(projected.contains(&Message::assistant_text("first")));

    resumed
        .add_permission_rule(PermissionRule::new("bash", PermissionDecision::allow()))
        .unwrap();
    let written = fs::read_to_string(config_dir.join("config.toml")).unwrap();
    assert!(written.contains("bash"), "{written}");
    assert!(
        !home
            .join(".config")
            .join("loom")
            .join("config.toml")
            .exists(),
        "explicit config dir must own config writes"
    );
    assert!(!env_config_dir.join("config.toml").exists());
}

#[tokio::test]
async fn injected_summarizer_handles_compaction_fork_and_switch_without_provider_calls() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&config_dir).unwrap();

    let compact_workspace = dir.path().join("compact-ws");
    fs::create_dir_all(&compact_workspace).unwrap();
    let mut config = test_config();
    config.compaction = Some(CompactionSettings {
        reserve_ratio: None,
        keep_turns: Some(1),
        keep_recent_tokens: None,
    });
    let summarizer = Arc::new(RecordingSummarizer::new("fake-summary"));
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_summarizer(summarizer.clone())
        .with_config_dir(&config_dir);
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text("one"),
        assistant_text("two"),
    ]));
    let mut session = CodingSession::builder(&compact_workspace)
        .config(config)
        .provider(provider.clone())
        .options(options)
        .build()
        .unwrap();
    assert_eq!(
        run_turn(&mut session, "u1").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        run_turn(&mut session, "u2").await,
        AgentEndReason::Completed
    );
    assert_eq!(provider.requests().len(), 2);
    assert_eq!(summarizer.call_count(), 0);

    let entry = session
        .compact(true)
        .await
        .unwrap()
        .expect("forced compaction produces an entry");
    match &entry.kind {
        EntryKind::Compaction { summary, .. } => assert_eq!(summary, "fake-summary"),
        other => panic!("expected compaction entry, got {other:?}"),
    }
    assert_eq!(summarizer.call_count(), 1);
    assert!(!summarizer.seen_messages()[0].is_empty());
    assert_eq!(
        provider.requests().len(),
        2,
        "injected summarizer must not call the provider"
    );

    for (name, use_fork) in [("fork-ws", true), ("switch-ws", false)] {
        let workspace = dir.path().join(name);
        fs::create_dir_all(&workspace).unwrap();
        let summarizer = Arc::new(RecordingSummarizer::new("branch-fake"));
        let options = SessionOptions::new()
            .with_session_store(Arc::new(MemorySessionStore::new()))
            .with_summarizer(summarizer.clone())
            .with_config_dir(&config_dir);
        let provider = Arc::new(ScriptedProvider::new(vec![
            assistant_text("one"),
            assistant_text("two"),
        ]));
        let mut session = CodingSession::builder(&workspace)
            .config(test_config())
            .provider(provider.clone())
            .options(options)
            .build()
            .unwrap();
        assert_eq!(
            run_turn(&mut session, "u1").await,
            AgentEndReason::Completed
        );
        assert_eq!(
            run_turn(&mut session, "u2").await,
            AgentEndReason::Completed
        );
        let loaded = session.load_session().unwrap();
        let first_user = loaded
            .entries
            .iter()
            .find_map(|entry| match &entry.kind {
                EntryKind::Message { message } if message.role == loom_core::Role::User => {
                    Some(entry.id.clone())
                }
                _ => None,
            })
            .expect("first user entry");
        let summary = if use_fork {
            session.fork(&first_user).await.unwrap()
        } else {
            session.switch_leaf(&first_user, true).await.unwrap()
        };
        assert_eq!(summary.as_deref(), Some("branch-fake"));
        assert_eq!(summarizer.call_count(), 1);
        assert_eq!(provider.requests().len(), 2);
        let summaries: Vec<String> = session
            .load_session()
            .unwrap()
            .entries
            .into_iter()
            .filter_map(|entry| match entry.kind {
                EntryKind::BranchSummary { summary, .. } => Some(summary),
                _ => None,
            })
            .collect();
        assert_eq!(summaries, vec!["branch-fake".to_string()]);
    }
}

#[tokio::test]
async fn injected_api_key_store_authenticates_provider_and_survives_reload() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(OPENAI_SSE.as_bytes().to_vec(), "text/event-stream"),
        )
        .expect(2)
        .mount(&server)
        .await;
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(workspace.join(".loom").join("extensions")).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    write_file(
        &workspace.join(".loom").join("extensions").join("noop.lua"),
        "-- placeholder\n",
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
    let catalog = build_catalog(&config);
    let resolved = resolve_model_with_env(&config, &catalog, &|_| None).unwrap();
    let keys = Arc::new(loom_providers::MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "sk-memory");
    let options = SessionOptions::new()
        .with_api_key_store(keys)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_config_dir(&config_dir);
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .resolved(resolved)
        .options(options)
        .build()
        .unwrap();
    assert_eq!(
        run_turn(&mut session, "hello").await,
        AgentEndReason::Completed
    );
    let _ = session.reload_extensions();
    assert_eq!(
        run_turn(&mut session, "again").await,
        AgentEndReason::Completed
    );

    server.verify().await;
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    for request in requests {
        let auth = request
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok());
        assert_eq!(auth, Some("Bearer sk-memory"));
    }
}

struct RemoteMcpHandler {
    seen_authorization: Arc<Mutex<Vec<Option<String>>>>,
}

impl Respond for RemoteMcpHandler {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let authorization = request
            .headers
            .get("authorization")
            .and_then(|value| value.to_str().ok())
            .map(str::to_string);
        self.seen_authorization.lock().unwrap().push(authorization);
        let body: Value = match serde_json::from_slice(&request.body) {
            Ok(body) => body,
            Err(_) => return ResponseTemplate::new(400),
        };
        match body["method"].as_str().unwrap_or("") {
            "initialize" => ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {}, "resources": {}},
                    "serverInfo": {"name": "remote", "version": "1"}
                }
            })),
            "notifications/initialized" => ResponseTemplate::new(202),
            "tools/list" => ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"tools": [{"name": "echo", "inputSchema": {"type": "object"}}]}
            })),
            "resources/list" => ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0",
                "id": body["id"],
                "result": {"resources": []}
            })),
            _ => ResponseTemplate::new(400),
        }
    }
}

#[tokio::test]
async fn injected_mcp_oauth_store_authenticates_http_server_from_config_dir() {
    let server = MockServer::start().await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("POST"))
        .and(path("/mcp"))
        .respond_with(RemoteMcpHandler {
            seen_authorization: seen.clone(),
        })
        .mount(&server)
        .await;

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    fs::create_dir_all(&workspace).unwrap();
    fs::create_dir_all(&config_dir).unwrap();
    let endpoint = format!("{}/mcp", server.uri());
    write_json(
        &config_dir.join("mcp.json"),
        &json!({"mcpServers": {"remote": {"url": endpoint}}}),
    );
    let oauth = Arc::new(MemoryOAuthTokenStore::new());
    oauth.insert_for_endpoint(
        "remote",
        &endpoint,
        OAuthToken {
            access_token: "oauth-token".to_string(),
            refresh_token: None,
            expires_at: None,
            token_type: Some("Bearer".to_string()),
        },
    );
    let options = SessionOptions::new()
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_mcp_oauth_store(oauth)
        .with_config_dir(&config_dir);
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text("done")]));
    let mut session = CodingSession::builder(&workspace)
        .config(test_config())
        .provider(provider)
        .options(options)
        .build()
        .unwrap();
    let connected = session.mcp_command("connect remote").await.unwrap();
    assert!(connected.contains("remote: connected"), "{connected}");
    assert_eq!(
        run_turn(&mut session, "use mcp").await,
        AgentEndReason::Completed
    );

    let statuses = session.mcp_statuses();
    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].name, "remote");
    assert!(
        matches!(statuses[0].state, McpServerState::Connected { .. }),
        "{:?}",
        statuses[0].state
    );
    let seen = seen.lock().unwrap().clone();
    assert!(seen.len() >= 2, "{seen:?}");
    for authorization in seen {
        assert_eq!(authorization.as_deref(), Some("Bearer oauth-token"));
    }
    assert!(
        !config_dir.join("mcp-auth.json").exists(),
        "injected OAuth store must not fall back to the file token store"
    );
}

#[test]
fn session_services_build_model_catalog_layers_runtime_config_mapping() {
    let dir = tempdir().unwrap();
    let config: Config = toml::from_str(
        r#"
model = "virtual-model"

[models.virtual-model]
provider = "openai"
context_window = 4096
max_output_tokens = 512

[providers.local]
kind = "openai-compatible"
base_url = "http://localhost:8080/v1"
api_key_env = "LOCAL_KEY"

[[providers.local.models]]
id = "local-model"
context_window = 8192
"#,
    )
    .unwrap();
    let services = SessionServices::new(
        dir.path().join("ws"),
        SessionOptions::new().with_session_store(Arc::new(MemorySessionStore::new())),
    );
    let catalog = services.build_model_catalog(&config);
    let virtual_model = catalog.get("virtual-model").expect("virtual model");
    assert_eq!(virtual_model.provider, "openai");
    assert_eq!(virtual_model.declared.context_window, 4096);
    assert_eq!(virtual_model.declared.max_output_tokens, 512);
    let local_model = catalog.get("local-model").expect("provider model");
    assert_eq!(local_model.provider, "local");
    assert_eq!(local_model.declared.context_window, 8192);
}
