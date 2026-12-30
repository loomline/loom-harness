mod app_server_support;

use std::ffi::OsString;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use app_server_support::{Client, test_config};
use loom_app_server::serve;
use loom_coding_agent::config::Config;
use loom_coding_agent::frontend::app_server::app_server_components;
use loom_coding_agent::session::sessions_dir;
use loom_core::LoomError;
use loom_protocol::SessionEvent;
use serde_json::json;
use tempfile::tempdir;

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

fn isolated_env(home: &Path) -> EnvGuard {
    let config_dir = home.join(".loom");
    std::fs::create_dir_all(&config_dir).unwrap();
    let mut env = EnvGuard::new();
    env.set("HOME", home);
    env.set("LOOM_CONFIG_DIR", &config_dir);
    // `app_server_components` builds a real provider factory (the stdio path)
    // so session creation needs a non-empty key even though no request is made.
    env.set("OPENAI_API_KEY", "test-key");
    env
}

fn workspace() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

fn spawn_components(
    workspace: &Path,
    config: Config,
) -> (Client, tokio::task::JoinHandle<Result<(), LoomError>>) {
    let (server_config, factory) = app_server_components(workspace.to_path_buf(), config);
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let handle = tokio::spawn(async move { serve(read, write, server_config, factory).await });
    (Client::new(client_io), handle)
}

#[tokio::test]
async fn shared_components_drive_in_process_server_with_stdio_configuration() {
    let (home_dir, ws) = workspace();
    let _env = isolated_env(home_dir.path());
    let (server_config, _factory) = app_server_components(ws.clone(), test_config());

    // Both frontends share the same durable journal, session store, and model
    // catalog source built from the coding-agent config.
    let journal_dir = server_config.journal_dir.clone().expect("journal dir");
    assert_eq!(journal_dir, sessions_dir(&ws).join("journal"));
    let expected_state_dir = loom_coding_agent::config::workspace_layout(&ws).state_dir();
    assert_eq!(sessions_dir(&ws), expected_state_dir.join("sessions"));
    assert_eq!(
        server_config.ignored_search_names,
        vec![".loom".to_string()]
    );
    assert_eq!(
        loom_coding_agent::config::workspace_layout(&ws).state_dir(),
        expected_state_dir
    );
    assert_eq!(
        loom_coding_agent::config::Config::project_config_path(&ws),
        ws.join(".loom/config.toml")
    );
    assert!(server_config.store.is_some());
    let models = server_config.models.clone().expect("model source");
    let first_models = models();
    assert!(
        first_models
            .iter()
            .any(|model| model.id == "claude-sonnet-4-5"),
        "{first_models:?}"
    );

    let mut client = {
        let (mut client, _handle) = spawn_components(&ws, test_config());
        let initialized = client.initialize().await;
        assert_eq!(
            initialized["workspace"],
            json!({
                "root": ws.display().to_string(),
                "name": ws.file_name().unwrap().to_string_lossy(),
            })
        );
        let listed = client.call("model/list", json!({})).await;
        let listed_models = listed["models"].as_array().expect("models array");
        assert_eq!(listed_models.len(), first_models.len());
        for expected in &first_models {
            let found = listed_models
                .iter()
                .find(|model| {
                    model["id"] == expected.id.as_str()
                        && model["provider"] == expected.provider.as_str()
                        && model.get("api").and_then(|v| v.as_str()) == expected.api.as_deref()
                })
                .unwrap_or_else(|| {
                    panic!(
                        "missing model {} (provider={}, api={:?})",
                        expected.id, expected.provider, expected.api
                    )
                });
            assert_eq!(found["provider"], expected.provider.as_str());
            assert_eq!(found["context_window"], expected.context_window);
            assert_eq!(found["max_output_tokens"], expected.max_output_tokens);
        }
        client
    };

    let created = client.call("session/create", json!({})).await;
    let session_id = created["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    let marked = client
        .call(
            "session/set_name",
            json!({"session_id": session_id, "name": "shared"}),
        )
        .await;
    assert_eq!(marked["name"], "shared");
    drop(client);

    // A second server built from the same helper sees the persisted session
    // through the shared store and serves the same model catalog.
    let (mut second, _handle) = spawn_components(&ws, test_config());
    second.initialize().await;
    let listed = second.call("model/list", json!({})).await;
    assert_eq!(
        listed["models"].as_array().unwrap().len(),
        first_models.len()
    );
    let sessions = second.call("session/list", json!({})).await;
    let listed_sessions = sessions["sessions"].as_array().unwrap();
    let listed_session = listed_sessions
        .iter()
        .find(|session| session["session_id"] == session_id)
        .unwrap_or_else(|| panic!("missing session {session_id}: {sessions}"));
    assert_eq!(listed_session["name"], "shared");
    let loaded = second
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["name"], "shared");
    // The journal directory is rooted under the workspace session store so
    // in-process and stdio servers share durable replay state.
    assert_eq!(journal_dir, sessions_dir(&ws).join("journal"));

    // Workspace file search is served by the shared components' workspace
    // metadata over the in-process duplex.
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::write(ws.join("src/lib.rs"), "pub fn lib() {}\n").unwrap();
    let (mut client, _handle) = spawn_components(&ws, test_config());
    let initialized = client.initialize().await;
    assert_eq!(
        initialized["workspace"]["root"],
        json!(ws.display().to_string())
    );
    let found = client
        .call(
            "files/search",
            json!({"search_id": "smoke", "query": "lib", "limit": 5}),
        )
        .await;
    assert_eq!(found["search_id"], "smoke");
    assert_eq!(found["query"], "lib");
    assert_eq!(found["truncated"], false);
    assert_eq!(found["matches"][0]["path"], "src/lib.rs");
    assert_eq!(found["matches"][0]["indices"], json!([4, 5, 6]));
    let cancelled = client
        .call("files/search/cancel", json!({"search_id": "smoke"}))
        .await;
    assert_eq!(cancelled, json!({"search_id": "smoke", "cancelled": false}));
}

