use super::*;
use loom_app_server::BackendRequest;
use std::sync::{Arc, Mutex};

use loom_core::{
    InteractionKind, PendingInteraction, PermissionDecision, PermissionMode, PermissionRequest,
    ToolAnnotations,
};
use loom_policy::PermissionRule;
use serde_json::json;
use tempfile::tempdir;

use crate::config::Config;
use crate::host::CodingApprovalRecorder;
use crate::session::{CodingSession, SessionOptions};

fn approval_request(tool: &str, arguments: serde_json::Value) -> PermissionRequest {
    PermissionRequest::new(
        "call-1",
        tool,
        arguments,
        PermissionMode::new("default"),
        false,
    )
}

#[test]
fn host_ui_descriptors_show_unconfigured_and_session_info_metadata() {
    let dir = tempdir().unwrap();
    let cfg_dir = dir.path().join("cfg");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::create_dir_all(&ws).unwrap();

    let cfg = Config::default();
    let catalog = crate::config::build_catalog(&cfg);
    let resolved = crate::config::resolve_model_with_env(&cfg, &catalog, &|_| None).unwrap();
    let options = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_api_key_store(Arc::new(loom_providers::MemoryApiKeyStore::new()))
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let session = CodingSession::builder(ws)
        .config(cfg)
        .resolved(resolved)
        .options(options)
        .build()
        .unwrap();
    let backend = CodingSessionBackend::new(session);

    let descriptors = host_ui_descriptors(backend.session());
    let model_desc = descriptors
        .iter()
        .find(|d| d.id == "model")
        .expect("model descriptor");
    assert_eq!(model_desc.text, "unconfigured (run /setup)");

    let info = backend.session_info();
    assert_eq!(
        info.provider.as_deref(),
        Some(loom_runtime::UNCONFIGURED_PROVIDER_NAME)
    );
    assert_eq!(
        info.metadata.get("active_provider"),
        Some(&json!(loom_runtime::UNCONFIGURED_PROVIDER_NAME))
    );
    assert_eq!(info.metadata.get("trust_project"), Some(&json!(false)));

    // A configured session with trust enabled emits the model name and metadata.
    let keys = Arc::new(loom_providers::MemoryApiKeyStore::new());
    keys.insert("TEST_KEY", "sk-live");
    let mut cfg2 = Config {
        provider: Some("custom".to_string()),
        model: Some("configured-model".to_string()),
        trust_project: true,
        ..Config::default()
    };
    cfg2.providers.insert(
        "custom".to_string(),
        crate::config::ProviderSettings {
            kind: "openai-compatible".to_string(),
            base_url: Some("https://api.example.com/v1".to_string()),
            api_key_env: Some("TEST_KEY".to_string()),
            ..Default::default()
        },
    );
    let catalog2 = crate::config::build_catalog(&cfg2);
    let resolved2 = crate::config::resolve_model_with_env(&cfg2, &catalog2, &|_| None).unwrap();
    let options2 = SessionOptions::new()
        .with_config_dir(&cfg_dir)
        .with_api_key_store(keys)
        .with_allow_unconfigured_provider(true)
        .without_extensions();
    let session2 = CodingSession::builder(dir.path().join("ws2"))
        .config(cfg2)
        .resolved(resolved2)
        .options(options2)
        .build()
        .unwrap();
    let backend2 = CodingSessionBackend::new(session2);
    let descriptors2 = host_ui_descriptors(backend2.session());
    let model_desc2 = descriptors2
        .iter()
        .find(|d| d.id == "model")
        .expect("model descriptor");
    assert_eq!(model_desc2.text, "configured-model");
    let info2 = backend2.session_info();
    assert_eq!(info2.provider.as_deref(), Some("custom"));
    assert_eq!(
        info2.metadata.get("active_provider"),
        Some(&json!("custom"))
    );
    assert_eq!(info2.metadata.get("trust_project"), Some(&json!(true)));
}

