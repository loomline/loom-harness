mod common;

use common::{
    RunBehavior, TestEnv, create_session, prompt_params, spawn_server, spawn_server_with,
};
use loom_core::{ErrorKind, LoomError};
use loom_protocol::SessionEvent;
use loom_protocol::results::{
    CommandInfo, CommandKind, CommandOutputAction, CommandRunResult, ExtensionInfo,
};
use serde_json::json;

fn sample_commands() -> Vec<CommandInfo> {
    vec![
        CommandInfo {
            name: "review".into(),
            description: "Review the working tree".into(),
            kind: CommandKind::Extension,
            source: Some("review-ext".into()),
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
        },
        CommandInfo {
            name: "init".into(),
            description: "Initialize the workspace".into(),
            kind: CommandKind::Template,
            source: None,
            argument_hint: Some("$1".into()),
            output_action: CommandOutputAction::SubmitToModel,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
        },
        CommandInfo {
            name: "rust-skill".into(),
            description: "Rust helper".into(),
            kind: CommandKind::Skill,
            source: Some("skills/rust".into()),
            argument_hint: None,
            output_action: CommandOutputAction::SubmitToModel,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: vec!["rust".into()],
        },
    ]
}

#[tokio::test]
async fn command_list_returns_backend_commands() {
    let env = TestEnv::new(vec![]);
    env.set_commands(sample_commands());
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let result = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    let commands = result["commands"].as_array().expect("commands array");
    assert_eq!(commands.len(), 3);
    assert_eq!(commands[0]["name"], "review");
    assert_eq!(commands[0]["description"], "Review the working tree");
    assert_eq!(commands[0]["kind"], "extension");
    assert_eq!(commands[0]["source"], "review-ext");
    assert!(commands[0].get("argument_hint").is_none());
    assert_eq!(commands[1]["kind"], "template");
    assert_eq!(commands[1]["argument_hint"], "$1");
    assert!(commands[1].get("source").is_none());
    assert_eq!(commands[2]["kind"], "skill");
    assert_eq!(commands[2]["source"], "skills/rust");
}

#[tokio::test]
async fn command_list_loads_session_on_demand() {
    let env = TestEnv::new(vec![]);
    env.set_commands(sample_commands());
    let (mut first, first_handle) = spawn_server(&env);
    first.initialize().await;
    let session_id = create_session(&mut first).await;
    drop(first);
    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), first_handle).await;

    // A fresh connection has no registered runtime for the persisted session
    // and must load it through the backend factory.
    let (mut second, _handle) = spawn_server(&env);
    second.initialize().await;
    let result = second
        .call("command/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(result["commands"].as_array().unwrap().len(), 3);

    let missing = second
        .call_err("command/list", json!({"session_id": "missing"}))
        .await;
    assert_eq!(missing["code"], -32002);
}

#[tokio::test]
async fn command_run_returns_output_and_records_arguments() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "review", "arguments": "--staged"}),
        )
        .await;
    assert_eq!(
        result,
        json!({"output": "ran review --staged", "output_action": "display"})
    );
    assert_eq!(
        env.command_runs(),
        vec![(
            session_id.clone(),
            "review".to_string(),
            "--staged".to_string()
        )]
    );

    // Omitted arguments default to the empty string.
    let result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "init"}),
        )
        .await;
    assert_eq!(result["output"], "ran init ");
    assert_eq!(
        env.command_runs().last().unwrap().clone(),
        (session_id.clone(), "init".to_string(), String::new())
    );

    env.push_command_result(Ok("custom output".into()));
    let result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "custom", "arguments": ""}),
        )
        .await;
    assert_eq!(result["output"], "custom output");
}

#[tokio::test]
async fn command_run_rejects_bad_input_and_maps_backend_errors() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let empty = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "  ", "arguments": ""}),
        )
        .await;
    assert_eq!(empty["code"], -32602);
    assert_eq!(empty["message"], "name must not be empty");

    let missing_session = client
        .call_err(
            "command/run",
            json!({"session_id": "missing", "name": "review"}),
        )
        .await;
    assert_eq!(missing_session["code"], -32002);

    env.push_command_result(Err(LoomError::new(
        ErrorKind::NotFound,
        "unknown command: nope",
    )));
    let unknown = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "nope", "arguments": ""}),
        )
        .await;
    assert_eq!(unknown["code"], -32002);
    assert_eq!(unknown["message"], "unknown command: nope");
    assert_eq!(unknown["data"]["kind"], "not_found");

    env.push_command_result(Err(LoomError::new(
        ErrorKind::InvalidRequest,
        "command requires an argument",
    )));
    let invalid = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "broken"}),
        )
        .await;
    assert_eq!(invalid["code"], -32602);
    assert_eq!(invalid["data"]["kind"], "invalid_request");
}