#[tokio::test]
async fn app_server_exposes_generic_command_actions_footer_descriptors_and_metadata() {
    let (home_dir, ws) = workspace();
    let _env = isolated_env(home_dir.path());
    let (mut client, _handle) = spawn_components(&ws, test_config());
    let initialized = client
        .call(
            "initialize",
            json!({
                "client_info": {"name": "coding-agent-test", "version": "0.1.0"},
                "protocol_version": 1,
                "capabilities": {"extension_ui": true}
            }),
        )
        .await;
    assert_eq!(initialized["capabilities"]["approval_recorder"], true);

    let created = client.call("session/create", json!({})).await;
    let session_id = created["session_id"]
        .as_str()
        .expect("session id")
        .to_string();
    let listed = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    let commands = listed["commands"].as_array().expect("commands");

    let model = commands
        .iter()
        .find(|command| command["name"] == "model")
        .expect("model command descriptor");
    assert_eq!(model["source"], "builtin");
    assert_eq!(model["output_action"], "display");
    assert_eq!(model["overrides_local"], true);
    assert_eq!(model["action"]["kind"], "pick_model");

    let thinking = commands
        .iter()
        .find(|command| command["name"] == "thinking")
        .expect("thinking command descriptor");
    assert_eq!(thinking["action"]["kind"], "pick_thinking");
    assert_eq!(
        thinking["action"]["options"],
        json!(["off", "low", "medium", "high"])
    );

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let snapshot = &loaded["snapshot"];
    assert_eq!(
        snapshot["info"]["metadata"]["thinking_levels"],
        json!(["off", "low", "medium", "high"])
    );
    let descriptors = snapshot["ui_descriptors"]
        .as_array()
        .expect("ui descriptors");
    let footer_texts: Vec<&str> = descriptors
        .iter()
        .filter(|descriptor| descriptor["extension"] == "host" && descriptor["slot"] == "footer")
        .filter_map(|descriptor| descriptor["text"].as_str())
        .collect();
    assert_eq!(snapshot["info"]["permission_mode"], json!("bypass"));
    assert!(footer_texts.contains(&"test-model"), "{footer_texts:?}");
    assert!(
        !descriptors
            .iter()
            .any(|descriptor| descriptor["extension"] == "host"
                && descriptor["id"] == "permission"),
        "host permission descriptor must not shadow TUI mode labels: {descriptors:?}"
    );
    client
        .call(
            "session/set_thinking",
            json!({"session_id": session_id, "level": "high"}),
        )
        .await;
    client
        .call(
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "default"}),
        )
        .await;
    let events = client
        .events_until(|params| {
            matches!(
                &params.event,
                SessionEvent::StateChanged { info }
                    if info.permission_mode.as_deref() == Some("default")
            )
        })
        .await;
    assert!(
        events.iter().any(|params| matches!(
            &params.event,
            SessionEvent::UiDescriptors { descriptors, .. }
                if descriptors.iter().any(|descriptor| {
                    descriptor.extension == "host"
                        && descriptor.id == "thinking"
                        && descriptor.text == "thinking: high"
                })
                && !descriptors.iter().any(|descriptor| {
                    descriptor.extension == "host" && descriptor.id == "permission"
                })
        )),
        "{events:?}"
    );
}

