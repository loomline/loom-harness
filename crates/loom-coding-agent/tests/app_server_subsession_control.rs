//! Regression tests for parent-hosted `@child` DM prompt/steer and `/agents`
//! stop (cancel) on `delegate`-spawned children over the app-server protocol.

mod app_server_support;

use std::collections::VecDeque;
use std::path::Path;
use std::sync::{Arc, Mutex};

use app_server_support::{Client, ServerHandle, test_config};
use loom_app_server::{BackendFactory, ServerConfig, SessionOwnershipRegistry, serve};
use loom_coding_agent::app_server::{SubagentHostRegistry, app_server_factory_with_registry};
use loom_coding_agent::artifacts::FileBlobStore;
use loom_coding_agent::config::{Config, workspace_layout};
use loom_coding_agent::session::{SessionOptions, sessions_dir};
use loom_core::{ContentBlock, Message, ModelEvent, ModelProvider, ModelRequest, ModelStream};
use loom_protocol::methods;
use loom_session::{FileSessionStore, SessionStore};
use loom_subagent::{ChildSessionMode, ChildSessionSpec, SubagentDefinition};
use serde_json::json;
use tokio::sync::Notify;

#[derive(Clone)]
struct GatedProvider {
    turns: Arc<Mutex<VecDeque<Vec<ModelEvent>>>>,
    requests: Arc<Mutex<Vec<ModelRequest>>>,
    on_stream: Arc<Notify>,
    release: Arc<Notify>,
    gate_enabled: Arc<std::sync::atomic::AtomicBool>,
}

impl GatedProvider {
    fn new(
        turns: Vec<Vec<ModelEvent>>,
        on_stream: Arc<Notify>,
        release: Arc<Notify>,
        gate_enabled: Arc<std::sync::atomic::AtomicBool>,
    ) -> Self {
        Self {
            turns: Arc::new(Mutex::new(turns.into())),
            requests: Arc::new(Mutex::new(Vec::new())),
            on_stream,
            release,
            gate_enabled,
        }
    }

    fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

impl ModelProvider for GatedProvider {
    fn name(&self) -> &str {
        "gated"
    }

    fn stream(&self, request: ModelRequest) -> ModelStream {
        self.requests.lock().unwrap().push(request);
        let should_gate = self.gate_enabled.load(std::sync::atomic::Ordering::SeqCst);
        let events = self
            .turns
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| vec![ModelEvent::Message(Message::assistant_text("ok"))]);
        let on_stream = should_gate.then(|| self.on_stream.clone());
        let release = should_gate.then(|| self.release.clone());
        Box::pin(futures::stream::unfold(
            (events.into_iter(), on_stream, release),
            |(mut iter, on_stream, release)| async move {
                if let Some(notify) = on_stream {
                    notify.notify_one();
                }
                if let Some(gate) = release {
                    gate.notified().await;
                }
                iter.next().map(|event| (event, (iter, None, None)))
            },
        ))
    }
}

fn spawn_with_registry(
    workspace: &Path,
    config: Config,
    provider: Option<Arc<dyn ModelProvider>>,
    options: SessionOptions,
) -> (
    Client,
    ServerHandle,
    SubagentHostRegistry,
    Arc<SessionOwnershipRegistry>,
) {
    let layout = workspace_layout(workspace);
    let store: Arc<dyn SessionStore> = options
        .session_store
        .clone()
        .unwrap_or_else(|| Arc::new(FileSessionStore::new(sessions_dir(workspace))));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let registry = SubagentHostRegistry::new()
        .with_ownership(ownership.clone())
        .with_store(store.clone());
    let server_config = ServerConfig::new(Arc::new(FileBlobStore::for_layout(&layout)))
        .with_ownership(ownership.clone())
        .with_store(store.clone())
        .with_live_session_decorator(registry.live_session_decorator())
        .with_trigger_provider(registry.trigger_provider());
    let mut opts = options;
    opts.session_store = Some(store);
    let factory: BackendFactory = app_server_factory_with_registry(
        workspace.to_path_buf(),
        config,
        provider,
        opts,
        registry.clone(),
    );
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (read, write) = tokio::io::split(server_io);
    let handle = tokio::spawn(async move { serve(read, write, server_config, factory).await });
    (Client::new(client_io), handle, registry, ownership)
}

