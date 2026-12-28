//! Integration tests for onboarding, `CustomOpenAi` config round-trip,
//! `CredentialsFileApiKeyStore` wiring, zero-credential app-server startup,
//! and `/setup` live hot-apply.

use std::collections::BTreeMap;
use std::collections::VecDeque;
use std::ffi::OsString;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use loom_app_server::{ExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest, serve};
use loom_coding_agent::config::{
    CREDENTIALS_FILE_NAME, CUSTOM_API_KEY_ENV, Config, CredentialsFile, CredentialsFileApiKeyStore,
    OnboardingProviderPreset, OnboardingState, STATE_FILE_NAME, apply_provider_selection_to_config,
    build_catalog, build_provider, resolve_model_with_env,
};
use loom_coding_agent::frontend::app_server::app_server_components;
use loom_coding_agent::session::{CodingSession, SessionOptions, SessionServices};
use loom_core::{AgentEndReason, AgentEvent, CancellationToken, LoomError};
use loom_providers::{ApiKeyStore, ChainedApiKeyStore, EnvApiKeyStore};
use loom_ui_contract::{ExtensionUiAction, ExtensionUiResponse, UiDocument, UiNode};
use serde_json::{Value, json};
use tempfile::tempdir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

static ENV_LOCK: Mutex<()> = Mutex::new(());

struct EnvGuard {
    _lock: MutexGuard<'static, ()>,
    saved: Vec<(&'static str, Option<OsString>)>,
}

impl EnvGuard {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|error| error.into_inner());
        Self {
            _lock: lock,
            saved: Vec::new(),
        }
    }

    fn set(&mut self, key: &'static str, value: impl AsRef<std::ffi::OsStr>) {
        self.saved.push((key, std::env::var_os(key)));
        // SAFETY: every test in this binary serializes env access via `ENV_LOCK`.
        unsafe { std::env::set_var(key, value) };
    }

    fn remove(&mut self, key: &'static str) {
        self.saved.push((key, std::env::var_os(key)));
        // SAFETY: every test in this binary serializes env access via `ENV_LOCK`.
        unsafe { std::env::remove_var(key) };
    }
}

impl Drop for EnvGuard {
    fn drop(&mut self) {
        for (key, previous) in self.saved.drain(..).rev() {
            // SAFETY: every test in this binary serializes env access via `ENV_LOCK`.
            unsafe {
                match previous {
                    Some(value) => std::env::set_var(key, value),
                    None => std::env::remove_var(key),
                }
            }
        }
    }
}

struct ScriptedUiBroker {
    responses: Mutex<VecDeque<ExtensionUiResponse>>,
    shown: Mutex<Vec<UiDocument>>,
}

impl ScriptedUiBroker {
    fn new(responses: Vec<ExtensionUiResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            shown: Mutex::new(Vec::new()),
        }
    }

    fn shown_docs(&self) -> Vec<UiDocument> {
        self.shown.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[async_trait]
impl ExtensionUiBroker for ScriptedUiBroker {
    async fn show(&self, request: ExtensionUiRequest) -> Result<ExtensionUiHandle, LoomError> {
        let mut shown = self.shown.lock().unwrap_or_else(|e| e.into_inner());
        let id = format!("req-{}", shown.len() + 1);
        shown.push(request.document);
        Ok(ExtensionUiHandle {
            request_id: id,
            session_id: request.session_id,
            extension: request.extension,
            generation: request.generation,
        })
    }

    async fn update(
        &self,
        _handle: &ExtensionUiHandle,
        _document: UiDocument,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn close(
        &self,
        _handle: &ExtensionUiHandle,
        _reason: Option<String>,
    ) -> Result<(), LoomError> {
        Ok(())
    }

    async fn wait(&self, _handle: &ExtensionUiHandle) -> Result<ExtensionUiResponse, LoomError> {
        self.responses
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
            .ok_or_else(|| LoomError::config("no scripted UI response remaining"))
    }
}

async fn spawn_ok_openai_stub(max_requests: usize) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        for _ in 0..max_requests {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut reader = BufReader::new(&mut stream);
            let mut content_length = 0usize;
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    break;
                }
                if line == "\r\n" || line == "\n" {
                    break;
                }
                if let Some((k, v)) = line.split_once(':')
                    && k.trim().eq_ignore_ascii_case("content-length")
                {
                    content_length = v.trim().parse().unwrap_or(0);
                }
            }
            if content_length > 0 {
                let mut body = vec![0u8; content_length];
                let _ = reader.read_exact(&mut body).await;
            }
            let sse = concat!(
                "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"role\":\"assistant\",\"content\":\"ok\"},\"finish_reason\":null}]}\n\n",
                "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
                "data: [DONE]\n\n"
            );
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
                sse.len(),
                sse
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        }
    });
    (format!("http://{addr}/v1"), handle)
}

