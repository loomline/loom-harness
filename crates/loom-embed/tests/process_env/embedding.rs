use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{Message, ModelEvent};
use loom_embed::{
    AgentEndReason, AgentEvent, BlobStore, EmbeddedSession, Embedding, EmbeddingBuilder,
    ExtUiBrokerAdapter, HostExtensionUiBroker, LoomError, MemoryApiKeyStore, ModelCapabilities,
    ModelCatalog, ModelInfo, ResourceLoader, ResourceSet, ResourceSource, RuntimeConfig,
    SessionEventSink, Skill, Theme, WorkspaceInfo,
};
use loom_ext::abi::UiBrokerBackend;
use loom_layout::WorkspaceLayout;
use loom_mcp::MemoryOAuthTokenStore;
use loom_protocol::ui::{ExtensionUiAction, UiDocument as WireDocument, UiNode as WireNode};
use loom_protocol::ui_descriptors::UiResourceDeclaration as WireResourceDeclaration;
use loom_resources::PromptTemplate;
use loom_runtime::ModelOverride;
use loom_session::Summarizer;
use loom_testing::{
    MemoryBlobStore, MemorySessionStore, MockUiBroker, MockUiCall, ScriptedProvider,
};
use serde_json::json;
use tempfile::tempdir;

static ENV_LOCK: Mutex<()> = Mutex::new(());

fn expect_error<T>(result: Result<T, LoomError>, context: &str) -> LoomError {
    match result {
        Ok(_) => panic!("expected error: {context}"),
        Err(error) => error,
    }
}
const STATE_DIR_NAME: &str = ".embed-state";

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<std::ffi::OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        Self {
            _lock: ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner()),
            saved: Vec::new(),
        }
    }

    fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        self.saved.push((key, std::env::var_os(key)));
        // SAFETY: tests in this binary serialize environment changes with ENV_LOCK.
        unsafe { std::env::set_var(key, value) };
    }

    fn remove(&mut self, key: &'static str) {
        self.saved.push((key, std::env::var_os(key)));
        // SAFETY: tests in this binary serialize environment changes with ENV_LOCK.
        unsafe { std::env::remove_var(key) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.drain(..).rev() {
            // SAFETY: tests in this binary serialize environment changes with ENV_LOCK.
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

impl loom_embed::Clock for FixedClock {
    fn now_unix_ms(&self) -> u64 {
        self.0
    }
}

#[derive(Default)]
struct RecordingSink {
    events: Mutex<Vec<AgentEvent>>,
}

impl RecordingSink {
    fn events(&self) -> Vec<AgentEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl SessionEventSink for RecordingSink {
    fn on_event(&self, event: &AgentEvent) {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(event.clone());
    }
}

struct StaticLoader {
    calls: Mutex<Vec<(PathBuf, PathBuf, bool)>>,
}

impl StaticLoader {
    fn new() -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<(PathBuf, PathBuf, bool)> {
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl ResourceLoader for StaticLoader {
    fn load(&self, layout: &WorkspaceLayout, project_trusted: bool) -> ResourceSet {
        let workspace = layout.workspace_root().to_path_buf();
        let config_dir = layout
            .config_dir()
            .expect("embedding test layout has a config dir")
            .to_path_buf();
        self.calls.lock().unwrap_or_else(|e| e.into_inner()).push((
            workspace,
            config_dir.clone(),
            project_trusted,
        ));
        ResourceSet {
            skills: vec![Skill::inline(
                "injected-skill",
                "Injected skill",
                "INJECTED BODY",
                loom_embed::SkillOrigin::inline(
                    loom_embed::SkillOriginScope::User,
                    "injected-skill",
                ),
            )],
            templates: vec![PromptTemplate {
                name: "injected-prompt".to_string(),
                description: Some("Injected prompt".to_string()),
                body: "prompt $1".to_string(),
                source: ResourceSource::User,
                path: config_dir.join("prompts/injected.md"),
                filter_scope: None,
            }],
            themes: vec![Theme {
                name: "injected-theme".to_string(),
                description: None,
                data: json!({"accent": "#123456"}),
                source: ResourceSource::User,
                path: config_dir.join("themes/injected.json"),
                filter_scope: None,
            }],
            errors: Vec::new(),
            diagnostics: Vec::new(),
            ..ResourceSet::default()
        }
    }
}

struct RecordingSummarizer;

#[async_trait]
impl Summarizer for RecordingSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        Ok("injected summary".to_string())
    }
}

fn capabilities(context_window: usize, max_output_tokens: usize) -> ModelCapabilities {
    ModelCapabilities {
        context_window,
        max_output_tokens,
        input_modalities: vec![loom_providers::Modality::Text],
        output_modalities: vec![loom_providers::Modality::Text],
        tool_call: true,
        reasoning: false,
        prompt_caching: false,
        structured_output: Default::default(),
        pricing: None,
        ..Default::default()
    }
}

fn base_catalog() -> ModelCatalog {
    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "catalog-a",
        "openai",
        capabilities(64_000, 4_096),
    ));
    catalog.insert(ModelInfo::new(
        "catalog-b",
        "openai",
        capabilities(64_000, 4_096),
    ));
    catalog
}

fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, contents).unwrap();
}