#[test]
fn recorder_persists_rule_queues_it_and_matches_requests() {
    let dir = tempdir().unwrap();
    let config_path = dir.path().join("nested").join("config.toml");
    let pending_rules = Arc::new(Mutex::new(Vec::new()));
    let recorder = CodingApprovalRecorder::new(config_path.clone(), pending_rules.clone());
    let interaction = PendingInteraction::tool_approval(
        "int-1",
        "call-1",
        "write",
        json!({"path": "src/a.rs"}),
        None,
    )
    .with_tool_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    let matcher = recorder.remember_tool_approval(&interaction).unwrap();
    assert!(matcher.matches(&approval_request("write", json!({"path": "./src/a.rs"}))));
    assert!(!matcher.matches(&approval_request("write", json!({"path": "src/b.rs"}))));
    assert!(!matcher.matches(&approval_request("read", json!({"path": "src/a.rs"}))));

    let rule = PermissionRule::new("write", PermissionDecision::allow())
        .with_path("src/a.rs")
        .with_source(loom_policy::RuleSource::Grant);
    assert_eq!(*pending_rules.lock().unwrap(), vec![rule.clone()]);
    let persisted = Config::load_file(&config_path).unwrap().unwrap();
    assert_eq!(persisted.permissions.rules.len(), 1);
    assert_eq!(persisted.permissions.rules[0].action, "allow");
    assert_eq!(persisted.permissions.rules[0].tool, "write");
    assert_eq!(
        persisted.permissions.rules[0].path.as_deref(),
        Some("src/a.rs")
    );

    // Repeating the same approval does not duplicate the queued or
    // persisted rule.
    recorder.remember_tool_approval(&interaction).unwrap();
    assert_eq!(*pending_rules.lock().unwrap(), vec![rule]);
    let persisted = Config::load_file(&config_path).unwrap().unwrap();
    assert_eq!(persisted.permissions.rules.len(), 1);
}

#[test]
fn recorder_failure_does_not_queue_rule() {
    let dir = tempdir().unwrap();
    let blocker = dir.path().join("blocker");
    std::fs::write(&blocker, "not a directory").unwrap();
    let pending_rules = Arc::new(Mutex::new(Vec::new()));
    let recorder = CodingApprovalRecorder::new(blocker.join("config.toml"), pending_rules.clone());
    let interaction = PendingInteraction::tool_approval(
        "int-1",
        "call-1",
        "bash",
        json!({"command": "ls"}),
        None,
    )
    .with_tool_annotations(ToolAnnotations::default().with_shell_command_arg("command"));
    let error = recorder
        .remember_tool_approval(&interaction)
        .err()
        .expect("recorder error");
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(pending_rules.lock().unwrap().is_empty());
}

#[test]
fn recorder_rejects_non_tool_interactions() {
    let dir = tempdir().unwrap();
    let recorder = CodingApprovalRecorder::new(
        dir.path().join("config.toml"),
        Arc::new(Mutex::new(Vec::new())),
    );
    let interaction = PendingInteraction::user_input("int-1", "which file?");
    let error = recorder
        .remember_tool_approval(&interaction)
        .err()
        .expect("recorder error");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(!dir.path().join("config.toml").exists());
}

#[test]
fn session_applies_pending_approval_rules_once() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        crate::config::ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![]));
    let session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .build()
        .unwrap();
    let rule = PermissionRule::new("write", PermissionDecision::allow())
        .with_path("src/a.rs")
        .with_source(loom_policy::RuleSource::Grant);
    session
        .pending_approval_rules()
        .lock()
        .unwrap()
        .push(rule.clone());
    let mut session = session;
    assert_eq!(session.apply_pending_approval_rules(), 1);
    assert!(session.permission_rules().contains(&rule));
    assert_eq!(session.apply_pending_approval_rules(), 0);
    session
        .pending_approval_rules()
        .lock()
        .unwrap()
        .push(rule.clone());
    assert_eq!(session.apply_pending_approval_rules(), 0);
    assert_eq!(
        session
            .permission_rules()
            .iter()
            .filter(|existing| **existing == rule)
            .count(),
        1
    );
}