#[tokio::test]
async fn coding_backend_switches_permission_mode_while_approval_holds_turn_lock() {
    use loom_app_server::{
        BackendCapabilities, BackendRequest, ServerConfig, SessionOwnershipRegistry,
    };
    use loom_coding_agent::app_server::{SubagentHostRegistry, app_server_factory_with_registry};
    use loom_coding_agent::session::SessionOptions;
    use loom_core::{Message, ModelEvent};
    use loom_session::FileSessionStore;
    use std::sync::Arc;

    let (dir, ws) = workspace();
    let cfg_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            loom_core::ContentBlock::ToolCall {
                id: "call-1".to_string(),
                name: "bash".to_string(),
                arguments: json!({"command": "mkdir -p approval_probe"}),
                arguments_error: None,
            },
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let store: Arc<dyn loom_session::SessionStore> =
        Arc::new(FileSessionStore::new(dir.path().join("sessions")));
    let blobs: Arc<dyn loom_artifacts::BlobStore> = Arc::new(loom_testing::MemoryBlobStore::new());
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let registry = SubagentHostRegistry::new()
        .with_ownership(ownership.clone())
        .with_store(store.clone());
    let mut cfg = test_config();
    cfg.provider = Some("openai".to_string());
    cfg.model = Some("test-model".to_string());
    cfg.permission_mode = Some("default".to_string());
    let options = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_session_store(store.clone())
        .with_blob_store(blobs.clone())
        .without_extensions();
    let factory =
        app_server_factory_with_registry(ws.clone(), cfg, Some(provider), options, registry);
    let _ = BackendRequest::default();
    let server_config = ServerConfig::new(blobs)
        .with_store(store)
        .with_ownership(ownership)
        .with_capabilities(BackendCapabilities::default());
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let _server = tokio::spawn(async move { serve(read, write, server_config, factory).await });
    let mut client = Client::new(client_io);
    client.initialize().await;

    let session_id = client.call("session/create", json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    client
        .call("session/subscribe", json!({"session_id": session_id}))
        .await;
    client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "streaming_behavior": "follow_up",
                "content": [{"type": "text", "text": "run echo"}],
            }),
        )
        .await;

    // Wait for pending approval (which holds backend.lock()).
    let events = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        client.events_until(|params| {
            matches!(&params.event, SessionEvent::InteractionPending { .. })
        }),
    )
    .await
    .expect("expected pending approval for mutating command");
    let interaction = events
        .iter()
        .rev()
        .find_map(|params| match &params.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction.clone()),
            _ => None,
        })
        .expect("interaction_pending");
    let interaction_id = interaction.id.clone();

    // Mid-turn mode switch must complete immediately without blocking on backend.lock().
    let switched = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        client.call(
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "guarded"}),
        ),
    )
    .await
    .expect("session/set_permission_mode must not block on backend lock");
    assert_eq!(switched["mode"], json!("guarded"));

    // Resolve the approval so the turn finishes cleanly.
    client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "denied", "reason": "done"},
            }),
        )
        .await;
    let _ = client.until_agent_end().await;
}