fn assistant_response(text: &str) -> Vec<ModelEvent> {
    vec![
        ModelEvent::TextDelta {
            index: 0,
            delta: text.to_string(),
        },
        ModelEvent::Message(Message::assistant_text(text)),
    ]
}

async fn run_prompt(session: &mut EmbeddedSession, text: &str) -> AgentEndReason {
    session.run_prompt(text).await.expect("prompt turn")
}

#[tokio::test]
async fn builder_injects_all_services_and_isolates_environment() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let home = dir.path().join("missing-home");
    let env_config = dir.path().join("missing-env-config");
    let journal = dir.path().join("journal");
    std::fs::create_dir_all(
        workspace
            .join(STATE_DIR_NAME)
            .join("skills")
            .join("workspace-skill"),
    )
    .unwrap();
    write_file(
        &workspace
            .join(STATE_DIR_NAME)
            .join("skills")
            .join("workspace-skill")
            .join("SKILL.md"),
        "---\nname: workspace-skill\ndescription: Disk\n---\nDISK\n",
    );
    let config = RuntimeConfig {
        model: Some("catalog-a".to_string()),
        provider: Some("openai".to_string()),
        trust_project: true,
        models: std::collections::BTreeMap::from([(
            "overlay-model".to_string(),
            ModelOverride {
                provider: Some("openai".to_string()),
                context_window: Some(16_000),
                max_output_tokens: Some(1_000),
                ..ModelOverride::default()
            },
        )]),
        ..RuntimeConfig::default()
    };

    let mut env = EnvGuard::new();
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &env_config);
    env.set("OPENAI_API_KEY", "should-not-be-used");

    let store = Arc::new(MemorySessionStore::new());
    let blobs = Arc::new(MemoryBlobStore::new());
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "memory-key");
    keys.insert("LOOM_PROVIDER", "openai");
    let oauth = Arc::new(MemoryOAuthTokenStore::new());
    let loader = Arc::new(StaticLoader::new());
    let sink = Arc::new(RecordingSink::default());
    let ui_mock = Arc::new(MockUiBroker::new());
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_response("first reply"),
        assistant_response("second reply"),
        assistant_response("third reply"),
    ]));

    let builder = Embedding::builder(&workspace)
        .with_config(config)
        .with_state_dir_name(STATE_DIR_NAME)
        .with_config_dir(&config_dir)
        .with_provider(provider.clone())
        .with_model_catalog(base_catalog())
        .with_resource_loader(loader.clone())
        .with_session_store(store.clone())
        .with_blob_store(blobs.clone())
        .with_summarizer(Arc::new(RecordingSummarizer))
        .with_api_key_store(keys.clone())
        .with_mcp_oauth_store(oauth.clone())
        .with_clock(Arc::new(FixedClock(424_242)))
        .with_event_sink(sink.clone())
        .with_ui_broker(ui_mock.clone() as Arc<dyn UiBrokerBackend>)
        .with_journal_dir(&journal)
        .with_server_info("embed-server", "1.2.3")
        .with_workspace_info(WorkspaceInfo {
            root: workspace.display().to_string(),
            name: Some("embed-ws".to_string()),
        })
        .with_extension_ui_timeout(Duration::from_secs(7));

    let mut session = builder.build_session().expect("build session");
    assert_eq!(session.session_id(), "session-1");
    assert_eq!(session.workspace(), workspace.as_path());
    assert_eq!(store.sessions().len(), 1);
    assert_eq!(session.services().config_dir(), Some(config_dir.as_path()));
    assert_eq!(
        session.services().paths().state_dir(),
        workspace.join(STATE_DIR_NAME)
    );
    assert_eq!(session.services().paths().state_dir_name, STATE_DIR_NAME);
    assert_eq!(
        session.services().user_config_path(),
        Some(config_dir.join("config.toml"))
    );
    assert_eq!(session.clock().now_unix_ms(), 424_242);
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

    assert!(session.resources().skill("injected-skill").is_some());
    assert_eq!(
        session
            .resources()
            .template("injected-prompt")
            .unwrap()
            .body,
        "prompt $1"
    );
    assert!(session.resources().theme("injected-theme").is_some());
    assert!(session.resources().skill("workspace-skill").is_none());
    let loader_calls = loader.calls();
    assert_eq!(loader_calls[0].0, workspace);
    assert_eq!(loader_calls[0].1, config_dir);
    assert!(loader_calls[0].2, "trusted project flag forwarded");

    let catalog = session.model_catalog();
    assert!(catalog.get("catalog-a").is_some());
    assert!(catalog.get("catalog-b").is_some());
    assert!(catalog.get("claude-sonnet-4-5").is_none());
    let overlay = catalog.get("overlay-model").expect("config overlay model");
    assert_eq!(overlay.effective.context_window, 16_000);
    assert_eq!(overlay.effective.max_output_tokens, 1_000);

    let mut caller_events = Vec::new();
    let reason = session
        .run_turn(
            loom_embed::TurnRequest::new("hello")
                .with_on_event(&mut |event| caller_events.push(event.clone())),
        )
        .await
        .expect("turn");
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(!caller_events.is_empty());
    assert_eq!(sink.events(), caller_events, "sink sees every event once");
    assert!(caller_events.iter().any(|event| matches!(
        event,
        AgentEvent::MessageUpdate {
            delta: loom_core::MessageDelta::TextDelta { delta, .. },
            ..
        } if delta == "first reply"
    )));
    assert!(!store.entries("session-1").unwrap().is_empty());

    let artifact = session.blob_store().put(b"payload".to_vec()).await.unwrap();
    assert!(artifact.location.starts_with("memory://blobs/"));
    assert_eq!(blobs.read(&artifact, 0, 64).await.unwrap(), b"payload");
    assert!(!workspace.join(".loom").join("sessions").exists());
    assert!(!workspace.join(".loom").join("blobs").exists());
    assert!(!workspace.join(".loom").exists());
    assert!(!home.exists(), "HOME must not be touched");
    assert!(!env_config.exists(), "LOOM_CONFIG_DIR must not be used");

    let server_config = builder.server_config().expect("server config");
    assert_eq!(
        server_config.journal_dir.as_deref(),
        Some(journal.as_path())
    );
    assert_eq!(server_config.server_name, "embed-server");
    assert_eq!(server_config.server_version, "1.2.3");
    assert_eq!(server_config.extension_ui_timeout, Duration::from_secs(7));
    assert_eq!(
        server_config.workspace.as_ref().unwrap().name.as_deref(),
        Some("embed-ws")
    );
    assert!(server_config.store.is_some());
    let models = server_config.models.as_ref().expect("models source")();
    let ids: Vec<&str> = models.iter().map(|model| model.id.as_str()).collect();
    assert!(ids.contains(&"catalog-a"));
    assert!(ids.contains(&"catalog-b"));
    assert!(ids.contains(&"overlay-model"));
    let config_artifact = server_config
        .blob_store
        .put(b"server-payload".to_vec())
        .await
        .unwrap();
    assert_eq!(
        blobs.read(&config_artifact, 0, 64).await.unwrap(),
        b"server-payload"
    );

    drop(session);
    let mut resumed = builder.resume_session("session-1").expect("resume");
    assert_eq!(resumed.session_id(), "session-1");
    assert!(resumed.resources().skill("injected-skill").is_some());
    assert!(resumed.model_catalog().get("catalog-a").is_some());
    assert_eq!(resumed.clock().now_unix_ms(), 424_242);

    let first_wave_len = sink.events().len();
    let mut second_wave = Vec::new();
    resumed
        .run_turn(
            loom_embed::TurnRequest::new("again")
                .with_on_event(&mut |event| second_wave.push(event.clone())),
        )
        .await
        .expect("second turn");
    let sink_events = sink.events();
    assert_eq!(sink_events.len(), first_wave_len + second_wave.len());
    assert_eq!(sink_events[first_wave_len..], second_wave[..]);
    assert!(!store.entries("session-1").unwrap().is_empty());

    resumed
        .switch_model("catalog-b")
        .expect("switch to base model");
    assert_eq!(resumed.model(), "catalog-b");
    assert_eq!(
        run_prompt(&mut resumed, "third").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        provider.requests().last().unwrap().model,
        "catalog-b",
        "switch_model uses injected base catalog"
    );
    resumed
        .switch_model("overlay-model")
        .expect("switch to overlay model");
    assert_eq!(resumed.model(), "overlay-model");
    assert!(resumed.model_catalog().get("claude-sonnet-4-5").is_none());
    assert!(loader.calls().len() >= 2);
    assert!(!home.exists());
    assert!(!env_config.exists());
}