#[tokio::test]
async fn backend_approval_recorder_drains_before_turns_and_wake_turns() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config_path = dir.path().join("config.toml");
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        permission_mode: Some("default".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        crate::config::ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![
        vec![loom_core::ModelEvent::Message(
            loom_core::Message::assistant_text("turn"),
        )],
        vec![loom_core::ModelEvent::Message(
            loom_core::Message::assistant_text("wake"),
        )],
    ]));
    let options = SessionOptions::new().with_config_dir(dir.path().join("config"));
    let mut session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .options(options)
        .build()
        .unwrap();
    session.set_user_config_path(config_path.clone());
    let mut backend = CodingSessionBackend::new(session);
    let recorder = backend.approval_recorder().expect("recorder");
    let interaction = PendingInteraction::tool_approval(
        "int-1",
        "call-1",
        "write",
        json!({"path": "src/a.rs"}),
        None,
    )
    .with_tool_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    recorder.remember_tool_approval(&interaction).unwrap();

    let mut events = Vec::new();
    backend
        .run_turn(
            AgentInput::text("hello"),
            CancellationToken::new(),
            &mut |event| events.push(event.clone()),
        )
        .await
        .unwrap();
    let rule = PermissionRule::new("write", PermissionDecision::allow())
        .with_path("src/a.rs")
        .with_source(loom_policy::RuleSource::Grant);
    assert!(
        backend.session().permission_rules().contains(&rule),
        "approval rules must apply through the live policy immediately"
    );
    let layout =
        crate::config::workspace_layout_with_config_dir(&workspace, &dir.path().join("config"));
    let grant_path = layout.state_dir().join("grants.json");
    let grant_store = loom_runtime::FileGrantStore::new(&grant_path);
    let persisted = loom_runtime::GrantStore::load_rules(&grant_store).unwrap();
    assert!(
        persisted.contains(&rule),
        "persistent approval must be stored in the project grant store: {persisted:?}"
    );

    let interaction2 = PendingInteraction::tool_approval(
        "int-2",
        "call-2",
        "edit",
        json!({"path": "src/b.rs"}),
        None,
    )
    .with_tool_annotations(ToolAnnotations::default().with_file_edit_hint(true));
    recorder.remember_tool_approval(&interaction2).unwrap();
    backend
        .run_wake_turn(
            AgentInput::text("wake"),
            CancellationToken::new(),
            &mut |event| events.push(event.clone()),
        )
        .await
        .unwrap();
    let edit_rule = PermissionRule::new("edit", PermissionDecision::allow())
        .with_path("src/b.rs")
        .with_source(loom_policy::RuleSource::Grant);
    assert!(
        backend.session().permission_rules().contains(&edit_rule),
        "approval rules must apply through the live policy immediately"
    );
    let persisted = loom_runtime::GrantStore::load_rules(&grant_store).unwrap();
    assert!(persisted.contains(&edit_rule), "{persisted:?}");
    assert!(matches!(
        interaction.kind,
        InteractionKind::ToolApproval { .. }
    ));
}

#[tokio::test]
async fn backend_propagates_wake_notifier_and_child_event_sinks_to_notifications() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        crate::config::ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![]));
    let options = SessionOptions::new().with_config_dir(dir.path().join("config"));
    let session = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider)
        .options(options)
        .build()
        .unwrap();
    let mut backend = CodingSessionBackend::new(session);

    let wake_hits = Arc::new(AtomicUsize::new(0));
    let wake_counter = wake_hits.clone();
    backend.set_wake_notifier(Arc::new(move || {
        wake_counter.fetch_add(1, Ordering::SeqCst);
    }));
    let child_hits = Arc::new(Mutex::new(Vec::new()));
    let child_sink_hits = child_hits.clone();
    backend.set_child_event_sink(Arc::new(move |child_id, _event| {
        child_sink_hits.lock().unwrap().push(child_id);
    }));
    let serializer_hits = Arc::new(AtomicUsize::new(0));
    struct CountingSerializer(Arc<AtomicUsize>);
    impl loom_app_server::ChildEventSerializer for CountingSerializer {
        fn serialize(&self, run: &mut dyn FnMut()) {
            self.0.fetch_add(1, Ordering::SeqCst);
            run();
        }
    }
    backend.set_child_event_serializer(Arc::new(CountingSerializer(serializer_hits.clone())));

    let session_id = backend.session().session_id().to_string();
    let notifications = backend.session().notifications().clone();
    notifications
        .deliver(
            &session_id,
            loom_session::SubagentNotificationKind::Completed,
            "child-1",
            None,
            "done",
        )
        .unwrap();
    assert_eq!(wake_hits.load(Ordering::SeqCst), 1);
    notifications.emit_child_event("child-1", &AgentEvent::AgentStart);
    assert_eq!(*child_hits.lock().unwrap(), vec!["child-1".to_string()]);
    notifications.serialize_child_event(|| {});
    assert_eq!(serializer_hits.load(Ordering::SeqCst), 1);
}

