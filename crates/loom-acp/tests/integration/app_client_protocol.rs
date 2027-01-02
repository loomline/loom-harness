use crate::support;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::support::fake_app_server::{
    connect_fake_backend, default_reply, initialize_result, result_reply,
    result_reply_with_notifications, session_event_notification, snapshot,
};
use loom_acp::{
    AcpBackend, AcpError, AcpEvent, AcpEventSink, AcpPromptBlock, AcpStopReason, SessionUpdate,
};
use serde_json::json;

fn recorder() -> (AcpEventSink, Arc<Mutex<Vec<AcpEvent>>>) {
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let target = recorded.clone();
    let sink: AcpEventSink = Arc::new(move |event| target.lock().unwrap().push(event));
    (sink, recorded)
}

fn updates(recorded: &Arc<Mutex<Vec<AcpEvent>>>) -> Vec<SessionUpdate> {
    recorded
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            AcpEvent::Update(update) => Some(update.clone()),
            AcpEvent::PermissionRequest { .. } => None,
        })
        .collect()
}

async fn finish(
    backend: loom_acp::AppClientBackend,
    server: support::fake_app_server::FakeAppServer,
) {
    let _ = backend.shutdown().await;
    drop(backend);
    let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
}

#[tokio::test]
async fn session_create_and_load_forward_and_validate_cwd() {
    let workspace = tempfile::tempdir().unwrap();
    let root = workspace.path().to_str().unwrap().to_string();
    let root_for_handler = root.clone();
    let (backend, server) = connect_fake_backend(move |request| match request["method"].as_str() {
        Some("initialize") => result_reply(&request, initialize_result(Some(&root_for_handler))),
        Some("session/load") if request["params"]["session_id"] == "missing" => vec![json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "error": {"code": -32002, "message": "missing"},
        })],
        _ => default_reply(&request),
    })
    .await;

    let session_id = backend.create_session(&root).await.unwrap();
    assert_eq!(session_id, "s-1");
    let creates = server.requests_with_method("session/create");
    assert_eq!(creates.len(), 1);
    assert_eq!(creates[0]["params"]["cwd"], root);

    backend.load_session("s-1", Some(&root)).await.unwrap();
    let loads = server.requests_with_method("session/load");
    assert_eq!(loads.len(), 1);
    assert_eq!(loads[0]["params"]["session_id"], "s-1");
    assert_eq!(loads[0]["params"]["cwd"], root);

    backend.load_session("s-1", None).await.unwrap();
    let loads = server.requests_with_method("session/load");
    assert_eq!(loads.len(), 2);
    assert!(loads[1]["params"].get("cwd").is_none());

    let other = workspace.path().join("other").to_str().unwrap().to_string();
    assert!(matches!(
        backend.create_session(&other).await,
        Err(AcpError::InvalidParams(_))
    ));
    assert_eq!(server.requests_with_method("session/create").len(), 1);
    assert!(matches!(
        backend.load_session("s-1", Some(&other)).await,
        Err(AcpError::InvalidParams(_))
    ));
    assert_eq!(server.requests_with_method("session/load").len(), 2);

    assert!(matches!(
        backend.load_session("missing", None).await,
        Err(AcpError::SessionNotFound(_))
    ));

    finish(backend, server).await;
}

#[tokio::test]
async fn approval_recorder_capability_auto_enables_allow_always_with_builder_override() {
    let (backend, server) = connect_fake_backend(|request| {
        if request["method"] == "initialize" {
            let mut result = initialize_result(None);
            result["capabilities"]["approval_recorder"] = json!(true);
            result_reply(&request, result)
        } else {
            default_reply(&request)
        }
    })
    .await;
    assert!(backend.supports_always_allow());
    let overridden = backend.with_always_allow(false);
    assert!(!overridden.supports_always_allow());
    finish(overridden, server).await;

    let (backend, server) = connect_fake_backend(|request| default_reply(&request)).await;
    assert!(!backend.supports_always_allow());
    finish(backend, server).await;
}