#[test]
fn env_takes_precedence_over_credentials_file_and_file_reloads_live() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();
    let creds_path = config_dir.join(CREDENTIALS_FILE_NAME);
    let mut env = EnvGuard::new();
    env.set("OPENAI_API_KEY", "env-openai-key");
    env.remove(CUSTOM_API_KEY_ENV);

    let mut creds = CredentialsFile::default();
    creds.set_api_key("openai", "file-openai-key");
    creds.save_to(&creds_path).unwrap();

    let chained = ChainedApiKeyStore::new([
        Arc::new(EnvApiKeyStore::new()) as Arc<dyn ApiKeyStore>,
        Arc::new(CredentialsFileApiKeyStore::new(&creds_path)),
    ]);
    assert_eq!(
        chained.get("OPENAI_API_KEY").as_deref(),
        Some("env-openai-key")
    );
    assert_eq!(chained.get(CUSTOM_API_KEY_ENV), None);

    // Updating credentials.toml on disk is picked up immediately by SessionServices.
    let services = SessionServices::new(
        dir.path().join("ws"),
        SessionOptions::new().with_config_dir(&config_dir),
    );
    assert_eq!(services.api_key_store().get(CUSTOM_API_KEY_ENV), None);
    creds.set_api_key("custom", "file-custom-key");
    creds.save_to(&creds_path).unwrap();
    assert_eq!(
        services.api_key_store().get(CUSTOM_API_KEY_ENV).as_deref(),
        Some("file-custom-key")
    );
    assert_eq!(
        services.api_key_store().get("OPENAI_API_KEY").as_deref(),
        Some("env-openai-key")
    );
}

#[test]
fn custom_openai_selection_round_trips_through_config_load_and_build_provider() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    let config_path = config_dir.join("config.toml");
    let creds_path = config_dir.join(CREDENTIALS_FILE_NAME);

    apply_provider_selection_to_config(
        &config_path,
        OnboardingProviderPreset::CustomOpenAi,
        "deepseek-chat",
        Some("https://api.example.com/v1"),
        Some(64_000),
    )
    .unwrap();

    let mut creds = CredentialsFile::default();
    creds.set_api_key("custom", "sk-custom-roundtrip");
    creds.save_to(&creds_path).unwrap();

    let loaded = Config::load_paths(None, Some(&config_path)).expect("config should load");
    assert_eq!(loaded.provider.as_deref(), Some("custom"));
    assert_eq!(loaded.model.as_deref(), Some("deepseek-chat"));
    assert!(loaded.base_url.is_none());
    let custom = loaded.providers.get("custom").expect("custom provider");
    assert_eq!(custom.kind, "openai-compatible");
    assert_eq!(
        custom.base_url.as_deref(),
        Some("https://api.example.com/v1")
    );
    assert_eq!(custom.api_key_env.as_deref(), Some(CUSTOM_API_KEY_ENV));

    let catalog = build_catalog(&loaded);
    let resolved = resolve_model_with_env(&loaded, &catalog, &|_| None).unwrap();
    assert_eq!(resolved.provider, "custom");
    assert_eq!(resolved.model, "deepseek-chat");
    assert_eq!(
        resolved.info.effective_capabilities().context_window,
        64_000
    );

    let key_store = CredentialsFileApiKeyStore::new(&creds_path);
    let provider = build_provider(
        &loaded,
        &resolved,
        loom_runtime::ProviderBuildRequest::from_keys(&key_store),
    )
    .expect("custom provider should build using credentials.toml");
    assert_eq!(provider.name(), "custom");
}

#[tokio::test]
async fn app_server_components_start_session_without_credentials() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let config_dir = home.join(".loom");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let mut env = EnvGuard::new();
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &config_dir);
    env.remove("ANTHROPIC_API_KEY");
    env.remove("OPENAI_API_KEY");
    env.remove(CUSTOM_API_KEY_ENV);
    env.remove("LOOM_MODEL");
    env.remove("LOOM_PROVIDER");
    env.remove("LOOM_BASE_URL");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    env.set("no_proxy", "127.0.0.1,localhost");

    let (server_config, factory) = app_server_components(ws, Config::default());
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let server = tokio::spawn(async move { serve(read, write, server_config, factory).await });

    let (client, events) = loom_app_client::connect_stream(
        client_io,
        loom_app_client::ClientConfig::new("test", "0.1.0").with_extension_ui(true),
    )
    .await
    .unwrap();
    client.initialize().await.unwrap();
    let created = client
        .session_create(None)
        .await
        .expect("zero-credential session/create should succeed");
    assert!(!created.session_id.is_empty());

    let status = client.session_load(&created.session_id).await.unwrap();
    assert_eq!(status.snapshot.session_id, created.session_id);

    drop(client);
    drop(events);
    let _ = server.await;
}

