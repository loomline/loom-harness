use crate::common;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use crate::common::extension_ui::ExtensionUiCommand;
use crate::common::{TestEnv, create_session, prompt_params, spawn_server, spawn_server_with};
use async_trait::async_trait;
use loom_app_server::{
    BackendCapabilities, BackendFactory, BackendRequest, MethodGate, MethodOutcome, ServerConfig,
    SessionBackend, SteerSink,
};
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, LoomError, PermissionBroker,
};
use loom_protocol::SessionInfo;
use loom_protocol::results::ModelSummary;
use loom_protocol::ui_descriptors::{UiCspPolicy, UiResourceDeclaration, UiResourcePermission};
use loom_session::{FileSessionStore, SessionStore};
use serde_json::{Value, json};

fn extra_resource(extension: &str, path: &str) -> UiResourceDeclaration {
    let csp = UiCspPolicy {
        script_src: vec!["https://cdn.example.com".to_string()],
        ..UiCspPolicy::default()
    };
    UiResourceDeclaration {
        uri: format!("ui://{extension}/{path}"),
        extension: extension.to_string(),
        title: Some("Panel".to_string()),
        fallback_text: "panel fallback".to_string(),
        structured_content: Some(json!({"path": path})),
        csp,
        permissions: vec![UiResourcePermission::ReadSession],
    }
}

async fn initialize_ui(client: &mut common::TestClient) {
    let result = client
        .call(
            "initialize",
            json!({
                "client_info": {"name": "test-client", "version": "0.1.0"},
                "protocol_version": 1,
                "capabilities": {
                    "extension_ui": {
                        "slots": [],
                        "rich_ui": true,
                        "ui_resources": true
                    }
                }
            }),
        )
        .await;
    assert_eq!(result["protocol_version"], 1);
}

#[tokio::test]
async fn custom_method_gates_filter_advertisement_and_dispatch() {
    let env = TestEnv::new(vec![]);
    let caps = BackendCapabilities::default().with_host_capability("premium");
    let config = env
        .server_config()
        .with_capabilities(caps)
        .with_method_capability("custom/premium", "premium", |_state, request| async move {
            Ok(MethodOutcome::Result(json!({
                "echo": request.params.unwrap_or(Value::Null)
            })))
        })
        .with_gated_method(
            "custom/search_gated",
            MethodGate::predicate(|capabilities| capabilities.files_search),
            |_state, _request| async move { Ok(MethodOutcome::Result(json!({"ok": true}))) },
        );
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let initialized = client.initialize().await;
    let methods = initialized["capabilities"]["methods"]
        .as_array()
        .expect("methods");
    assert!(methods.iter().any(|method| method == "custom/premium"));
    assert!(methods.iter().any(|method| method == "custom/search_gated"));
    let echo = client.call("custom/premium", json!({"n": 1})).await;
    assert_eq!(echo, json!({"echo": {"n": 1}}));

    // Disabling the named capability hides and rejects the custom method.
    let env = TestEnv::new(vec![]);
    let config = env
        .server_config()
        .with_method_capability("custom/premium", "premium", |_state, _request| async move {
            Ok(MethodOutcome::Result(json!({"ok": true})))
        })
        .with_gated_method(
            "custom/search_gated",
            MethodGate::predicate(|capabilities| capabilities.files_search),
            |_state, _request| async move { Ok(MethodOutcome::Result(json!({"ok": true}))) },
        );
    let disabled = BackendCapabilities {
        files_search: false,
        ..BackendCapabilities::default()
    };
    let config = config.with_capabilities(disabled);
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let initialized = client.initialize().await;
    let methods = initialized["capabilities"]["methods"]
        .as_array()
        .expect("methods");
    assert!(!methods.iter().any(|method| method == "custom/premium"));
    assert!(!methods.iter().any(|method| method == "custom/search_gated"));
    let rejected = client.call_err("custom/premium", json!({})).await;
    assert_eq!(rejected["code"], -32601);
    let rejected = client.call_err("custom/search_gated", json!({})).await;
    assert_eq!(rejected["code"], -32601);
}

