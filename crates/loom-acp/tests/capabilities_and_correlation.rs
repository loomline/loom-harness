mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_acp::{AcpBackend, AppClientBackend, Incoming, RequestPermissionParams, Response};
use loom_app_client::{ClientConfig, SessionEvent, SessionEventParams, connect_stream};
use loom_core::{ApprovalReason, ExecutionFrame, ExecutionRef, PendingInteraction};
use serde_json::{Value, json};
use support::{initialize_params, spawn_acp};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::time::timeout;

#[derive(Default)]
struct RecordedResolve {
    params: Mutex<Option<Value>>,
}

async fn write_json_line<W: AsyncWriteExt + Unpin>(writer: &mut W, value: &Value) {
    let line = format!("{}\n", serde_json::to_string(value).unwrap());
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn spawn_mock_app_server(
    approval_recorder: bool,
    interaction: PendingInteraction,
) -> (
    AppClientBackend,
    Arc<RecordedResolve>,
    tokio::task::JoinHandle<()>,
) {
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (read, mut write) = tokio::io::split(server_io);
    let recorded = Arc::new(RecordedResolve::default());
    let recorded_task = recorded.clone();
    let interaction_task = interaction.clone();

    let server = tokio::spawn(async move {
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: Value = serde_json::from_str(&line).expect("valid json-rpc request");
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            match method {
                "initialize" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "server_info": {
                                "name": "mock-server",
                                "version": "0.1.0"
                            },
                            "protocol_version": 1,
                            "capabilities": {
                                "approval_recorder": approval_recorder
                            }
                        }
                    });
                    write_json_line(&mut write, &resp).await;
                }
                "session/create" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"session_id": "sess-1"}
                    });
                    write_json_line(&mut write, &resp).await;
                }
                "session/subscribe" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "snapshot": {
                                "session_id": "sess-1",
                                "log_epoch": 1,
                                "seq": 1,
                                "status": "idle",
                                "info": {},
                                "messages": [],
                                "pending_interactions": []
                            },
                            "replayed": false
                        }
                    });
                    write_json_line(&mut write, &resp).await;
                }
                "session/prompt" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"session_id": "sess-1", "turn_id": "t-1", "queued": false}
                    });
                    write_json_line(&mut write, &resp).await;

                    let turn_start = SessionEventParams {
                        session_id: "sess-1".to_string(),
                        log_epoch: 1,
                        seq: 2,
                        event_id: "evt-2".to_string(),
                        timestamp: 1000,
                        execution: Some(ExecutionRef::new("sess-1", "agent-root", "inv-42")),
                        frame: Some(ExecutionFrame::default()),
                        event: SessionEvent::TurnStart {
                            turn_id: "t-1".to_string(),
                            index: 0,
                        },
                    };
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "session/event",
                        "params": serde_json::to_value(turn_start).unwrap()
                    });
                    write_json_line(&mut write, &notif).await;

                    let event = SessionEventParams {
                        session_id: "sess-1".to_string(),
                        log_epoch: 1,
                        seq: 3,
                        event_id: "evt-3".to_string(),
                        timestamp: 1001,
                        execution: Some(ExecutionRef::new("sess-1", "agent-root", "inv-42")),
                        frame: Some(ExecutionFrame::default()),
                        event: SessionEvent::InteractionPending {
                            interaction: interaction_task.clone(),
                        },
                    };
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "session/event",
                        "params": serde_json::to_value(event).unwrap()
                    });
                    write_json_line(&mut write, &notif).await;
                }
                "interaction/resolve" => {
                    *recorded_task.params.lock().unwrap() = req.get("params").cloned();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "interaction_id": interaction_task.id,
                            "status": "resolved"
                        }
                    });
                    write_json_line(&mut write, &resp).await;

                    let end_event = SessionEventParams {
                        session_id: "sess-1".to_string(),
                        log_epoch: 1,
                        seq: 4,
                        event_id: "evt-4".to_string(),
                        timestamp: 1002,
                        execution: Some(ExecutionRef::new("sess-1", "agent-root", "inv-42")),
                        frame: Some(ExecutionFrame::default()),
                        event: SessionEvent::AgentEnd {
                            reason: loom_core::AgentEndReason::Completed,
                        },
                    };
                    let notif = json!({
                        "jsonrpc": "2.0",
                        "method": "session/event",
                        "params": serde_json::to_value(end_event).unwrap()
                    });
                    write_json_line(&mut write, &notif).await;
                }
                _ => {
                    let resp = json!({"jsonrpc": "2.0", "id": id, "result": {}});
                    write_json_line(&mut write, &resp).await;
                }
            }
        }
    });

    let (client, events) = connect_stream(client_io, ClientConfig::new("loom-acp-test", "0.1.0"))
        .await
        .expect("connect");
    let init = client.initialize().await.expect("initialize");
    let backend = AppClientBackend::from_parts(client, events)
        .with_always_allow(init.capabilities.approval_recorder);
    (backend, recorded, server)
}