#[tokio::test]
async fn command_and_extension_mutations_reject_while_compacting() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let started = std::sync::Arc::new(tokio::sync::Notify::new());
    let release = std::sync::Arc::new(tokio::sync::Notify::new());
    env.set_compact_gate(started.clone(), release.clone());

    let compact_id = client
        .request_id("session/compact", json!({"session_id": session_id}))
        .await;
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("compaction started");

    let busy_command = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        client.call_err(
            "command/run",
            json!({"session_id": session_id, "name": "review"}),
        ),
    )
    .await
    .expect("command/run must reject instead of waiting on the compaction lock");
    assert_eq!(busy_command["code"], -32003);
    assert!(env.command_runs().is_empty());
    let busy_reload = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        client.call_err("extension/reload", json!({"session_id": session_id})),
    )
    .await
    .expect("extension/reload must reject instead of waiting on the compaction lock");
    assert_eq!(busy_reload["code"], -32003);
    assert_eq!(env.extension_reloads(), 0);
    let busy_plan = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        client.call_err(
            "session/plan",
            json!({"session_id": session_id, "active": true}),
        ),
    )
    .await
    .expect("session/plan must reject instead of waiting on the compaction lock");
    assert_eq!(busy_plan["code"], -32003);

    release.notify_one();
    let compacted = client.wait_response(compact_id).await.unwrap();
    assert_eq!(compacted["status"], "compacted");
    // Drain the compaction events so the response/event stream stays aligned.
    client
        .events_until(|params| {
            matches!(
                params.event,
                loom_protocol::SessionEvent::CompactionEnd { .. }
            )
        })
        .await;
}

#[tokio::test]
async fn command_run_requires_idle_session() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    env.push_behavior(RunBehavior::WaitCancel);
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "wait", "follow_up"),
        )
        .await;
    let _ = client.next_event().await;

    let busy = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "review"}),
        )
        .await;
    assert_eq!(busy["code"], -32003);
    assert!(env.command_runs().is_empty());

    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "cancelling");
    client.until_agent_end().await;

    let result = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "review", "arguments": "now"}),
        )
        .await;
    assert_eq!(result["output"], "ran review now");
}