#[test]
fn factory_validates_requested_cwd_against_workspace() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    let other = dir.path().join("elsewhere");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::create_dir_all(&other).unwrap();
    let mut config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    config.models.insert(
        "test-model".to_string(),
        crate::config::ModelOverride {
            provider: Some("openai".to_string()),
            context_window: None,
            max_output_tokens: None,
            ..Default::default()
        },
    );
    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![]));
    let factory = app_server_factory(workspace.clone(), config, Some(provider));
    let error = factory(BackendRequest {
        session_id: None,
        model: None,
        cwd: Some(other.to_string_lossy().into_owned()),
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .err()
    .expect("cwd outside workspace must be rejected");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("does not match"),
        "{}",
        error.message
    );
    let backend = factory(BackendRequest {
        session_id: None,
        model: None,
        cwd: Some(workspace.to_string_lossy().into_owned()),
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .expect("matching cwd is accepted");
    drop(backend);
}

#[tokio::test]
async fn factory_provider_override_and_switch_handle_ignore_env_hijack_on_prefixed_models() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();

    let keys = loom_providers::MemoryApiKeyStore::new();
    keys.insert("OPENAI_API_KEY", "o-key");
    keys.insert("ANTHROPIC_API_KEY", "a-key");
    keys.insert("LOOM_PROVIDER", "openai");
    keys.insert("LOOM_MODEL", "claude-sonnet-4-5");

    let config = Config {
        model: Some("gpt-4o".to_string()),
        provider: Some("openai".to_string()),
        ..Config::default()
    };
    let options = crate::session::SessionOptions::new()
        .with_session_store(Arc::new(loom_testing::MemorySessionStore::new()))
        .with_blob_store(Arc::new(loom_testing::MemoryBlobStore::new()))
        .with_api_key_store(Arc::new(keys))
        .without_extensions();

    let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![]));
    let factory =
        app_server_factory_with_options(workspace.clone(), config, Some(provider), options);
    let mut backend = factory(BackendRequest {
        session_id: None,
        model: Some("openai-responses/gpt-4o".to_string()),
        cwd: Some(workspace.to_string_lossy().into_owned()),
        profile: None,
        capabilities: loom_app_server::BackendCapabilities::default(),
    })
    .expect("prefixed request.model with provider_override must resolve");
    assert_eq!(backend.model().as_deref(), Some("gpt-4o"));

    // Idle set_model accepts prefixed model and rejects mismatched provider/model.
    backend
        .control_facet_mut()
        .expect("control facet")
        .set_model("openai-responses/gpt-4o-mini")
        .await
        .expect("idle set_model accepts openai-responses/gpt-4o-mini");
    assert_eq!(backend.model().as_deref(), Some("gpt-4o-mini"));
    let err = backend
        .control_facet_mut()
        .expect("control facet")
        .set_model("anthropic/gpt-4o")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);

    // Mid-turn handle switches without env hijack and normalizes bare model id.
    let handle = backend
        .model_switch_handle()
        .expect("coding backend exposes ParentModelSwitchHandle");
    let outcome = handle
        .request_model_switch("openai-responses/gpt-4o")
        .expect("handle switch accepts openai-responses/gpt-4o");
    match outcome {
        loom_app_server::ModelSwitchOutcome::Applied {
            model, provider, ..
        }
        | loom_app_server::ModelSwitchOutcome::Queued { model, provider } => {
            assert_eq!(model, "gpt-4o");
            assert_eq!(provider.as_deref(), Some("openai-responses"));
        }
    }
    let err = handle.request_model_switch("anthropic/gpt-4o").unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);

    assert!(backend.permission_mode_switch_handle().is_some());
    assert!(backend.extension_facet().is_some());
    assert!(backend.command_facet().is_some());
    assert!(backend.ui_facet().is_some());
    assert!(backend.control_facet().is_some());
    let rpc_err = backend
        .extension_facet_mut()
        .expect("extension facet")
        .call_extension_rpc("ext/missing/ping", json!({}))
        .await
        .unwrap_err();
    assert_eq!(rpc_err.kind, ErrorKind::NotFound);
    assert_eq!(
        rpc_err
            .details
            .as_ref()
            .and_then(|d| d.get("reason"))
            .and_then(serde_json::Value::as_str),
        Some(loom_app_server::REASON_METHOD_NOT_FOUND)
    );
}