#[tokio::test]
async fn api_key_store_resolves_provider_credentials_without_process_environment() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    let home = dir.path().join("missing-home");
    let env_config = dir.path().join("missing-env-config");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let mut env = EnvGuard::new();
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &env_config);
    env.remove("OPENAI_API_KEY");

    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "key-model",
        "openai",
        capabilities(32_000, 2_048),
    ));
    let config = RuntimeConfig {
        model: Some("key-model".to_string()),
        provider: Some("openai".to_string()),
        ..RuntimeConfig::default()
    };

    let missing = EmbeddingBuilder::new(&workspace)
        .with_config(config.clone())
        .with_state_dir_name(STATE_DIR_NAME)
        .with_config_dir(&config_dir)
        .with_model_catalog(catalog.clone())
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .build_session();
    assert!(missing.is_err(), "missing provider key must fail closed");

    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "memory-only-key");
    let session = EmbeddingBuilder::new(&workspace)
        .with_config(config)
        .with_state_dir_name(STATE_DIR_NAME)
        .with_config_dir(&config_dir)
        .with_model_catalog(catalog)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(keys)
        .build_session()
        .expect("key from injected store");
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(
        session
            .services()
            .api_key_store()
            .get("OPENAI_API_KEY")
            .as_deref(),
        Some("memory-only-key")
    );
    assert!(!home.exists());
    assert!(!env_config.exists());
    assert!(!workspace.join(".loom").exists());
}