#[tokio::test]
async fn custom_permission_modes_are_advertised_and_fail_closed() {
    let env = TestEnv::new(vec![]);
    let capabilities = BackendCapabilities::default().with_permission_mode("review");
    let config = env.server_config().with_capabilities(capabilities);
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let initialized = client.initialize().await;
    let modes = initialized["capabilities"]["permission_modes"]
        .as_array()
        .expect("permission_modes");
    assert!(modes.iter().any(|mode| mode == "review"));
    assert!(modes.iter().any(|mode| mode == "default"));

    let session_id = create_session(&mut client).await;
    let accepted = client
        .call(
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "review"}),
        )
        .await;
    assert_eq!(accepted["mode"], "review");
    let rejected = client
        .call_err(
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "unadvertised"}),
        )
        .await;
    assert_eq!(rejected["code"], -32602);

    // A mode is rejected when the host did not advertise it even if the
    // backend could accept arbitrary strings.
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let rejected = client
        .call_err(
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "review"}),
        )
        .await;
    assert_eq!(rejected["code"], -32602);
}

#[tokio::test]
async fn api_version_reports_host_value_and_hides_extension_ui_without_extensions() {
    let env = TestEnv::new(vec![]);
    let config = env
        .server_config()
        .with_capabilities(BackendCapabilities::default().with_api_version(2));
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let initialized = client.initialize().await;
    assert_eq!(initialized["api_version"], 2);

    let env = TestEnv::new(vec![]);
    let caps = BackendCapabilities {
        extensions: false,
        ..BackendCapabilities::default()
    };
    let config = env.server_config().with_capabilities(caps);
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let initialized = client.initialize().await;
    assert_eq!(initialized["api_version"], 0);
    let methods = initialized["capabilities"]["methods"]
        .as_array()
        .expect("methods");
    assert!(
        !methods
            .iter()
            .any(|method| method == "extension/ui/resolve")
    );
    let session_id = create_session(&mut client).await;
    env.push_extension_ui(ExtensionUiCommand::ShowOnly {
        document: loom_protocol::UiDocument {
            title: None,
            body: vec![loom_protocol::UiNode::Text {
                text: "unavailable".into(),
                link: None,
            }],
            actions: Vec::new(),
        },
    });
    let error = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "ui"}),
        )
        .await;
    assert_eq!(
        error["data"]["details"]["reason"],
        "extension_ui_unsupported"
    );
}

#[tokio::test]
async fn session_info_metadata_flows_through_snapshots_and_state_changes() {
    let env = TestEnv::new(vec![]);
    let mut metadata = BTreeMap::new();
    metadata.insert("app".to_string(), json!({"kind": "assistant"}));
    let mut info = SessionInfo::default();
    info.metadata = metadata.clone();
    env.set_session_info(Some(info));
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        loaded["snapshot"]["info"]["metadata"]["app"]["kind"],
        "assistant"
    );
    let loaded_epoch = loaded["snapshot"]["log_epoch"].as_u64().unwrap();
    assert!(loaded_epoch > 0);

    let renamed = client
        .call(
            "session/set_name",
            json!({"session_id": session_id, "name": "named"}),
        )
        .await;
    assert_eq!(renamed["name"], "named");
    let event = client.next_event().await;
    assert_eq!(event.log_epoch, loaded_epoch);
    match event.event {
        loom_protocol::SessionEvent::StateChanged { info } => {
            assert_eq!(info.name.as_deref(), Some("named"));
            assert_eq!(info.metadata, metadata);
        }
        other => panic!("expected state_changed, got {other:?}"),
    }
}