fn correlated_interaction() -> PendingInteraction {
    PendingInteraction::tool_approval(
        "int-corr-1",
        "call-corr-1",
        "shell",
        json!({"command": "git status"}),
        Some("legacy".to_string()),
    )
    .with_session_id("sess-1")
    .with_execution_correlation(
        Some("inv-42".to_string()),
        Some("op-99".to_string()),
        Some(3),
    )
    .with_argument_digest("sha256:abcdef0123456789")
    .with_reason(ApprovalReason::PolicyRule {
        rule_id: "rule-shell".to_string(),
        source: "user".to_string(),
    })
    .with_suggestions(vec!["command: git status".to_string()])
}

#[tokio::test]
async fn initialize_advertises_honest_capabilities_without_sandbox_claims() {
    let (backend, _, server) = spawn_mock_app_server(false, correlated_interaction()).await;
    assert!(!backend.supports_always_allow());
    let (mut client, acp_handle) = spawn_acp(Arc::new(backend)).await;

    let init_id = client
        .send_request("initialize", Some(initialize_params()))
        .await;
    let resp = timeout(Duration::from_secs(5), client.next())
        .await
        .expect("initialize response");
    match resp {
        Incoming::Response(Response::Success { id, result }) if id == init_id => {
            let serialized = serde_json::to_string(&result).unwrap().to_lowercase();
            assert!(
                !serialized.contains("sandbox"),
                "ACP initialize must not claim sandboxing: {serialized}"
            );
        }
        other => panic!("unexpected initialize response: {other:?}"),
    }

    let options = RequestPermissionParams::default_options();
    let option_ids: Vec<&str> = options.iter().map(|o| o.option_id.as_str()).collect();
    assert_eq!(option_ids, vec!["allow_once", "reject_once"]);

    drop(client);
    let _ = acp_handle.await;
    server.abort();
}