#[tokio::test]
async fn shutdown_cancels_and_unsubscribes_registered_sessions() {
    let (backend, server) = connect_fake_backend(|request| default_reply(&request)).await;
    backend.create_session("/tmp").await.unwrap();
    backend.load_session("s-1", None).await.unwrap();
    backend.shutdown().await.unwrap();

    let methods: Vec<String> = server
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter_map(|request| request["method"].as_str().map(str::to_string))
        .filter(|method| method == "session/cancel" || method == "session/unsubscribe")
        .collect();
    assert_eq!(methods, vec!["session/cancel", "session/unsubscribe"]);
    assert_eq!(
        server.requests_with_method("session/cancel")[0]["params"]["session_id"],
        "s-1"
    );
    assert_eq!(
        server.requests_with_method("session/unsubscribe")[0]["params"]["session_id"],
        "s-1"
    );

    let (sink, _) = recorder();
    let error = backend
        .prompt("s-1", vec![AcpPromptBlock::Text("hi".into())], sink)
        .await
        .unwrap_err();
    assert!(matches!(error, AcpError::Transport(_)));
    drop(backend);
    let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
}

#[tokio::test]
async fn prompt_subscribes_with_cursor_across_prompts() {
    let (backend, server) = connect_fake_backend(|request| match request["method"].as_str() {
        Some("session/subscribe") => {
            if request["params"]["after_seq"].as_u64() == Some(7) {
                result_reply(
                    &request,
                    json!({"snapshot": snapshot("s-1", 7, 7, None), "replayed": true}),
                )
            } else {
                result_reply(
                    &request,
                    json!({"snapshot": snapshot("s-1", 7, 5, None), "replayed": false}),
                )
            }
        }
        Some("session/prompt") => {
            let text = request["params"]["content"][0]["text"]
                .as_str()
                .unwrap_or("");
            if text == "one" {
                result_reply_with_notifications(
                    &request,
                    json!({"turn_id": "turn-1", "queued": false}),
                    vec![
                        session_event_notification(
                            "s-1",
                            7,
                            6,
                            json!({"type": "turn_start", "turn_id": "turn-1", "index": 0}),
                        ),
                        session_event_notification(
                            "s-1",
                            7,
                            7,
                            json!({"type": "agent_end", "reason": "completed"}),
                        ),
                    ],
                )
            } else {
                result_reply_with_notifications(
                    &request,
                    json!({"turn_id": "turn-2", "queued": false}),
                    vec![
                        session_event_notification(
                            "s-1",
                            7,
                            8,
                            json!({"type": "turn_start", "turn_id": "turn-2", "index": 0}),
                        ),
                        session_event_notification(
                            "s-1",
                            7,
                            9,
                            json!({"type": "agent_end", "reason": "completed"}),
                        ),
                    ],
                )
            }
        }
        _ => default_reply(&request),
    })
    .await;

    let (sink, _) = recorder();
    let stop = backend
        .prompt("s-1", vec![AcpPromptBlock::Text("one".into())], sink)
        .await
        .unwrap();
    assert_eq!(stop, AcpStopReason::EndTurn);
    let (sink, _) = recorder();
    let stop = backend
        .prompt("s-1", vec![AcpPromptBlock::Text("two".into())], sink)
        .await
        .unwrap();
    assert_eq!(stop, AcpStopReason::EndTurn);

    let subscribes = server.requests_with_method("session/subscribe");
    assert_eq!(subscribes.len(), 2);
    assert!(subscribes[0]["params"].get("after_seq").is_none());
    assert!(subscribes[0]["params"].get("log_epoch").is_none());
    assert_eq!(subscribes[1]["params"]["after_seq"], 7);
    assert_eq!(subscribes[1]["params"]["log_epoch"], 7);

    finish(backend, server).await;
}