#[tokio::test]
async fn builder_requires_explicit_state_dir_name_on_every_path() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let config_dir = dir.path().join("config");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&config_dir).unwrap();

    let mut catalog = ModelCatalog::new();
    catalog.insert(ModelInfo::new(
        "key-model",
        "openai",
        capabilities(32_000, 2_048),
    ));
    let config = RuntimeConfig {
        model: Some("key-model".to_string()),
        provider: Some("openai".to_string()),
        ..RuntimeConfig::default()
    };
    let keys = Arc::new(MemoryApiKeyStore::new());
    keys.insert("OPENAI_API_KEY", "memory-key");
    let builder = EmbeddingBuilder::new(&workspace)
        .with_config(config)
        .with_config_dir(&config_dir)
        .with_model_catalog(catalog)
        .with_session_store(Arc::new(MemorySessionStore::new()))
        .with_blob_store(Arc::new(MemoryBlobStore::new()))
        .with_api_key_store(keys)
        .with_provider(Arc::new(ScriptedProvider::new(
            Vec::<Vec<ModelEvent>>::new(),
        )));

    let error = expect_error(builder.session_paths(), "missing state dir");
    assert_eq!(error.kind, loom_embed::ErrorKind::Config);
    assert!(error.message.contains("state_dir_name"), "{error}");
    let error = expect_error(builder.build_session(), "missing state dir");
    assert_eq!(error.kind, loom_embed::ErrorKind::Config);
    let error = expect_error(builder.resume_session("session-1"), "missing state dir");
    assert_eq!(error.kind, loom_embed::ErrorKind::Config);
    let error = expect_error(builder.session_factory(), "missing state dir");
    assert_eq!(error.kind, loom_embed::ErrorKind::Config);
    let error = expect_error(builder.server_config(), "missing state dir");
    assert_eq!(error.kind, loom_embed::ErrorKind::Config);
    let error = expect_error(builder.try_server_config(), "missing state dir");
    assert_eq!(error.kind, loom_embed::ErrorKind::Config);

    let (server_io, _client_io) = tokio::io::duplex(1024);
    let (reader, writer) = tokio::io::split(server_io);
    let error = expect_error(
        builder.serve_app_server(reader, writer).await,
        "missing state dir",
    );
    assert_eq!(error.kind, loom_embed::ErrorKind::Config);

    let empty = builder.with_state_dir_name("   ");
    let error = expect_error(empty.session_paths(), "empty state dir");
    assert_eq!(error.kind, loom_embed::ErrorKind::Config);
    assert!(error.message.contains("empty"), "{error}");
    assert!(!workspace.join(".loom").exists());
}