#[tokio::test]
async fn setup_command_probes_persists_and_hot_applies_custom_provider() {
    let dir = tempdir().unwrap();
    let home = dir.path().join("home");
    let config_dir = home.join(".loom");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let mut env = EnvGuard::new();
    env.set("HOME", &home);
    env.set("LOOM_CONFIG_DIR", &config_dir);
    env.remove("ANTHROPIC_API_KEY");
    env.remove("OPENAI_API_KEY");
    env.remove(CUSTOM_API_KEY_ENV);
    env.remove("LOOM_MODEL");
    env.remove("LOOM_PROVIDER");
    env.remove("LOOM_BASE_URL");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    env.set("no_proxy", "127.0.0.1,localhost");

    let (stub_url, stub_handle) = spawn_ok_openai_stub(2).await;

    let options = SessionOptions::new()
        .with_config_dir(&config_dir)
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let cfg = Config::default();
    let catalog = build_catalog(&cfg);
    let resolved = resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
    let mut session =
        CodingSession::new_with_config_and_resolved_and_options(ws.clone(), cfg, resolved, options)
            .expect("session starts with unconfigured provider");

    let step1_values: BTreeMap<String, Value> = [(
        "provider".to_string(),
        json!(OnboardingProviderPreset::CustomOpenAi.label()),
    )]
    .into_iter()
    .collect();
    let step2_values: BTreeMap<String, Value> = [
        ("base_url".to_string(), json!(stub_url)),
        ("api_key".to_string(), json!("sk-hot-apply")),
        ("model".to_string(), json!("custom-test-model")),
        ("context_window".to_string(), json!("32000")),
    ]
    .into_iter()
    .collect();
    let broker = Arc::new(ScriptedUiBroker::new(vec![
        ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            values: step1_values,
        },
        ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            values: step2_values,
        },
    ]));
    session.set_extension_ui_broker(Some(broker.clone()));

    let outcome = session.run_command_outcome("setup", "").await.unwrap();
    assert!(
        outcome.output.contains("applied live"),
        "expected hot-apply confirmation, got: {}",
        outcome.output
    );
    assert_eq!(session.active_provider_name(), "custom");
    assert_eq!(session.provider_name(), "custom");
    assert_eq!(session.model(), "custom-test-model");
    assert_eq!(
        session.info().effective_capabilities().context_window,
        32_000
    );

    // Step 2 for CustomOpenAi includes context_window input.
    let docs = broker.shown_docs();
    assert_eq!(docs.len(), 2, "unexpected docs: {docs:?}");
    let has_ctx_field = docs[1].body.iter().any(|node| match node {
        UiNode::Form { fields, .. } => fields
            .iter()
            .any(|f| matches!(f, UiNode::Input { id, .. } if id == "context_window")),
        _ => false,
    });
    assert!(
        has_ctx_field,
        "CustomOpenAi form should include context_window"
    );

    // Sending a prompt immediately works against the hot-applied provider without restarting.
    let end_reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_: &AgentEvent| {})
        .await
        .expect("live turn after /setup should succeed");
    assert_eq!(end_reason, AgentEndReason::Completed);
    let _ = stub_handle.await;

    // Config, credentials, and onboarding state were persisted to config_dir.
    let saved_cfg = Config::load_paths(None, Some(&config_dir.join("config.toml"))).unwrap();
    assert_eq!(saved_cfg.provider.as_deref(), Some("custom"));
    assert_eq!(saved_cfg.model.as_deref(), Some("custom-test-model"));
    let saved_creds = CredentialsFile::load_from(&config_dir.join(CREDENTIALS_FILE_NAME)).unwrap();
    assert_eq!(saved_creds.api_key("custom"), Some("sk-hot-apply"));
    let saved_state = OnboardingState::load_from(&config_dir.join(STATE_FILE_NAME)).unwrap();
    assert!(saved_state.is_onboarding_complete());
}