#[tokio::test]
async fn prompt_recovers_from_event_gap_by_adopting_snapshot_and_live_events() {
    let (backend, server) = connect_fake_backend(|request| match request["method"].as_str() {
        Some("session/subscribe") => result_reply(
            &request,
            json!({"snapshot": snapshot("s-1", 7, 0, None), "replayed": false}),
        ),
        Some("session/prompt") => result_reply_with_notifications(
            &request,
            json!({"turn_id": "turn-1", "queued": false}),
            vec![session_event_notification(
                "s-1",
                7,
                2,
                json!({"type": "agent_end", "reason": "completed"}),
            )],
        ),
        Some("session/resume") => result_reply_with_notifications(
            &request,
            json!({"snapshot": snapshot("s-1", 7, 3, Some("turn-1")), "replayed": true}),
            vec![
                session_event_notification(
                    "s-1",
                    7,
                    1,
                    json!({"type": "turn_start", "turn_id": "turn-1", "index": 0}),
                ),
                session_event_notification(
                    "s-1",
                    7,
                    2,
                    json!({
                        "type": "message_delta",
                        "message_id": "m1",
                        "delta": {"type": "text_delta", "index": 0, "delta": "replayed"}
                    }),
                ),
                session_event_notification(
                    "s-1",
                    7,
                    3,
                    json!({
                        "type": "message_delta",
                        "message_id": "m1",
                        "delta": {"type": "text_delta", "index": 0, "delta": "also replayed"}
                    }),
                ),
                session_event_notification(
                    "s-1",
                    7,
                    4,
                    json!({
                        "type": "message_delta",
                        "message_id": "m1",
                        "delta": {"type": "text_delta", "index": 0, "delta": "live"}
                    }),
                ),
                session_event_notification(
                    "s-1",
                    7,
                    5,
                    json!({"type": "agent_end", "reason": "completed"}),
                ),
            ],
        ),
        _ => default_reply(&request),
    })
    .await;

    let (sink, recorded) = recorder();
    let stop = backend
        .prompt("s-1", vec![AcpPromptBlock::Text("go".into())], sink)
        .await
        .unwrap();
    assert_eq!(stop, AcpStopReason::EndTurn);
    assert_eq!(
        updates(&recorded),
        vec![SessionUpdate::message_chunk("live")]
    );
    let resumes = server.requests_with_method("session/resume");
    assert_eq!(resumes.len(), 1);
    assert_eq!(resumes[0]["params"]["after_seq"], 0);
    assert_eq!(resumes[0]["params"]["log_epoch"], 7);

    finish(backend, server).await;
}

#[tokio::test]
async fn extension_ui_events_surface_plain_text_and_resolve_cancelled() {
    let (backend, server) = connect_fake_backend(|request| match request["method"].as_str() {
        Some("session/subscribe") => result_reply(
            &request,
            json!({"snapshot": snapshot("s-1", 1, 0, None), "replayed": false}),
        ),
        Some("session/prompt") => result_reply_with_notifications(
            &request,
            json!({"turn_id": "turn-1", "queued": false}),
            vec![json!({
                "jsonrpc": "2.0",
                "method": "extension/ui/show",
                "params": {
                    "session_id": "s-1",
                    "request_id": "ui-1",
                    "extension": "demo",
                    "generation": 1,
                    "document": {
                        "title": "Confirm",
                        "body": [{"type": "text", "text": "proceed?"}]
                    }
                }
            })],
        ),
        Some("extension/ui/resolve") => result_reply_with_notifications(
            &request,
            json!({"request_id": "ui-1", "resolved": true}),
            vec![
                session_event_notification(
                    "s-1",
                    1,
                    1,
                    json!({"type": "turn_start", "turn_id": "turn-1", "index": 0}),
                ),
                session_event_notification(
                    "s-1",
                    1,
                    2,
                    json!({"type": "agent_end", "reason": "completed"}),
                ),
            ],
        ),
        _ => default_reply(&request),
    })
    .await;

    let (sink, recorded) = recorder();
    let stop = backend
        .prompt("s-1", vec![AcpPromptBlock::Text("go".into())], sink)
        .await
        .unwrap();
    assert_eq!(stop, AcpStopReason::EndTurn);
    assert_eq!(
        updates(&recorded),
        vec![SessionUpdate::message_chunk(
            "extension ui (demo): Confirm\nproceed?"
        )]
    );
    let resolves = server.requests_with_method("extension/ui/resolve");
    assert_eq!(resolves.len(), 1);
    let params = &resolves[0]["params"];
    assert_eq!(params["session_id"], "s-1");
    assert_eq!(params["request_id"], "ui-1");
    assert_eq!(params["action"], "cancelled");

    finish(backend, server).await;
}