#[tokio::test]
async fn extension_list_returns_generation_and_entries() {
    let env = TestEnv::new(vec![]);
    env.set_extensions(
        4,
        vec![
            ExtensionInfo {
                name: "review-ext".into(),
                version: "0.2.0".into(),
                source: Some("review-ext/manifest.toml".into()),
                api_version: Some("1".into()),
                capabilities: vec!["tool:review".into()],
                errors: vec![],
            },
            ExtensionInfo {
                name: "broken".into(),
                version: String::new(),
                source: None,
                api_version: None,
                capabilities: vec![],
                errors: vec!["missing manifest".into()],
            },
        ],
    );
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let result = client
        .call("extension/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(result["generation"], 4);
    let extensions = result["extensions"].as_array().expect("extensions array");
    assert_eq!(extensions.len(), 2);
    assert_eq!(extensions[0]["name"], "review-ext");
    assert_eq!(extensions[0]["version"], "0.2.0");
    assert_eq!(extensions[0]["source"], "review-ext/manifest.toml");
    assert_eq!(extensions[0]["api_version"], "1");
    assert_eq!(extensions[0]["capabilities"], json!(["tool:review"]));
    assert_eq!(extensions[0]["errors"], json!([]));
    assert_eq!(extensions[1]["name"], "broken");
    assert_eq!(extensions[1]["errors"], json!(["missing manifest"]));
    assert!(extensions[1].get("source").is_none());
    assert!(extensions[1].get("api_version").is_none());

    let missing = client
        .call_err("extension/list", json!({"session_id": "missing"}))
        .await;
    assert_eq!(missing["code"], -32002);
}

#[tokio::test]
async fn empty_command_and_extension_listings_serialize_stably() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let empty = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(empty, json!({"commands": []}));
    let listed = client
        .call("extension/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(listed, json!({"generation": 0, "extensions": []}));

    let bad_params = client.call_err("command/list", json!({})).await;
    assert_eq!(bad_params["code"], -32602);
    let bad_run = client
        .call_err("command/run", json!({"session_id": session_id}))
        .await;
    assert_eq!(bad_run["code"], -32602);
    let bad_extensions = client.call_err("extension/list", json!({})).await;
    assert_eq!(bad_extensions["code"], -32602);
}

#[tokio::test]
async fn extension_reload_calls_backend_and_requires_idle_session() {
    let env = TestEnv::new(vec![]);
    env.set_extension_reload_result(true);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let reloaded = client
        .call("extension/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(reloaded, json!({"reloaded": true}));
    assert_eq!(env.extension_reloads(), 1);

    env.set_extension_reload_result(false);
    env.push_behavior(RunBehavior::WaitCancel);
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "wait", "follow_up"),
        )
        .await;
    let _ = client.next_event().await;
    let busy = client
        .call_err("extension/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(busy["code"], -32003);
    assert_eq!(env.extension_reloads(), 1);

    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "cancelling");
    client.until_agent_end().await;

    let reloaded = client
        .call("extension/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(reloaded, json!({"reloaded": false}));
    assert_eq!(env.extension_reloads(), 2);

    let missing = client
        .call_err("extension/reload", json!({"session_id": "missing"}))
        .await;
    assert_eq!(missing["code"], -32002);
    let bad = client.call_err("extension/reload", json!({})).await;
    assert_eq!(bad["code"], -32602);
}

#[tokio::test]
async fn command_run_returns_descriptor_and_output_action_and_emits_transient_commands_changed() {
    let env = TestEnv::new(vec![]);
    let commands = sample_commands();
    env.set_commands(commands.clone());
    env.push_command_run_result(Ok(CommandRunResult {
        output: "expanded skill body".into(),
        command: Some(commands[2].clone()),
        output_action: CommandOutputAction::SubmitToModel,
    }));
    env.set_commands_changed(true);

    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let run = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "rust", "arguments": "src"}),
        )
        .await;
    assert_eq!(run["output"], "expanded skill body");
    assert_eq!(run["output_action"], "submit_to_model");
    assert_eq!(run["command"]["name"], "rust-skill");
    assert_eq!(run["command"]["aliases"], json!(["rust"]));

    // CommandsChanged is transient: seq stays at 0 (durable cursor did not advance).
    let event = client.next_event().await;
    assert_eq!(event.event, SessionEvent::CommandsChanged);
    assert_eq!(event.seq, 0);

    // extension/reload also emits transient CommandsChanged when backend flags a change.
    env.set_extension_reload_result(true);
    env.set_commands_changed(true);
    let reloaded = client
        .call("extension/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(reloaded["reloaded"], true);
    let event = client.next_event().await;
    assert_eq!(event.event, SessionEvent::CommandsChanged);
    assert_eq!(event.seq, 0);

    // Turn completion emits transient CommandsChanged when backend flags a change.
    env.push_behavior(RunBehavior::Script(vec![
        loom_core::AgentEvent::AgentStart,
        loom_core::AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed,
        },
    ]));
    env.set_commands_changed(true);
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "trigger turn", "follow_up"),
        )
        .await;
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::CommandsChanged))
        .await;
    let changed = events.last().expect("commands_changed event");
    assert_eq!(changed.event, SessionEvent::CommandsChanged);
    let max_durable_seq = events
        .iter()
        .filter(|params| !params.event.is_transient())
        .map(|params| params.seq)
        .max()
        .unwrap_or(0);
    assert_eq!(
        changed.seq, max_durable_seq,
        "transient CommandsChanged must carry current durable seq without advancing it"
    );
}