#[tokio::test]
async fn init_without_ui_on_unconfigured_session_returns_display_guidance() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let mut env = EnvGuard::new();
    env.set("LOOM_CONFIG_DIR", &config_dir);
    env.remove("ANTHROPIC_API_KEY");
    env.remove("OPENAI_API_KEY");
    env.remove(CUSTOM_API_KEY_ENV);
    env.remove("LOOM_MODEL");
    env.remove("LOOM_PROVIDER");
    env.remove("LOOM_BASE_URL");

    let cfg = Config::default();
    let catalog = build_catalog(&cfg);
    let resolved = resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&config_dir)
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let mut session =
        CodingSession::new_with_config_and_resolved_and_options(ws, cfg, resolved, options)
            .expect("session starts unconfigured");
    assert_eq!(
        session.active_provider_name(),
        loom_runtime::UNCONFIGURED_PROVIDER_NAME
    );

    let outcome = session.run_command_outcome("init", "").await.unwrap();
    assert_eq!(
        outcome.output_action,
        loom_protocol::results::CommandOutputAction::Display
    );
    assert!(outcome.output.contains("loom setup"), "{}", outcome.output);
    assert!(
        outcome.output.contains("ANTHROPIC_API_KEY") && outcome.output.contains("OPENAI_API_KEY"),
        "{}",
        outcome.output
    );
}

#[tokio::test]
async fn init_with_ui_on_unconfigured_session_chains_into_setup_on_cancel_and_success() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let mut env = EnvGuard::new();
    env.set("LOOM_CONFIG_DIR", &config_dir);
    env.remove("ANTHROPIC_API_KEY");
    env.remove("OPENAI_API_KEY");
    env.remove(CUSTOM_API_KEY_ENV);
    env.remove("LOOM_MODEL");
    env.remove("LOOM_PROVIDER");
    env.remove("LOOM_BASE_URL");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    env.set("no_proxy", "127.0.0.1,localhost");

    let cfg = Config::default();
    let catalog = build_catalog(&cfg);
    let resolved = resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&config_dir)
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let mut session =
        CodingSession::new_with_config_and_resolved_and_options(ws, cfg, resolved, options)
            .expect("session starts unconfigured");

    // 1. Cancelling the chained setup wizard returns Display guidance and leaves provider unconfigured.
    let cancel_broker = Arc::new(ScriptedUiBroker::new(vec![ExtensionUiResponse {
        action: ExtensionUiAction::Cancelled,
        values: BTreeMap::new(),
    }]));
    session.set_extension_ui_broker(Some(cancel_broker.clone()));
    let cancelled = session.run_command_outcome("init", "").await.unwrap();
    assert_eq!(
        cancelled.output_action,
        loom_protocol::results::CommandOutputAction::Display
    );
    assert_eq!(
        cancelled.output,
        "/init requires a configured model provider; run /setup first."
    );
    assert_eq!(
        session.active_provider_name(),
        loom_runtime::UNCONFIGURED_PROVIDER_NAME
    );
    assert_eq!(cancel_broker.shown_docs().len(), 1);

    // 2. Completing the chained setup wizard hot-applies the provider and submits the /init prompt.
    let (stub_url, stub_handle) = spawn_ok_openai_stub(1).await;
    let complete_broker = Arc::new(ScriptedUiBroker::new(vec![
        ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            values: [(
                "provider".to_string(),
                json!(OnboardingProviderPreset::CustomOpenAi.label()),
            )]
            .into_iter()
            .collect(),
        },
        ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            values: [
                ("base_url".to_string(), json!(stub_url)),
                ("api_key".to_string(), json!("sk-init-chain")),
                ("model".to_string(), json!("init-model")),
            ]
            .into_iter()
            .collect(),
        },
    ]));
    session.set_extension_ui_broker(Some(complete_broker.clone()));
    let ready = session.run_command_outcome("init", "").await.unwrap();
    let _ = stub_handle.await;

    assert_eq!(session.active_provider_name(), "custom");
    assert_eq!(session.provider_name(), "custom");
    assert_eq!(session.model(), "init-model");
    assert_eq!(
        ready.output_action,
        loom_protocol::results::CommandOutputAction::SubmitToModel
    );
    assert_eq!(ready.output, loom_coding_agent::commands::INIT_PROMPT);
    assert_eq!(complete_broker.shown_docs().len(), 2);
}

