use loom_app_client::{ClientConfig, connect_stream, methods};
use loom_protocol::{read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::BufReader;

use super::effects::{execute_effect, failure_outcome, open_session};
use crate::app::{Effect, RpcOutcome, SessionTarget};

#[tokio::test]
async fn open_session_preserves_command_diagnostics() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(server_io);
        let mut reader = BufReader::new(read);
        while let Ok(Some(frame)) = read_frame(&mut reader, 1024 * 1024).await {
            let req: Value = serde_json::from_slice(&frame).unwrap();
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap();
            let result = match method {
                methods::INITIALIZE => json!({
                    "server_info": {"name": "mock", "version": "0.1.0"},
                    "protocol_version": 1,
                    "capabilities": {"methods": [methods::SESSION_SUBSCRIBE, methods::COMMAND_LIST]}
                }),
                methods::SESSION_SUBSCRIBE => json!({
                    "snapshot": {
                        "session_id": "s-1",
                        "log_epoch": 1,
                        "seq": 1,
                        "status": "idle",
                        "info": {},
                        "messages": [],
                        "pending_interactions": []
                    },
                    "replayed": false
                }),
                methods::COMMAND_LIST => json!({
                    "commands": [],
                    "diagnostics": [{
                        "code": "collision",
                        "severity": "warning",
                        "path": "/ws/skills/a/SKILL.md",
                        "message": "skill overridden"
                    }]
                }),
                _ => json!({}),
            };
            let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
            write_frame(&mut write, &serde_json::to_string(&resp).unwrap())
                .await
                .unwrap();
        }
    });

    let (client, _events) = connect_stream(client_io, ClientConfig::new("tui-test", "0.1.0"))
        .await
        .unwrap();
    client.initialize().await.unwrap();
    let opened = open_session(&client, &SessionTarget::Resume("s-1".to_string()))
        .await
        .unwrap();
    assert_eq!(opened.command_diagnostics.len(), 1);
    assert_eq!(opened.command_diagnostics[0].message, "skill overridden");

    server.abort();
    let _ = server.await;
}

#[tokio::test]
async fn reload_resources_and_continue_effects_hit_wire_and_map_failures() {
    let (client_io, server_io) = tokio::io::duplex(64 * 1024);
    let (seen_tx, mut seen_rx) = tokio::sync::mpsc::unbounded_channel::<(String, Value)>();
    let server = tokio::spawn(async move {
        let (read, mut write) = tokio::io::split(server_io);
        let mut reader = BufReader::new(read);
        while let Ok(Some(frame)) = read_frame(&mut reader, 1024 * 1024).await {
            let req: Value = serde_json::from_slice(&frame).unwrap();
            let id = req["id"].clone();
            let method = req["method"].as_str().unwrap().to_string();
            let params = req.get("params").cloned().unwrap_or(Value::Null);
            let result = match method.as_str() {
                methods::INITIALIZE => json!({
                    "server_info": {"name": "mock", "version": "0.1.0"},
                    "protocol_version": 1,
                    "capabilities": {"methods": [methods::RESOURCE_RELOAD, methods::SESSION_CONTINUE]}
                }),
                methods::RESOURCE_RELOAD => {
                    let _ = seen_tx.send((method, params));
                    json!({
                        "added": ["a"],
                        "updated": [],
                        "removed": [],
                        "invalid": [],
                        "generation": 2,
                        "diagnostics": [],
                        "model_index_changed": true,
                        "commands_changed": true
                    })
                }
                methods::SESSION_CONTINUE => {
                    let _ = seen_tx.send((method, params));
                    json!({
                        "session_id": "s-1",
                        "invocation_id": "inv-2",
                        "parent_invocation_id": "inv-1"
                    })
                }
                _ => json!({}),
            };
            let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
            write_frame(&mut write, &serde_json::to_string(&resp).unwrap())
                .await
                .unwrap();
        }
    });

    let (client, _events) = connect_stream(client_io, ClientConfig::new("tui-test", "0.1.0"))
        .await
        .unwrap();
    client.initialize().await.unwrap();

    let reload_outcome = execute_effect(Effect::ReloadResources, &client, "s-1").await;
    assert!(matches!(
        reload_outcome,
        RpcOutcome::ResourcesReloaded { session_id, result: Ok(res) }
            if session_id == "s-1" && res.generation == 2
    ));
    let (m1, p1) = seen_rx.recv().await.unwrap();
    assert_eq!(m1, methods::RESOURCE_RELOAD);
    assert_eq!(p1["session_id"], "s-1");

    let continue_outcome = execute_effect(
        Effect::ContinueSession {
            recovery_note: Some("check state".to_string()),
        },
        &client,
        "s-1",
    )
    .await;
    assert!(matches!(
        continue_outcome,
        RpcOutcome::Continued { session_id, result: Ok(res) }
            if session_id == "s-1" && res.invocation_id == "inv-2"
    ));
    let (m2, p2) = seen_rx.recv().await.unwrap();
    assert_eq!(m2, methods::SESSION_CONTINUE);
    assert_eq!(p2["session_id"], "s-1");
    assert_eq!(p2["recovery_note"], "check state");

    let err = loom_app_client::ClientError::Disconnected;
    assert!(matches!(
        failure_outcome(Effect::ReloadResources, "s-1", err),
        RpcOutcome::ResourcesReloaded { session_id, result: Err(_) } if session_id == "s-1"
    ));
    assert!(matches!(
        failure_outcome(
            Effect::ContinueSession { recovery_note: None },
            "s-1",
            loom_app_client::ClientError::Disconnected,
        ),
        RpcOutcome::Continued { session_id, result: Err(_) } if session_id == "s-1"
    ));

    server.abort();
    let _ = server.await;
}