#[tokio::test]
async fn extension_ui_adapter_bridges_protocol_and_extension_brokers() {
    let mock = Arc::new(MockUiBroker::new());
    let adapter = ExtUiBrokerAdapter::new(mock.clone() as Arc<dyn UiBrokerBackend>);
    let request = loom_app_server::ExtensionUiRequest {
        session_id: "session-9".to_string(),
        extension: "ui-ext".to_string(),
        generation: 3,
        document: WireDocument {
            title: Some("Embed".to_string()),
            body: vec![WireNode::Text {
                text: "hello".to_string(),
                link: None,
            }],
            actions: Vec::new(),
        },
    };
    let handle = HostExtensionUiBroker::show(&adapter, request)
        .await
        .expect("show");
    assert_eq!(handle.request_id, "ui-1");
    assert_eq!(handle.session_id, "session-9");
    assert_eq!(handle.extension, "ui-ext");
    assert_eq!(handle.generation, 3);
    assert_eq!(mock.handles().len(), 1);

    HostExtensionUiBroker::update(
        &adapter,
        &handle,
        WireDocument {
            title: Some("Updated".to_string()),
            body: Vec::new(),
            actions: Vec::new(),
        },
    )
    .await
    .expect("update");
    let response = HostExtensionUiBroker::wait(&adapter, &handle)
        .await
        .expect("wait");
    assert_eq!(response.action, ExtensionUiAction::Submitted);
    HostExtensionUiBroker::close(&adapter, &handle, Some("done".to_string()))
        .await
        .expect("close");

    let declaration: WireResourceDeclaration = serde_json::from_value(json!({
        "uri": "ui://ui-ext/main",
        "extension": "ui-ext",
        "fallback_text": "fallback"
    }))
    .unwrap();
    HostExtensionUiBroker::declare_ui_resource(&adapter, declaration)
        .await
        .expect("declare");
    HostExtensionUiBroker::withdraw_ui_resource(&adapter, "ui://ui-ext/main")
        .await
        .expect("withdraw");

    let calls = mock.calls();
    assert!(
        matches!(&calls[0], MockUiCall::Show(request) if request.extension == "ui-ext" && request.document.title.as_deref() == Some("Embed"))
    );
    assert!(
        matches!(&calls[1], MockUiCall::Update(handle, document) if handle.request_id == "ui-1" && document.title.as_deref() == Some("Updated"))
    );
    assert!(matches!(&calls[2], MockUiCall::Wait(handle) if handle.request_id == "ui-1"));
    assert!(
        matches!(&calls[3], MockUiCall::Close(handle, Some(reason)) if handle.request_id == "ui-1" && reason == "done")
    );
    assert!(
        matches!(&calls[4], MockUiCall::DeclareResource(declaration) if declaration.uri == "ui://ui-ext/main")
    );
    assert!(matches!(&calls[5], MockUiCall::WithdrawResource(uri) if uri == "ui://ui-ext/main"));
    assert_eq!(mock.resources().len(), 0);
}

#[allow(dead_code)]
fn _assert_model_type_alias(_: loom_embed::ModelSummary) {}