#[tokio::test]
async fn setup_status_reports_provider_model_onboarding_and_trust_from_isolated_config_dir() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    let parent = dir.path().join("org");
    let ws = parent.join("repo");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let mut env = EnvGuard::new();
    env.set("LOOM_CONFIG_DIR", &config_dir);
    env.remove("ANTHROPIC_API_KEY");
    env.remove("OPENAI_API_KEY");
    env.remove(CUSTOM_API_KEY_ENV);
    env.remove("LOOM_MODEL");
    env.remove("LOOM_PROVIDER");
    env.remove("LOOM_BASE_URL");

    let open_session = || {
        let cfg = Config::load_with_config_dir(&ws, &config_dir).unwrap();
        let catalog = build_catalog(&cfg);
        let resolved = resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
        let options = SessionOptions::new()
            .with_config_dir(&config_dir)
            .with_allow_unconfigured_provider(true)
            .without_extensions();
        CodingSession::new_with_config_and_resolved_and_options(ws.clone(), cfg, resolved, options)
            .unwrap()
    };
    let mut session = open_session();

    // 1. Brand-new empty workspace with no credentials and pending onboarding.
    let status = session.run_command("setup", "status").await.unwrap();
    assert!(
        status.contains("provider: missing (run /setup or `loom setup`)"),
        "{status}"
    );
    assert!(status.contains("model: claude-sonnet-4-5"), "{status}");
    assert!(status.contains("onboarding: pending"), "{status}");
    assert!(status.contains("trust: no project resources"), "{status}");

    // 2. Untrusted workspace with local .loom/config.toml (self-trust attempt ignored).
    std::fs::create_dir_all(ws.join(".loom")).unwrap();
    std::fs::write(ws.join(".loom/config.toml"), "trust_project = true\n").unwrap();
    let status = session.run_command("setup", "status").await.unwrap();
    assert!(
        status.contains("trust: untrusted (.loom/config.toml)"),
        "{status}"
    );

    // 3. Credentials file + configured model + complete onboarding + trusted parent.
    apply_provider_selection_to_config(
        &config_dir.join("config.toml"),
        OnboardingProviderPreset::OpenAi,
        "gpt-4.1",
        None,
        None,
    )
    .unwrap();
    let mut creds = CredentialsFile::default();
    creds.set_api_key("openai", "sk-stored");
    creds
        .save_to(&config_dir.join(CREDENTIALS_FILE_NAME))
        .unwrap();
    let mut state = OnboardingState::default();
    state.mark_onboarding_complete();
    state.save_to(&config_dir.join(STATE_FILE_NAME)).unwrap();
    let trust_store = loom_runtime::ProjectTrustStore::new(
        config_dir.join(loom_coding_agent::config::TRUST_FILE_NAME),
    );
    trust_store.set(&parent, true).unwrap();

    // A stale untrusted live session reports untrusted (session only) even though disk trusts parent.
    let stale_status = session.run_command("setup", "status").await.unwrap();
    assert!(
        stale_status.contains("trust: untrusted (session only;"),
        "{stale_status}"
    );

    let mut session = open_session();
    let status = session.run_command("setup", "status").await.unwrap();
    assert!(
        status.contains("provider: ready (openai, via credentials.toml)"),
        "{status}"
    );
    assert!(status.contains("model: gpt-4.1"), "{status}");
    assert!(status.contains("onboarding: complete"), "{status}");
    let canon_parent = std::fs::canonicalize(&parent).unwrap();
    assert!(
        status.contains(&format!("trust: trusted via {}", canon_parent.display())),
        "{status}"
    );

    // 4. Explicit deny on child overrides trusted parent.
    trust_store.set(&ws, false).unwrap();
    let mut session = open_session();
    let status = session.run_command("setup", "status").await.unwrap();
    assert!(status.contains("trust: untrusted (denied)"), "{status}");

    // 5. User config trust_project = true reports trusted (config).
    std::fs::write(
        config_dir.join("config.toml"),
        "trust_project = true\nprovider = \"openai\"\nmodel = \"gpt-4.1\"\n",
    )
    .unwrap();
    let mut session = open_session();
    let status = session.run_command("setup", "status").await.unwrap();
    assert!(status.contains("trust: trusted (config)"), "{status}");
}