#[tokio::test]
async fn command_run_error_still_refreshes_commands_and_emits_commands_changed_when_flagged() {
    let env = TestEnv::new(vec![]);
    let commands = sample_commands();
    env.set_commands(vec![commands[0].clone()]);

    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    // Seed initial cached commands.
    let initial = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(initial["commands"].as_array().unwrap().len(), 1);

    // Simulate a pre-command reload adding commands before command/run returns NotFound.
    env.set_commands(commands.clone());
    env.set_commands_changed(true);
    env.push_command_run_result(Err(LoomError::new(
        ErrorKind::NotFound,
        "unknown command: nope",
    )));

    let err = client
        .call_err(
            "command/run",
            json!({"session_id": session_id, "name": "nope", "arguments": ""}),
        )
        .await;
    assert_eq!(err["code"], -32002);

    let event = client.next_event().await;
    assert_eq!(event.event, SessionEvent::CommandsChanged);
    assert_eq!(event.seq, 0);

    let refreshed = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(refreshed["commands"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn resource_reload_works_without_extensions_enforces_idle_and_emits_commands_changed() {
    let env = TestEnv::new(vec![]);
    let commands = sample_commands();
    env.set_commands(vec![commands[0].clone()]);

    let mut config = env.server_config();
    config.capabilities.extensions = false;
    let (mut client, _handle) = spawn_server_with(&env, config, 64 * 1024);
    let init = client.initialize().await;
    let methods: Vec<&str> = init["capabilities"]["methods"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect();
    assert!(methods.contains(&"resource/reload"));
    assert!(!methods.contains(&"extension/reload"));

    let session_id = create_session(&mut client).await;

    // Seed initial commands cache.
    let initial = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(initial["commands"].as_array().unwrap().len(), 1);

    // Push a resource reload result that adds a skill and changes commands,
    // while also setting the backend's commands_changed flag so we verify the
    // handler unconditionally drains take_commands_changed() without leaving a
    // stale flag for the next command/turn.
    env.set_commands(commands.clone());
    env.set_commands_changed(true);
    env.push_resource_reload_result(Ok(loom_protocol::ResourceReloadResult {
        added: vec!["rust-skill".into()],
        updated: Vec::new(),
        removed: Vec::new(),
        invalid: Vec::new(),
        generation: 2,
        diagnostics: Vec::new(),
        model_index_changed: true,
        commands_changed: true,
    }));

    let reloaded = client
        .call("resource/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(reloaded["added"], json!(["rust-skill"]));
    assert_eq!(reloaded["generation"], 2);
    assert_eq!(reloaded["model_index_changed"], true);
    assert_eq!(reloaded["commands_changed"], true);
    assert_eq!(env.resource_reloads(), 1);

    let event = client.next_event().await;
    assert_eq!(event.event, SessionEvent::CommandsChanged);
    assert_eq!(event.seq, 0);

    // Follow-up command/run and turn must NOT emit a duplicate CommandsChanged.
    let _run = client
        .call(
            "command/run",
            json!({"session_id": session_id, "name": "review", "arguments": ""}),
        )
        .await;
    env.push_behavior(RunBehavior::Script(vec![
        loom_core::AgentEvent::AgentStart,
        loom_core::AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed,
        },
    ]));
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "after reload", "follow_up"),
        )
        .await;
    let turn_events = client.until_agent_end().await;
    assert!(
        !turn_events
            .iter()
            .any(|params| matches!(params.event, SessionEvent::CommandsChanged)),
        "drained backend flag must not emit duplicate CommandsChanged: {turn_events:?}"
    );

    let refreshed = client
        .call("command/list", json!({"session_id": session_id}))
        .await;
    assert_eq!(refreshed["commands"].as_array().unwrap().len(), 3);

    // Active background work / subagents (backend.is_session_idle() == false)
    // must reject resource/reload with INVALID_STATE even when no turn is active.
    env.set_session_idle(false);
    let bg_busy = client
        .call_err("resource/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(bg_busy["code"], -32003);
    assert_eq!(env.resource_reloads(), 1);
    env.set_session_idle(true);

    // Busy session (active turn) must also reject resource/reload.
    env.push_behavior(RunBehavior::WaitCancel);
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "wait", "follow_up"),
        )
        .await;
    let _ = client.next_event().await;
    let busy = client
        .call_err("resource/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(busy["code"], -32003);
    assert_eq!(env.resource_reloads(), 1);

    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "cancelling");
    client.until_agent_end().await;

    // Missing session and invalid params fail cleanly.
    let missing = client
        .call_err("resource/reload", json!({"session_id": "missing"}))
        .await;
    assert_eq!(missing["code"], -32002);
    let bad = client.call_err("resource/reload", json!({})).await;
    assert_eq!(bad["code"], -32602);
}

#[tokio::test]
async fn extension_reload_routes_through_extension_facet_and_surfaces_errors() {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use loom_app_server::{
        BackendFactory, BackendRequest, ExtensionFacet, ServerConfig, SessionBackend, SteerSink,
        serve,
    };
    use loom_core::{AgentEndReason, AgentEvent, AgentInput, CancellationToken, PermissionBroker};
    use loom_session::{FileSessionStore, SessionStore};
    use tempfile::TempDir;

    struct NoopSteerSink;

    impl SteerSink for NoopSteerSink {
        fn steer(&self, _input: AgentInput) -> bool {
            false
        }
    }

    struct CustomExtensionFacet {
        outcomes: Arc<Mutex<VecDeque<Result<bool, LoomError>>>>,
        calls: Arc<Mutex<usize>>,
    }

    #[async_trait]
    impl ExtensionFacet for CustomExtensionFacet {
        fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
            *self.calls.lock().unwrap() += 1;
            self.outcomes
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(false))
        }
    }

    struct FacetBackend {
        session_id: String,
        store: Arc<dyn SessionStore>,
        facet: CustomExtensionFacet,
    }

    #[async_trait]
    impl SessionBackend for FacetBackend {
        fn session_id(&self) -> String {
            self.session_id.clone()
        }

        fn model(&self) -> Option<String> {
            Some("test-model".to_string())
        }

        fn store(&self) -> Arc<dyn SessionStore> {
            self.store.clone()
        }

        fn set_permission_broker(&mut self, _broker: Option<Arc<dyn PermissionBroker>>) {}

        fn steering_handle(&self) -> Box<dyn SteerSink> {
            Box::new(NoopSteerSink)
        }

        async fn run_turn(
            &mut self,
            _input: AgentInput,
            _cancel: CancellationToken,
            _on_event: &mut (dyn for<'a> FnMut(&'a AgentEvent) + Send),
        ) -> Result<AgentEndReason, LoomError> {
            Ok(AgentEndReason::Completed)
        }

        async fn compact(&mut self) -> Result<bool, LoomError> {
            Ok(false)
        }

        fn extension_facet(&self) -> Option<&dyn ExtensionFacet> {
            Some(&self.facet)
        }

        fn extension_facet_mut(&mut self) -> Option<&mut dyn ExtensionFacet> {
            Some(&mut self.facet)
        }

        fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
            panic!("extension/reload must dispatch via ExtensionFacet when present");
        }
    }

    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("sessions");
    let outcomes = Arc::new(Mutex::new(VecDeque::from(vec![
        Ok(true),
        Err(LoomError::config("candidate extension rejected")),
    ])));
    let calls = Arc::new(Mutex::new(0usize));
    let factory_outcomes = outcomes.clone();
    let factory_calls = calls.clone();
    let factory: BackendFactory = Arc::new(move |request: BackendRequest| {
        let store = Arc::new(FileSessionStore::new(root.clone()));
        let session_id = match request.session_id {
            Some(id) => {
                store.load(&id)?;
                id
            }
            None => store.create()?.id,
        };
        Ok(Box::new(FacetBackend {
            session_id,
            store,
            facet: CustomExtensionFacet {
                outcomes: factory_outcomes.clone(),
                calls: factory_calls.clone(),
            },
        }))
    });

    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = tokio::io::split(server_io);
    let _server = tokio::spawn(async move {
        let _ = serve(
            server_read,
            server_write,
            ServerConfig::new(Arc::new(common::MemoryBlobStore::default())),
            factory,
        )
        .await;
    });
    let mut client = common::TestClient::new(client_io);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let ok = client
        .call("extension/reload", json!({"session_id": session_id}))
        .await;
    assert_eq!(ok["reloaded"], true);
    assert_eq!(*calls.lock().unwrap(), 1);

    let err = client
        .call_err("extension/reload", json!({"session_id": session_id}))
        .await;
    assert!(
        err["message"]
            .as_str()
            .unwrap_or_default()
            .contains("candidate extension rejected"),
        "expected facet reload error, got: {err}"
    );
    assert_eq!(*calls.lock().unwrap(), 2);
}