#[tokio::test]
async fn direct_message_steers_running_delegated_child_without_opening_child_tab() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let on_first = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gate_enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let provider = Arc::new(GatedProvider::new(
        vec![
            vec![ModelEvent::Message(Message::assistant_text("step-1"))],
            vec![ModelEvent::Message(Message::assistant_text("step-2"))],
        ],
        on_first.clone(),
        release.clone(),
        gate_enabled.clone(),
    ));
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, registry, ownership) =
        spawn_with_registry(&workspace, test_config(), Some(provider.clone()), options);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let host = registry.host_for_parent(&parent_id).unwrap();

    let mut def = SubagentDefinition::named("worker");
    def.tools = Some(vec!["read".to_string()]);
    let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
        .with_name("worker")
        .with_definition(def);
    let bg = host
        .delegate_background(spec, "initial task", false, None)
        .await
        .expect("delegate background");
    let child_id = bg.child_session_id;
    tokio::time::timeout(std::time::Duration::from_secs(5), on_first.notified())
        .await
        .expect("child turn should enter provider stream");

    // No child tab has been opened: standalone ownership must not hold child_id.
    assert!(ownership.get(&child_id).await.is_none());

    // Parent tab sends `@child` DM with explicit parent_session_id.
    let prompt_result = client
        .call(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "parent_session_id": parent_id,
                "content": [{"type": "text", "text": "steer-from-parent"}],
                "streaming_behavior": "steer"
            }),
        )
        .await;
    assert_eq!(prompt_result["queued"], true);
    assert!(
        ownership.get(&child_id).await.is_none(),
        "DM must not materialize a standalone child runtime"
    );

    gate_enabled.store(false, std::sync::atomic::Ordering::SeqCst);
    release.notify_waiters();

    // Wait for the delegated child to finish after processing the steer.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if host
            .runtime()
            .child_status(&child_id)
            .is_some_and(|s| !s.state.is_running())
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "child did not finish"
        );
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }

    let saw_steer = provider.requests().iter().any(|req| {
        req.messages.iter().any(|msg| {
            msg.content.iter().any(|block| {
                matches!(block, ContentBlock::Text { text } if text.contains("steer-from-parent"))
            })
        })
    });
    assert!(
        saw_steer,
        "delegated child must receive steered message: {:?}",
        provider.requests()
    );
}