#[tokio::test]
async fn permission_request_propagates_reason_suggestions_and_forwards_correlation() {
    let (backend, recorded, server) = spawn_mock_app_server(true, correlated_interaction()).await;
    assert!(backend.supports_always_allow());
    let (mut client, acp_handle) = spawn_acp(Arc::new(backend)).await;

    let _init_id = client
        .send_request("initialize", Some(initialize_params()))
        .await;
    let _ = client.next().await;

    let _new_id = client
        .send_request(
            "session/new",
            Some(json!({"cwd": "/tmp", "mcpServers": []})),
        )
        .await;
    let _ = client.next().await;

    let prompt_id = client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": "sess-1",
                "prompt": [{"type": "text", "text": "run git status"}]
            })),
        )
        .await;

    loop {
        match timeout(Duration::from_secs(5), client.next())
            .await
            .expect("next acp frame")
        {
            Incoming::Request(req) if req.method == "session/request_permission" => {
                let params = req.params.expect("permission params");
                let title = params["toolCall"]["title"].as_str().expect("title");
                assert!(
                    title.contains("policy rule rule-shell (user)"),
                    "expected structured reason in title: {title}"
                );
                assert!(
                    title.contains("command: git status"),
                    "expected suggestion in title: {title}"
                );
                let options = params["options"].as_array().expect("options");
                let ids: Vec<&str> = options
                    .iter()
                    .map(|o| o["optionId"].as_str().unwrap())
                    .collect();
                assert_eq!(ids, vec!["allow_once", "allow_always", "reject_once"]);
                assert!(
                    options[1]["name"]
                        .as_str()
                        .unwrap()
                        .contains("command: git status"),
                    "expected suggestion preview on allow_always option: {:?}",
                    options[1]
                );
                client
                    .send_response(
                        req.id,
                        json!({"outcome": {"outcome": "selected", "optionId": "allow_always"}}),
                    )
                    .await;
            }
            Incoming::Response(Response::Success { id, .. }) if id == prompt_id => break,
            Incoming::Notification(_) => continue,
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    let resolved = recorded
        .params
        .lock()
        .unwrap()
        .clone()
        .expect("interaction/resolve params captured");
    assert_eq!(resolved["session_id"], "sess-1");
    assert_eq!(resolved["interaction_id"], "int-corr-1");
    assert_eq!(resolved["invocation_id"], "inv-42");
    assert_eq!(resolved["operation_id"], "op-99");
    assert_eq!(resolved["attempt"], 3);
    assert_eq!(resolved["argument_digest"], "sha256:abcdef0123456789");
    assert_eq!(resolved["resolution"]["type"], "approved_always");

    drop(client);
    let _ = acp_handle.await;
    server.abort();
}

#[tokio::test]
async fn child_interaction_pending_bubbles_through_parent_prompt_and_resolves_against_child() {
    let (client_io, server_io) = tokio::io::duplex(256 * 1024);
    let (read, mut write) = tokio::io::split(server_io);
    let recorded = Arc::new(RecordedResolve::default());
    let recorded_task = recorded.clone();
    let child_interaction = PendingInteraction::tool_approval(
        "int-child-1",
        "call-child-1",
        "write",
        json!({"path": "out.txt", "content": "hi"}),
        Some("needs approval".to_string()),
    )
    .with_session_id("child-99")
    .with_suggestions(vec!["path: out.txt".to_string()]);

    let server = tokio::spawn(async move {
        let mut lines = BufReader::new(read).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let req: Value = serde_json::from_str(&line).expect("valid json-rpc request");
            let id = req.get("id").cloned().unwrap_or(Value::Null);
            let method = req.get("method").and_then(Value::as_str).unwrap_or("");
            match method {
                "initialize" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "server_info": {"name": "mock-server", "version": "0.1.0"},
                            "protocol_version": 1,
                            "capabilities": {"approval_recorder": true}
                        }
                    });
                    write_json_line(&mut write, &resp).await;
                }
                "session/create" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"session_id": "parent-1"}
                    });
                    write_json_line(&mut write, &resp).await;
                }
                "session/subscribe" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "snapshot": {
                                "session_id": "parent-1",
                                "log_epoch": 1,
                                "seq": 1,
                                "status": "idle",
                                "info": {},
                                "messages": [],
                                "pending_interactions": []
                            },
                            "replayed": false
                        }
                    });
                    write_json_line(&mut write, &resp).await;
                }
                "session/prompt" => {
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"session_id": "parent-1", "turn_id": "t-1", "queued": false}
                    });
                    write_json_line(&mut write, &resp).await;

                    let turn_start = SessionEventParams {
                        session_id: "parent-1".to_string(),
                        log_epoch: 1,
                        seq: 2,
                        event_id: "evt-p2".to_string(),
                        timestamp: 1000,
                        execution: Some(ExecutionRef::new("parent-1", "agent-root", "inv-1")),
                        frame: Some(ExecutionFrame::default()),
                        event: SessionEvent::TurnStart {
                            turn_id: "t-1".to_string(),
                            index: 0,
                        },
                    };
                    write_json_line(
                        &mut write,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/event",
                            "params": serde_json::to_value(turn_start).unwrap()
                        }),
                    )
                    .await;

                    // Emit InteractionPending under the CHILD session_id and a
                    // completely independent (log_epoch, seq) stream.
                    let child_event = SessionEventParams {
                        session_id: "child-99".to_string(),
                        log_epoch: 7,
                        seq: 42,
                        event_id: "evt-c42".to_string(),
                        timestamp: 1001,
                        execution: Some(ExecutionRef::new("child-99", "agent-child", "inv-2")),
                        frame: Some(ExecutionFrame::default()),
                        event: SessionEvent::InteractionPending {
                            interaction: child_interaction.clone(),
                        },
                    };
                    write_json_line(
                        &mut write,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/event",
                            "params": serde_json::to_value(child_event).unwrap()
                        }),
                    )
                    .await;
                }
                "interaction/resolve" => {
                    *recorded_task.params.lock().unwrap() = req.get("params").cloned();
                    let resp = json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {"interaction_id": "int-child-1", "status": "resolved"}
                    });
                    write_json_line(&mut write, &resp).await;

                    let end_event = SessionEventParams {
                        session_id: "parent-1".to_string(),
                        log_epoch: 1,
                        seq: 3,
                        event_id: "evt-p3".to_string(),
                        timestamp: 1002,
                        execution: Some(ExecutionRef::new("parent-1", "agent-root", "inv-1")),
                        frame: Some(ExecutionFrame::default()),
                        event: SessionEvent::AgentEnd {
                            reason: loom_core::AgentEndReason::Completed,
                        },
                    };
                    write_json_line(
                        &mut write,
                        &json!({
                            "jsonrpc": "2.0",
                            "method": "session/event",
                            "params": serde_json::to_value(end_event).unwrap()
                        }),
                    )
                    .await;
                }
                _ => {
                    let resp = json!({"jsonrpc": "2.0", "id": id, "result": {}});
                    write_json_line(&mut write, &resp).await;
                }
            }
        }
    });

    let (client, events) = connect_stream(client_io, ClientConfig::new("loom-acp-test", "0.1.0"))
        .await
        .expect("connect");
    let _ = client.initialize().await.expect("initialize");
    let backend = AppClientBackend::from_parts(client, events);
    let (mut acp_client, acp_handle) = spawn_acp(Arc::new(backend)).await;

    let _ = acp_client
        .send_request("initialize", Some(initialize_params()))
        .await;
    let _ = acp_client.next().await;

    let _ = acp_client
        .send_request(
            "session/new",
            Some(json!({"cwd": "/tmp", "mcpServers": []})),
        )
        .await;
    let _ = acp_client.next().await;

    let prompt_id = acp_client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": "parent-1",
                "prompt": [{"type": "text", "text": "delegate"}]
            })),
        )
        .await;

    let mut saw_child_permission = false;
    loop {
        match timeout(Duration::from_secs(5), acp_client.next())
            .await
            .expect("next acp frame (must not deadlock)")
        {
            Incoming::Request(req) if req.method == "session/request_permission" => {
                let params = req.params.expect("permission params");
                let title = params["toolCall"]["title"].as_str().expect("title");
                assert!(
                    title.contains("[child child-99]"),
                    "expected child context in title: {title}"
                );
                let options = params["options"].as_array().expect("options");
                let ids: Vec<&str> = options
                    .iter()
                    .map(|o| o["optionId"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    ids,
                    vec!["allow_once", "reject_once"],
                    "child approval must never offer allow_always"
                );
                saw_child_permission = true;
                acp_client
                    .send_response(
                        req.id,
                        json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}}),
                    )
                    .await;
            }
            Incoming::Response(Response::Success { id, .. }) if id == prompt_id => break,
            Incoming::Notification(_) => continue,
            other => panic!("unexpected frame: {other:?}"),
        }
    }

    assert!(saw_child_permission);
    let resolved = recorded
        .params
        .lock()
        .unwrap()
        .clone()
        .expect("interaction/resolve captured");
    assert_eq!(resolved["session_id"], "child-99");
    assert_eq!(resolved["interaction_id"], "int-child-1");
    assert_eq!(resolved["resolution"]["type"], "approved");

    drop(acp_client);
    let _ = acp_handle.await;
    server.abort();
}