#[tokio::test]
async fn ui_resources_are_session_scoped_and_cleared_on_reload_and_close() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    initialize_ui(&mut client).await;
    let session_a = create_session(&mut client).await;
    let session_b = create_session(&mut client).await;
    let resource_a = extra_resource("exta", "panel");
    let resource_b = extra_resource("extb", "panel");

    env.push_extension_ui(ExtensionUiCommand::DeclareResource {
        declaration: resource_a.clone(),
    });
    let declared = client
        .call(
            "command/run",
            json!({"session_id": session_a, "name": "ui"}),
        )
        .await;
    assert_eq!(
        declared["output"],
        format!("resource declared {}", resource_a.uri)
    );
    let loaded_a = client
        .call("session/load", json!({"session_id": session_a}))
        .await;
    assert_eq!(
        loaded_a["snapshot"]["ui_resources"],
        json!([serde_json::to_value(&resource_a).unwrap()])
    );
    let loaded_b = client
        .call("session/load", json!({"session_id": session_b}))
        .await;
    assert!(
        loaded_b["snapshot"].get("ui_resources").is_none(),
        "session A resource must not leak into session B: {loaded_b}"
    );

    // Session B can declare its own resource without affecting A.
    env.push_extension_ui(ExtensionUiCommand::DeclareResource {
        declaration: resource_b.clone(),
    });
    client
        .call(
            "command/run",
            json!({"session_id": session_b, "name": "ui"}),
        )
        .await;
    let loaded_a = client
        .call("session/load", json!({"session_id": session_a}))
        .await;
    assert_eq!(
        loaded_a["snapshot"]["ui_resources"],
        json!([serde_json::to_value(&resource_a).unwrap()])
    );
    let loaded_b = client
        .call("session/load", json!({"session_id": session_b}))
        .await;
    assert_eq!(
        loaded_b["snapshot"]["ui_resources"],
        json!([serde_json::to_value(&resource_b).unwrap()])
    );

    // Reloading extensions clears only the reloaded session's resources.
    env.set_extension_reload_result(true);
    client
        .call("extension/reload", json!({"session_id": session_a}))
        .await;
    let loaded_a = client
        .call("session/load", json!({"session_id": session_a}))
        .await;
    assert!(loaded_a["snapshot"].get("ui_resources").is_none());
    let loaded_b = client
        .call("session/load", json!({"session_id": session_b}))
        .await;
    assert_eq!(
        loaded_b["snapshot"]["ui_resources"],
        json!([serde_json::to_value(&resource_b).unwrap()])
    );

    // Declaring again then deleting clears the session resources.
    env.push_extension_ui(ExtensionUiCommand::DeclareResource {
        declaration: resource_a.clone(),
    });
    client
        .call(
            "command/run",
            json!({"session_id": session_a, "name": "ui"}),
        )
        .await;
    client
        .call("session/delete", json!({"session_id": session_a}))
        .await;
    client
        .call("session/delete", json!({"session_id": session_b}))
        .await;
    let rejoined_a = client
        .call_err("session/load", json!({"session_id": session_a}))
        .await;
    assert_eq!(rejoined_a["code"], -32002);
}

struct NormalizingBackend {
    session_id: String,
    store: Arc<dyn SessionStore>,
    model: Option<String>,
    info: SessionInfo,
}

struct NullSteer;

impl SteerSink for NullSteer {
    fn steer(&self, _input: AgentInput) -> bool {
        true
    }
}

#[async_trait]
impl SessionBackend for NormalizingBackend {
    fn session_id(&self) -> String {
        self.session_id.clone()
    }

    fn model(&self) -> Option<String> {
        self.model.clone()
    }

    fn store(&self) -> Arc<dyn SessionStore> {
        self.store.clone()
    }

    fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

    fn steering_handle(&self) -> Box<dyn SteerSink> {
        Box::new(NullSteer)
    }

    fn session_info(&self) -> SessionInfo {
        let mut info = self.info.clone();
        if info.model.is_none() {
            info.model = self.model.clone();
        }
        info
    }

    fn control_facet(&self) -> Option<&dyn loom_app_server::ControlFacet> {
        Some(self)
    }

    fn control_facet_mut(&mut self) -> Option<&mut dyn loom_app_server::ControlFacet> {
        Some(self)
    }

    async fn run_turn(
        &mut self,
        _input: AgentInput,
        _cancel: CancellationToken,
        on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
    ) -> Result<AgentEndReason, LoomError> {
        let mut emit = |event: AgentEvent| on_event(&event);
        emit(AgentEvent::AgentStart);
        emit(AgentEvent::TurnStart { turn: 0 });
        emit(AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        });
        Ok(AgentEndReason::Completed)
    }

    async fn compact(&mut self, _cancel: CancellationToken) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[async_trait]
impl loom_app_server::ControlFacet for NormalizingBackend {
    async fn set_model(&mut self, model: &str) -> Result<(), LoomError> {
        let effective = format!("effective:{model}");
        self.model = Some(effective.clone());
        self.info.model = Some(effective);
        Ok(())
    }

    async fn set_permission_mode(&mut self, mode: &str) -> Result<(), LoomError> {
        self.info.permission_mode = Some(format!("effective:{mode}"));
        Ok(())
    }

    async fn fork(&mut self, _from_entry_id: Option<String>) -> Result<(), LoomError> {
        Ok(())
    }

    fn models(&self) -> Vec<ModelSummary> {
        Vec::new()
    }
}