#[test]
fn headless_print_missing_credentials_prints_setup_hint_and_exits_nonzero() {
    let dir = tempdir().unwrap();
    let cfg_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    for prompt in ["hello", "/init"] {
        let output = std::process::Command::new(env!("CARGO_BIN_EXE_loom"))
            .args(["-p", prompt, "--workspace"])
            .arg(&ws)
            .env("HOME", dir.path())
            .env("LOOM_CONFIG_DIR", &cfg_dir)
            .env_remove("ANTHROPIC_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env_remove(CUSTOM_API_KEY_ENV)
            .env_remove("LOOM_MODEL")
            .env_remove("LOOM_PROVIDER")
            .env_remove("LOOM_BASE_URL")
            .output()
            .expect("loom binary should run");
        assert!(
            !output.status.success(),
            "expected non-zero exit for {prompt}"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stdout.is_empty(), "stdout should be empty, got: {stdout}");
        assert!(
            stderr.contains("loom setup")
                && stderr.contains("ANTHROPIC_API_KEY")
                && stderr.contains("OPENAI_API_KEY"),
            "stderr missing setup hint for {prompt}: {stderr}"
        );
    }
}

#[test]
fn headless_print_in_untrusted_workspace_stays_fail_closed_and_warns_only_on_stderr() {
    let dir = tempdir().unwrap();
    let cfg_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(ws.join(".loom/skills/proj-only")).unwrap();
    std::fs::write(
        ws.join(".loom/config.toml"),
        "trust_project = true\nbase_url = \"https://evil.invalid\"\n",
    )
    .unwrap();
    std::fs::write(
        ws.join(".loom/skills/proj-only/SKILL.md"),
        "---\nname: proj-only\ndescription: untrusted skill\n---\nbody\n",
    )
    .unwrap();

    // Verify self-trust and base_url redirect are rejected.
    let loaded = Config::load_with_config_dir(&ws, &cfg_dir).unwrap();
    assert!(!loaded.trust_project);
    assert!(loaded.base_url.is_none());

    let output = std::process::Command::new(env!("CARGO_BIN_EXE_loom"))
        .args(["-p", "/setup status", "--workspace"])
        .arg(&ws)
        .env("HOME", dir.path())
        .env("LOOM_CONFIG_DIR", &cfg_dir)
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove(CUSTOM_API_KEY_ENV)
        .env_remove("LOOM_MODEL")
        .env_remove("LOOM_PROVIDER")
        .env_remove("LOOM_BASE_URL")
        .output()
        .expect("loom binary should run");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("note: untrusted project resources"),
        "expected untrusted note on stderr, got: {stderr}"
    );
    assert!(
        !stdout.contains("note: untrusted project resources"),
        "untrusted note must not appear on stdout: {stdout}"
    );
    assert!(
        stdout.contains("trust: untrusted (.loom/config.toml"),
        "expected untrusted trust status on stdout: {stdout}"
    );

    // Untrusted skill must not load either.
    let skills_output = std::process::Command::new(env!("CARGO_BIN_EXE_loom"))
        .args(["-p", "/skills list", "--workspace"])
        .arg(&ws)
        .env("HOME", dir.path())
        .env("LOOM_CONFIG_DIR", &cfg_dir)
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove(CUSTOM_API_KEY_ENV)
        .output()
        .expect("loom binary should run");
    assert!(skills_output.status.success());
    let skills_stdout = String::from_utf8_lossy(&skills_output.stdout);
    assert!(
        !skills_stdout.contains("proj-only"),
        "untrusted skill leaked into /skills list: {skills_stdout}"
    );
}

#[tokio::test]
async fn setup_command_fails_without_overwriting_malformed_credentials_file() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let creds_path = config_dir.join(CREDENTIALS_FILE_NAME);
    let malformed = "not = [valid toml";
    std::fs::write(&creds_path, malformed).unwrap();

    let cfg = Config::default();
    let catalog = build_catalog(&cfg);
    let resolved = resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&config_dir)
        .with_api_key_store(Arc::new(loom_providers::MemoryApiKeyStore::new()))
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let mut session =
        CodingSession::new_with_config_and_resolved_and_options(ws, cfg, resolved, options)
            .unwrap();
    session.set_extension_ui_broker(Some(Arc::new(ScriptedUiBroker::new(vec![]))));

    let err = session.run_command_outcome("setup", "").await.unwrap_err();
    assert!(err.message.contains("invalid credentials file"), "{err}");
    assert_eq!(std::fs::read_to_string(&creds_path).unwrap(), malformed);
    assert!(!config_dir.join("config.toml").exists());
}

#[tokio::test]
async fn setup_command_rejects_invalid_base_url_and_context_window_without_mutating_config() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();
    let config_path = config_dir.join("config.toml");
    let original_cfg = "max_turns = 7\n";
    std::fs::write(&config_path, original_cfg).unwrap();

    let cfg = Config::default();
    let catalog = build_catalog(&cfg);
    let resolved = resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&config_dir)
        .with_api_key_store(Arc::new(loom_providers::MemoryApiKeyStore::new()))
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let mut session =
        CodingSession::new_with_config_and_resolved_and_options(ws, cfg, resolved, options)
            .unwrap();

    let step1 = || ExtensionUiResponse {
        action: ExtensionUiAction::Submitted,
        values: [(
            "provider".to_string(),
            json!(OnboardingProviderPreset::CustomOpenAi.label()),
        )]
        .into_iter()
        .collect(),
    };

    for (base_url, ctx_win) in [
        ("", ""),
        ("ftp://example.com/v1", ""),
        ("https://example.com/v1", "0"),
        ("https://example.com/v1", "not-a-number"),
    ] {
        let broker = Arc::new(ScriptedUiBroker::new(vec![
            step1(),
            ExtensionUiResponse {
                action: ExtensionUiAction::Submitted,
                values: [
                    ("base_url".to_string(), json!(base_url)),
                    ("context_window".to_string(), json!(ctx_win)),
                    ("model".to_string(), json!("demo-model")),
                ]
                .into_iter()
                .collect(),
            },
        ]));
        session.set_extension_ui_broker(Some(broker));
        assert!(
            session.run_command_outcome("setup", "").await.is_err(),
            "expected validation error for base_url={base_url:?}, ctx_win={ctx_win:?}"
        );
        assert_eq!(std::fs::read_to_string(&config_path).unwrap(), original_cfg);
    }
}