#[tokio::test]
async fn cancel_stops_running_delegated_child_without_and_with_child_tab_open() {
    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let on_first = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gate_enabled = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let provider = Arc::new(GatedProvider::new(
        vec![],
        on_first.clone(),
        release.clone(),
        gate_enabled,
    ));
    let options = SessionOptions::new().with_config_dir(config_dir);
    let (mut client, _handle, registry, ownership) =
        spawn_with_registry(&workspace, test_config(), Some(provider), options);
    client.initialize().await;

    let parent_id = client.call(methods::SESSION_CREATE, json!({})).await["session_id"]
        .as_str()
        .unwrap()
        .to_string();
    let host = registry.host_for_parent(&parent_id).unwrap();

    let mut def = SubagentDefinition::named("worker");
    def.tools = Some(vec!["read".to_string()]);
    let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
        .with_name("worker")
        .with_definition(def.clone());
    let child_id = host
        .delegate_background(spec, "wait forever", false, None)
        .await
        .expect("delegate background")
        .child_session_id;
    tokio::time::timeout(std::time::Duration::from_secs(5), on_first.notified())
        .await
        .expect("child turn should enter provider stream");

    // Case 1: child tab is NOT open -> cancel from parent tab succeeds.
    assert!(ownership.get(&child_id).await.is_none());
    let cancel_result = client
        .call(
            methods::SESSION_CANCEL,
            json!({
                "session_id": child_id,
                "parent_session_id": parent_id
            }),
        )
        .await;
    assert_eq!(cancel_result["status"], "cancelling");
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        loom_subagent::ChildState::Interrupted
    );
    assert!(ownership.get(&child_id).await.is_none());

    // Case 2: child tab IS open while a delegated child run is active.
    let _ = client
        .call(methods::SESSION_SUBSCRIBE, json!({"session_id": child_id}))
        .await;
    assert!(ownership.get(&child_id).await.is_some());
    host.send_message(&child_id, "resume work")
        .expect("resume child");
    tokio::time::timeout(std::time::Duration::from_secs(5), on_first.notified())
        .await
        .expect("resumed child turn should enter provider stream");
    let cancel_open = client
        .call(
            methods::SESSION_CANCEL,
            json!({
                "session_id": child_id,
                "parent_session_id": parent_id
            }),
        )
        .await;
    assert_eq!(cancel_open["status"], "cancelling");
    assert_eq!(
        host.runtime().child_status(&child_id).unwrap().state,
        loom_subagent::ChildState::Interrupted
    );

    // Case 3: killed child rejects DM routed via parent_session_id with -32003.
    host.runtime()
        .stop_subtree_with_mode(&child_id, loom_subagent::StopMode::Kill)
        .expect("kill child");
    let killed_err = client
        .call_err(
            methods::SESSION_PROMPT,
            json!({
                "session_id": child_id,
                "parent_session_id": parent_id,
                "content": [{"type": "text", "text": "after-kill"}],
                "streaming_behavior": "steer"
            }),
        )
        .await;
    assert_eq!(killed_err["code"], -32003);
    assert_eq!(killed_err["data"]["details"]["reason"], "session_killed");
}

