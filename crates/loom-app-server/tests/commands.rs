mod common;

use common::{RunBehavior, TestEnv, create_session, prompt_params, spawn_server};
use loom_core::{ErrorKind, LoomError};
use loom_protocol::results::{CommandInfo, CommandKind, CommandOutputAction, ExtensionInfo};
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
    assert_eq!(result, json!({"output": "ran review --staged"}));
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