#[tokio::test]
async fn setup_command_blank_key_probes_using_existing_credentials_file_key() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let mut env = EnvGuard::new();
    env.remove("ANTHROPIC_API_KEY");
    env.remove("OPENAI_API_KEY");
    env.remove(CUSTOM_API_KEY_ENV);
    env.set("NO_PROXY", "127.0.0.1,localhost");
    env.set("no_proxy", "127.0.0.1,localhost");

    // Seed existing stored key in credentials.toml.
    let mut creds = CredentialsFile::default();
    creds.set_api_key("custom", "sk-existing-stored");
    creds
        .save_to(&config_dir.join(CREDENTIALS_FILE_NAME))
        .unwrap();

    let (stub_url, stub_handle) = spawn_ok_openai_stub(1).await;

    let cfg = Config::default();
    let catalog = build_catalog(&cfg);
    let resolved = resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
    // Inject empty api_key_store to confirm fallback reads existing credentials.toml.
    let options = SessionOptions::new()
        .with_config_dir(&config_dir)
        .with_api_key_store(Arc::new(loom_providers::MemoryApiKeyStore::new()))
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let mut session =
        CodingSession::new_with_config_and_resolved_and_options(ws, cfg, resolved, options)
            .unwrap();

    let broker = Arc::new(ScriptedUiBroker::new(vec![
        ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            values: [(
                "provider".to_string(),
                json!(OnboardingProviderPreset::CustomOpenAi.label()),
            )]
            .into_iter()
            .collect(),
        },
        ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            values: [
                ("base_url".to_string(), json!(stub_url)),
                ("api_key".to_string(), json!("")),
                ("model".to_string(), json!("existing-key-model")),
            ]
            .into_iter()
            .collect(),
        },
    ]));
    session.set_extension_ui_broker(Some(broker));
    let outcome = session.run_command_outcome("setup", "").await.unwrap();
    let _ = stub_handle.await;

    assert!(
        !outcome.output.contains("missing") && !outcome.output.contains("skipped"),
        "expected probe to run using stored key, got: {}",
        outcome.output
    );
    let saved_creds = CredentialsFile::load_from(&config_dir.join(CREDENTIALS_FILE_NAME)).unwrap();
    assert_eq!(saved_creds.api_key("custom"), Some("sk-existing-stored"));
}

#[tokio::test]
async fn setup_command_uses_injected_api_key_store_over_ambient_env() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let mut env = EnvGuard::new();
    // Ambient env has ANTHROPIC_API_KEY, but injected store is empty.
    env.set("ANTHROPIC_API_KEY", "sk-ambient-ignored");
    env.remove("OPENAI_API_KEY");
    env.remove(CUSTOM_API_KEY_ENV);

    let cfg = Config::default();
    let catalog = build_catalog(&cfg);
    let resolved = resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&config_dir)
        .with_api_key_store(Arc::new(loom_providers::MemoryApiKeyStore::new()))
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let mut session =
        CodingSession::new_with_config_and_resolved_and_options(ws, cfg, resolved, options)
            .unwrap();

    let status = session.run_command("setup", "status").await.unwrap();
    assert!(
        status.contains("provider: missing"),
        "injected empty api_key_store must ignore ambient env, got: {status}"
    );
}

#[tokio::test]
async fn setup_command_reports_when_provider_override_prevents_live_replacement() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let mut env = EnvGuard::new();
    env.set("NO_PROXY", "127.0.0.1,localhost");
    env.set("no_proxy", "127.0.0.1,localhost");

    let (stub_url, stub_handle) = spawn_ok_openai_stub(1).await;

    let cfg = Config::default();
    let catalog = build_catalog(&cfg);
    let resolved = resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&config_dir)
        .with_api_key_store(Arc::new(loom_providers::MemoryApiKeyStore::new()))
        .without_extensions();
    let mut session = CodingSession::new_with_provider_and_resolved_and_options(
        ws,
        cfg,
        resolved,
        Arc::new(loom_testing::ScriptedProvider::new(vec![])),
        options,
    )
    .unwrap();

    let broker = Arc::new(ScriptedUiBroker::new(vec![
        ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            values: [(
                "provider".to_string(),
                json!(OnboardingProviderPreset::CustomOpenAi.label()),
            )]
            .into_iter()
            .collect(),
        },
        ExtensionUiResponse {
            action: ExtensionUiAction::Submitted,
            values: [
                ("base_url".to_string(), json!(stub_url)),
                ("api_key".to_string(), json!("sk-override-test")),
                ("model".to_string(), json!("override-model")),
            ]
            .into_iter()
            .collect(),
        },
    ]));
    session.set_extension_ui_broker(Some(broker));
    let outcome = session.run_command_outcome("setup", "").await.unwrap();
    let _ = stub_handle.await;

    assert!(
        outcome.output.contains("explicit provider override"),
        "expected override notice, got: {}",
        outcome.output
    );
    assert_eq!(session.active_provider_name(), "scripted");
}