#[tokio::test]
async fn resolve_permission_rejects_allow_always_for_child_interaction_even_when_enabled() {
    use loom_acp::RequestPermissionOutcome;

    let (backend, server) = connect_fake_backend(|request| match request["method"].as_str() {
        Some("session/subscribe") => result_reply(
            &request,
            json!({"snapshot": snapshot("parent-1", 1, 0, None), "replayed": false}),
        ),
        Some("session/prompt") => result_reply_with_notifications(
            &request,
            json!({"turn_id": "turn-1", "queued": false}),
            vec![
                session_event_notification(
                    "parent-1",
                    1,
                    1,
                    json!({"type": "turn_start", "turn_id": "turn-1", "index": 0}),
                ),
                json!({
                    "jsonrpc": "2.0",
                    "method": "session/event",
                    "params": {
                        "session_id": "child-1",
                        "log_epoch": 1,
                        "seq": 1,
                        "event_id": "evt-child-1",
                        "timestamp": 1,
                        "event": {
                            "type": "interaction_pending",
                            "interaction": {
                                "id": "int-child-aa",
                                "session_id": "child-1",
                                "parent_session_id": "parent-1",
                                "invocation_id": "inv-1",
                                "operation_id": "op-1",
                                "attempt": 1,
                                "argument_digest": "sha256:abc",
                                "kind": {
                                    "type": "tool_approval",
                                    "call_id": "call-1",
                                    "tool_name": "write",
                                    "arguments": {"path": "a.txt"}
                                }
                            }
                        }
                    }
                }),
            ],
        ),
        Some("interaction/resolve") => result_reply_with_notifications(
            &request,
            json!({"interaction_id": "int-child-aa", "status": "resolved"}),
            vec![session_event_notification(
                "parent-1",
                1,
                2,
                json!({"type": "agent_end", "reason": "completed"}),
            )],
        ),
        _ => default_reply(&request),
    })
    .await;
    let backend = Arc::new(backend.with_always_allow(true));

    let (perm_tx, perm_rx) = tokio::sync::oneshot::channel();
    let perm_tx = Arc::new(Mutex::new(Some(perm_tx)));
    let sink: AcpEventSink = Arc::new(move |event| {
        if let AcpEvent::PermissionRequest { interaction_id, .. } = event
            && let Some(tx) = perm_tx.lock().unwrap().take()
        {
            let _ = tx.send(interaction_id);
        }
    });

    let prompt_backend = Arc::clone(&backend);
    let prompt_task = tokio::spawn(async move {
        prompt_backend
            .prompt("parent-1", vec![AcpPromptBlock::Text("go".into())], sink)
            .await
    });

    let perm_id = tokio::time::timeout(Duration::from_secs(2), perm_rx)
        .await
        .expect("timed out waiting for child permission request")
        .expect("permission channel dropped");
    assert_eq!(perm_id, "int-child-aa");

    let err = backend
        .resolve_permission(
            "int-child-aa",
            RequestPermissionOutcome::Selected {
                option_id: "allow_always".to_string(),
            },
        )
        .await
        .expect_err("child interaction must reject allow_always");
    assert!(
        matches!(err, AcpError::InvalidParams(ref msg) if msg.contains("not allowed for child")),
        "unexpected error: {err:?}"
    );
    assert!(
        server
            .requests_with_method("interaction/resolve")
            .is_empty(),
        "rejected allow_always must not call interaction/resolve"
    );

    // allow_once for the same child interaction must still succeed and finish the turn.
    backend
        .resolve_permission(
            "int-child-aa",
            RequestPermissionOutcome::Selected {
                option_id: "allow_once".to_string(),
            },
        )
        .await
        .expect("allow_once should still resolve child interaction");
    assert_eq!(server.requests_with_method("interaction/resolve").len(), 1);

    let stop = prompt_task.await.unwrap().unwrap();
    assert_eq!(stop, AcpStopReason::EndTurn);

    let _ = backend.shutdown().await;
    drop(backend);
    let _ = tokio::time::timeout(Duration::from_secs(2), server.handle).await;
}