#[tokio::test]
async fn set_model_and_permission_mode_report_effective_backend_values() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("sessions");
    let factory_root = root.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(factory_root.clone()));
        let session_id = match &request.session_id {
            Some(id) => {
                store.load(id)?;
                id.clone()
            }
            None => store.create()?.id,
        };
        Ok(Box::new(NormalizingBackend {
            session_id,
            store,
            model: Some("initial".to_string()),
            info: SessionInfo::default(),
        }))
    });
    let config = ServerConfig::new(Arc::new(common::MemoryBlobStore::default()))
        .with_capabilities(BackendCapabilities::default().with_permission_mode("review"));
    let (server_io, client_io) = tokio::io::duplex(256 * 1024);
    let (reader, writer) = tokio::io::split(server_io);
    let handle =
        tokio::spawn(async move { loom_app_server::serve(reader, writer, config, factory).await });
    let mut client = common::TestClient::new(client_io);
    client.initialize().await;
    let created = client.call("session/create", json!({})).await;
    let session_id = created["session_id"].as_str().unwrap().to_string();
    let model = client
        .call(
            "session/set_model",
            json!({"session_id": session_id, "model": "requested"}),
        )
        .await;
    assert_eq!(model["model"], "effective:requested");
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["model"], "effective:requested");

    let mode = client
        .call(
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "review"}),
        )
        .await;
    assert_eq!(mode["mode"], "effective:review");
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        loaded["snapshot"]["info"]["permission_mode"],
        "effective:review"
    );
    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(3), handle).await;
}

#[tokio::test]
async fn shutdown_aborts_in_flight_request_handlers() {
    let env = TestEnv::new(vec![]);
    let config = env
        .server_config()
        .with_method("slow/wait", |_state, _request| async move {
            tokio::time::sleep(Duration::from_secs(30)).await;
            Ok(MethodOutcome::Result(json!(null)))
        });
    let (mut client, handle) = spawn_server_with(&env, config, 64 * 1024);
    client.initialize().await;
    client.request_id("slow/wait", json!({})).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(client);
    let outcome = tokio::time::timeout(Duration::from_secs(3), handle)
        .await
        .expect("serve must not wait for the long request")
        .expect("join");
    assert!(outcome.is_ok());
}

#[tokio::test]
async fn event_envelopes_carry_the_snapshot_log_epoch() {
    let env = TestEnv::new(vec![common::RunBehavior::Script(vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ])]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let epoch = loaded["snapshot"]["log_epoch"].as_u64().unwrap();
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hi", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;
    assert!(!events.is_empty());
    for event in events {
        assert_eq!(event.log_epoch, epoch);
    }

    // Recreating the runtime after unsubscribe resets the log epoch.
    client
        .call("session/unsubscribe", json!({"session_id": session_id}))
        .await;
    let reloaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_ne!(reloaded["snapshot"]["log_epoch"].as_u64().unwrap(), epoch);
}

#[tokio::test]
async fn permission_mode_ceiling_rejects_descriptor_mode_omitted_from_permission_modes() {
    use loom_protocol::params::{PermissionModeDescriptor, PermissionModeRisk};

    let env = TestEnv::new(vec![]);
    let caps = BackendCapabilities::default()
        .with_permission_modes(["default", "accept-edits", "guarded", "dont-ask"])
        .with_permission_mode_descriptors(vec![
            PermissionModeDescriptor {
                id: "default".to_string(),
                label: Some("Default".to_string()),
                risk: Some(PermissionModeRisk::Low),
                ..Default::default()
            },
            PermissionModeDescriptor {
                id: "bypass".to_string(),
                label: Some("Bypass".to_string()),
                risk: Some(PermissionModeRisk::High),
                aliases: vec!["turbo".to_string()],
                cycle_eligible: false,
                ..Default::default()
            },
        ]);
    let config = env.server_config().with_capabilities(caps);
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let initialized = client.initialize().await;
    let advertised = initialized["capabilities"]["permission_modes"]
        .as_array()
        .expect("permission_modes");
    assert!(!advertised.iter().any(|mode| mode == "bypass"));
    let session_id = create_session(&mut client).await;
    for mode in ["bypass", "turbo"] {
        let rejected = client
            .call_err(
                "session/set_permission_mode",
                json!({"session_id": session_id, "mode": mode}),
            )
            .await;
        assert_eq!(rejected["code"], -32602, "{mode}: {rejected}");
    }
}