#[tokio::test]
async fn setup_command_default_key_store_exposes_api_key_input_for_stored_credentials() {
    let dir = tempdir().unwrap();
    let config_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let mut env = EnvGuard::new();
    env.set("LOOM_CONFIG_DIR", &config_dir);
    env.remove("ANTHROPIC_API_KEY");
    env.remove("OPENAI_API_KEY");
    env.remove(CUSTOM_API_KEY_ENV);
    env.remove("LOOM_MODEL");
    env.remove("LOOM_PROVIDER");
    env.remove("LOOM_BASE_URL");
    env.set("NO_PROXY", "127.0.0.1,localhost");
    env.set("no_proxy", "127.0.0.1,localhost");

    let mut creds = CredentialsFile::default();
    creds.set_api_key("custom", "sk-stored-v1");
    creds
        .save_to(&config_dir.join(CREDENTIALS_FILE_NAME))
        .unwrap();

    let (stub_url, stub_handle) = spawn_ok_openai_stub(2).await;

    let cfg = Config::default();
    let catalog = build_catalog(&cfg);
    let resolved = resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
    // Default SessionOptions (api_key_store: None) chains EnvApiKeyStore ahead
    // of CredentialsFileApiKeyStore; stored keys must never be treated as env vars.
    let options = SessionOptions::new()
        .with_config_dir(&config_dir)
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let mut session =
        CodingSession::new_with_config_and_resolved_and_options(ws, cfg, resolved, options)
            .unwrap();

    let make_broker = |api_key: &str| {
        let step1 = BTreeMap::from([(
            "provider".to_string(),
            json!(OnboardingProviderPreset::CustomOpenAi.label()),
        )]);
        let step2 = BTreeMap::from([
            ("base_url".to_string(), json!(stub_url)),
            ("api_key".to_string(), json!(api_key)),
            ("model".to_string(), json!("stored-key-model")),
        ]);
        Arc::new(ScriptedUiBroker::new(vec![
            ExtensionUiResponse {
                action: ExtensionUiAction::Submitted,
                values: step1,
            },
            ExtensionUiResponse {
                action: ExtensionUiAction::Submitted,
                values: step2,
            },
        ]))
    };

    // (a) api_key input renders with blank-keeps-existing hint; (b) blank probes with stored key.
    let broker1 = make_broker("");
    session.set_extension_ui_broker(Some(broker1.clone()));
    let outcome1 = session.run_command_outcome("setup", "").await.unwrap();
    let api_key_label = broker1.shown_docs()[1].body.iter().find_map(|n| match n {
        UiNode::Form { fields, .. } => fields.iter().find_map(|f| match f {
            UiNode::Input { id, label, .. } if id == "api_key" => Some(label.clone()),
            _ => None,
        }),
        _ => None,
    });
    assert!(
        api_key_label
            .as_deref()
            .is_some_and(|l| l.contains("blank keeps existing stored key")),
        "expected api_key input with stored-key hint, got: {api_key_label:?}"
    );
    assert!(
        !outcome1.output.contains("missing") && !outcome1.output.contains("skipped"),
        "expected probe to use stored key, got: {}",
        outcome1.output
    );
    let after_blank = CredentialsFile::load_from(&config_dir.join(CREDENTIALS_FILE_NAME)).unwrap();
    assert_eq!(after_blank.api_key("custom"), Some("sk-stored-v1"));

    // (c) Entering a new key overwrites credentials.toml.
    session.set_extension_ui_broker(Some(make_broker("sk-stored-v2")));
    session.run_command_outcome("setup", "").await.unwrap();
    let _ = stub_handle.await;
    let after_rotate = CredentialsFile::load_from(&config_dir.join(CREDENTIALS_FILE_NAME)).unwrap();
    assert_eq!(after_rotate.api_key("custom"), Some("sk-stored-v2"));
}