#[tokio::test]
async fn child_backend_exposes_provider_switches_provider_and_rejects_persisted_killed() {
    use loom_coding_agent::config::{ProviderModelConfig, ProviderSettings};
    use loom_session::EntryKind;

    let dir = tempfile::tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_dir = dir.path().join("cfg");
    std::fs::create_dir_all(&config_dir).unwrap();

    let model = ProviderModelConfig {
        id: "shared-model".to_string(),
        context_window: Some(32_000),
        max_output_tokens: Some(4_000),
        supports_images: Some(false),
        prompt_caching: Some(false),
        reasoning: Some(false),
        supports_tool_call: Some(true),
        pricing: None,
        ..Default::default()
    };
    let mut config = test_config();
    config.model = Some("shared-model".to_string());
    config.provider = Some("provider-a".to_string());
    config.providers.insert(
        "provider-a".to_string(),
        ProviderSettings {
            kind: "openai-compatible".to_string(),
            api: Some("openai-chat".to_string()),
            base_url: Some("http://127.0.0.1:1/a".to_string()),
            api_key_env: None,
            prompt_cache: None,
            cache_retention: None,
            request_flavor: None,
            compat: None,
            models: vec![model.clone()],
            ..Default::default()
        },
    );
    config.providers.insert(
        "provider-b".to_string(),
        ProviderSettings {
            kind: "openai-compatible".to_string(),
            api: Some("anthropic-messages".to_string()),
            base_url: Some("http://127.0.0.1:2/b".to_string()),
            api_key_env: None,
            prompt_cache: None,
            cache_retention: None,
            request_flavor: None,
            compat: None,
            models: vec![model],
            ..Default::default()
        },
    );

    let on_first = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let gate_enabled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let provider: Arc<dyn ModelProvider> = Arc::new(GatedProvider::new(
        vec![vec![ModelEvent::Message(Message::assistant_text("ok"))]],
        on_first,
        release,
        gate_enabled,
    ));
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(&workspace)));
    let ownership = Arc::new(SessionOwnershipRegistry::new());
    let registry = SubagentHostRegistry::new()
        .with_ownership(ownership.clone())
        .with_store(store.clone());
    let options = SessionOptions::new()
        .with_config_dir(config_dir.clone())
        .with_session_store(store.clone());
    let factory = app_server_factory_with_registry(
        workspace.clone(),
        config.clone(),
        Some(provider.clone()),
        options,
        registry.clone(),
    );

    let parent_backend = factory(loom_app_server::BackendRequest {
        session_id: None,
        model: None,
        cwd: None,
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .unwrap();
    let parent_id = parent_backend.session_id();
    let host = registry.host_for_parent(&parent_id).unwrap();

    let mut def = SubagentDefinition::named("worker");
    def.tools = Some(vec!["read".to_string()]);
    let spec = ChildSessionSpec::new(&parent_id, ChildSessionMode::Fresh)
        .with_name("worker")
        .with_definition(def);
    let child_id = host
        .delegate_background(spec, "initial", false, None)
        .await
        .expect("delegate")
        .child_session_id;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if host
            .runtime()
            .child_status(&child_id)
            .is_some_and(|s| !s.state.is_running())
        {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline, "child hung");
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // Seed explicit ModelChange with provider-a on the child session.
    store
        .append(
            &child_id,
            EntryKind::ModelChange {
                model: "shared-model".to_string(),
                provider: Some("provider-a".to_string()),
            },
        )
        .unwrap();

    let mut child_backend = factory(loom_app_server::BackendRequest {
        session_id: Some(child_id.clone()),
        model: None,
        cwd: None,
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .unwrap();
    assert_eq!(child_backend.model().as_deref(), Some("shared-model"));
    assert_eq!(child_backend.provider().as_deref(), Some("provider-a"));
    assert_eq!(
        child_backend.session_info().provider.as_deref(),
        Some("provider-a")
    );

    child_backend
        .control_facet_mut()
        .expect("control facet")
        .set_model_with_provider("shared-model", Some("provider-b"))
        .await
        .expect("child set_model_with_provider");
    assert_eq!(child_backend.model().as_deref(), Some("shared-model"));
    assert_eq!(child_backend.provider().as_deref(), Some("provider-b"));
    assert_eq!(
        child_backend.session_info().provider.as_deref(),
        Some("provider-b")
    );

    // Persisted killed status without live child entry in a reloaded host must
    // still fail closed in ChildModelSwitchHandle.
    drop(child_backend);
    drop(host);
    drop(parent_backend);
    drop(registry);
    store
        .append(
            &parent_id,
            EntryKind::Custom {
                namespace: Some("subagent".to_string()),
                data: json!({
                    "record": "status",
                    "child_session_id": child_id,
                    "status": "killed"
                }),
            },
        )
        .unwrap();
    let fresh_registry = SubagentHostRegistry::new()
        .with_ownership(Arc::new(SessionOwnershipRegistry::new()))
        .with_store(store.clone());
    let fresh_options = SessionOptions::new()
        .with_config_dir(config_dir)
        .with_session_store(store.clone());
    let fresh_factory = app_server_factory_with_registry(
        workspace,
        config,
        Some(provider),
        fresh_options,
        fresh_registry.clone(),
    );
    let _fresh_parent = fresh_factory(loom_app_server::BackendRequest {
        session_id: Some(parent_id.clone()),
        model: None,
        cwd: None,
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .unwrap();
    let fresh_child = fresh_factory(loom_app_server::BackendRequest {
        session_id: Some(child_id.clone()),
        model: None,
        cwd: None,
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .unwrap();
    let handle = fresh_child.model_switch_handle().unwrap();
    let err = handle
        .request_model_switch_with_provider("shared-model", Some("provider-a"))
        .unwrap_err();
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(|v| v.as_str()),
        Some("session_killed"),
        "expected persisted killed rejection, got {err:?}"
    );
}
