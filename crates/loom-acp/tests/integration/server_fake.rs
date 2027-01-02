use std::sync::Arc;
use std::time::Duration;

use crate::support::{
    AcpTestClient, FakeBackend, PromptMode, initialize_params, initialized_client, spawn_acp,
    spawn_acp_with,
};
use loom_acp::{
    AcpPromptBlock, AcpServerConfig, Incoming, RequestId, RequestPermissionOutcome, Response,
    RpcError, error_codes,
};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, mpsc, oneshot};

fn assert_code(error: &RpcError, code: i64) {
    assert_eq!(error.code, code, "unexpected error: {error:?}");
}

async fn new_session(client: &mut AcpTestClient, cwd: &str) -> String {
    let result = client
        .call_ok("session/new", Some(json!({"cwd": cwd, "mcpServers": []})))
        .await;
    result["sessionId"].as_str().expect("sessionId").to_string()
}

#[tokio::test]
async fn handshake_dispatch_errors_and_load_mapping() {
    let backend = Arc::new(FakeBackend::new(PromptMode::Simple {
        reply: "hello".to_string(),
    }));
    let (mut client, handle) = spawn_acp(backend.clone()).await;

    let error = client
        .call_err("session/new", Some(json!({"cwd": "/tmp/work"})))
        .await;
    assert_code(&error, error_codes::NOT_INITIALIZED);

    let error = client
        .call_err("initialize", Some(json!({"protocolVersion": 2})))
        .await;
    assert_code(&error, error_codes::INVALID_PARAMS);

    let result = client
        .call_ok("initialize", Some(initialize_params()))
        .await;
    assert_eq!(result["protocolVersion"], 1);
    assert_eq!(result["authMethods"], json!([]));
    assert_eq!(result["agentCapabilities"]["loadSession"], false);
    assert_eq!(
        result["agentCapabilities"]["promptCapabilities"]["image"],
        false
    );

    let error = client
        .call_err("authenticate", Some(json!({"methodId": "token"})))
        .await;
    assert_code(&error, error_codes::UNSUPPORTED);

    let error = client.call_err("does/not/exist", Some(json!({}))).await;
    assert_code(&error, error_codes::METHOD_NOT_FOUND);

    let error = client.call_err("session/new", Some(json!({}))).await;
    assert_code(&error, error_codes::INVALID_PARAMS);
    let error = client
        .call_err("session/new", Some(json!({"cwd": "  "})))
        .await;
    assert_code(&error, error_codes::INVALID_PARAMS);
    let error = client
        .call_err(
            "session/new",
            Some(json!({"cwd": "/tmp", "mcpServers": [{"name": "x"}]})),
        )
        .await;
    assert_code(&error, error_codes::UNSUPPORTED);

    let session_id = new_session(&mut client, "/tmp/work").await;
    assert_eq!(session_id, "s-1");
    assert_eq!(backend.created.lock().unwrap().as_slice(), ["/tmp/work"]);

    let error = client
        .call_err("session/new", Some(json!({"cwd": "/fail"})))
        .await;
    assert_code(&error, error_codes::BACKEND_ERROR);

    let error = client
        .call_err("session/load", Some(json!({"sessionId": "s-1"})))
        .await;
    assert_code(&error, error_codes::UNSUPPORTED);

    backend
        .load_supported
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let result = client
        .call_ok(
            "session/load",
            Some(json!({"sessionId": "existing", "cwd": "/tmp/work"})),
        )
        .await;
    assert_eq!(result, json!({}));
    assert_eq!(
        backend.loads.lock().unwrap().as_slice(),
        [("existing".to_string(), Some("/tmp/work".to_string()))]
    );
    let error = client
        .call_err("session/load", Some(json!({"sessionId": "missing"})))
        .await;
    assert_code(&error, error_codes::SESSION_NOT_FOUND);
    let error = client
        .call_err("session/load", Some(json!({"sessionId": ""})))
        .await;
    assert_code(&error, error_codes::INVALID_PARAMS);

    let error = client
        .call_err(
            "session/prompt",
            Some(json!({
                "sessionId": "unknown",
                "prompt": [{"type": "text", "text": "hi"}]
            })),
        )
        .await;
    assert_code(&error, error_codes::SESSION_NOT_FOUND);
    let error = client
        .call_err(
            "session/prompt",
            Some(json!({"sessionId": session_id, "prompt": []})),
        )
        .await;
    assert_code(&error, error_codes::INVALID_PARAMS);

    // Unknown notification and blank lines produce no response.
    client
        .send_notification("unknown/notification", Some(json!({"x": 1})))
        .await;
    client.send_raw_line("   ").await;
    client.expect_silence().await;

    // Malformed input errors preserve recoverable request ids.
    client.send_raw_line("{broken json").await;
    match client.next().await {
        Incoming::Response(Response::Error { id, error }) => {
            assert_eq!(id, RequestId::Null);
            assert_code(&error, error_codes::PARSE_ERROR);
        }
        other => panic!("unexpected: {other:?}"),
    }
    client
        .send_raw_line(r#"{"jsonrpc":"2.0","id":"keep-me","method":"x","params":5}"#)
        .await;
    match client.next().await {
        Incoming::Response(Response::Error { id, error }) => {
            assert_eq!(id, RequestId::String("keep-me".to_string()));
            assert_code(&error, error_codes::INVALID_REQUEST);
        }
        other => panic!("unexpected: {other:?}"),
    }
    client
        .send_raw_line(r#"{"jsonrpc":"2.0","id":"str-id","method":"does/not/exist"}"#)
        .await;
    match client.next().await {
        Incoming::Response(Response::Error { id, error }) => {
            assert_eq!(id, RequestId::String("str-id".to_string()));
            assert_code(&error, error_codes::METHOD_NOT_FOUND);
        }
        other => panic!("unexpected: {other:?}"),
    }

    drop(client);
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("server exits")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn prompt_streams_updates_accepts_blocks_and_maps_errors() {
    let backend = Arc::new(FakeBackend::new(PromptMode::Simple {
        reply: "default".to_string(),
    }));
    let (mut client, handle) = initialized_client(backend.clone()).await;
    let session_id = new_session(&mut client, "/tmp/work").await;
    backend.set_mode(
        &session_id,
        PromptMode::Simple {
            reply: "hello there".to_string(),
        },
    );

    let prompt_id = client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": session_id,
                "prompt": [
                    {"type": "text", "text": "hi"},
                    {"type": "resource_link", "uri": "file:///tmp/a.rs", "name": "a.rs"},
                    {"type": "image", "data": "aGk=", "mimeType": "image/png"}
                ]
            })),
        )
        .await;
    let mut saw_update = false;
    let stop_reason = loop {
        match client.next().await {
            Incoming::Notification(notification) if notification.method == "session/update" => {
                let params = notification.params.expect("params");
                assert_eq!(params["sessionId"], session_id);
                assert_eq!(params["update"]["sessionUpdate"], "agent_message_chunk");
                assert_eq!(params["update"]["content"]["type"], "text");
                assert_eq!(params["update"]["content"]["text"], "hello there");
                saw_update = true;
            }
            Incoming::Response(Response::Success { id, result }) if id == prompt_id => {
                break result["stopReason"].as_str().unwrap().to_string();
            }
            other => panic!("unexpected: {other:?}"),
        }
    };
    assert!(saw_update);
    assert_eq!(stop_reason, "end_turn");

    {
        let prompts = backend.prompts.lock().unwrap();
        let (_, blocks) = prompts.last().unwrap();
        assert_eq!(blocks.len(), 3);
        assert_eq!(blocks[0], AcpPromptBlock::Text("hi".to_string()));
        assert!(matches!(blocks[1], AcpPromptBlock::ResourceLink { .. }));
        assert!(matches!(blocks[2], AcpPromptBlock::Image { .. }));
    }

    backend.set_mode(
        &session_id,
        PromptMode::Error {
            message: "boom".to_string(),
        },
    );
    let error = client
        .call_err(
            "session/prompt",
            Some(json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "fail"}]
            })),
        )
        .await;
    assert_code(&error, error_codes::BACKEND_ERROR);
    assert!(error.message.contains("boom"));

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn cancel_notification_cancels_active_turn_and_ignores_unknown() {
    let backend = Arc::new(FakeBackend::new(PromptMode::CancelWait));
    let (mut client, handle) = initialized_client(backend.clone()).await;
    let session_id = new_session(&mut client, "/tmp/work").await;

    let prompt_id = client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "wait"}]
            })),
        )
        .await;
    match client.next().await {
        Incoming::Notification(notification) => {
            assert_eq!(notification.method, "session/update");
            assert_eq!(
                notification.params.unwrap()["update"]["sessionUpdate"],
                "agent_thought_chunk"
            );
        }
        other => panic!("unexpected: {other:?}"),
    }
    client
        .send_notification("session/cancel", Some(json!({"sessionId": session_id})))
        .await;
    match client.next().await {
        Incoming::Response(Response::Success { id, result }) => {
            assert_eq!(id, prompt_id);
            assert_eq!(result["stopReason"], "cancelled");
        }
        other => panic!("unexpected: {other:?}"),
    }
    {
        let cancels = backend.cancels.lock().unwrap();
        assert_eq!(cancels.len(), 1);
        assert_eq!(cancels[0], session_id);
    }

    // Unknown session and cancel with no active turn are ignored silently.
    client
        .send_notification("session/cancel", Some(json!({"sessionId": "unknown"})))
        .await;
    client
        .send_notification("session/cancel", Some(json!({"sessionId": session_id})))
        .await;
    client.expect_silence().await;
    assert_eq!(backend.cancels.lock().unwrap().len(), 1);

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn permission_request_roundtrip_maps_client_outcome() {
    let backend = Arc::new(FakeBackend::new(PromptMode::Simple {
        reply: "ok".to_string(),
    }));
    let (mut client, handle) = initialized_client(backend.clone()).await;
    let session_id = new_session(&mut client, "/tmp/work").await;
    backend.set_mode(
        &session_id,
        PromptMode::Permission {
            interaction_id: "int-1".to_string(),
            tool_call_id: "call-1".to_string(),
        },
    );

    let prompt_id = client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "run shell"}]
            })),
        )
        .await;
    let permission_id = match client.next().await {
        Incoming::Request(request) => {
            assert_eq!(request.method, "session/request_permission");
            let params = request.params.as_ref().expect("params");
            assert_eq!(params["sessionId"], session_id);
            assert_eq!(params["toolCall"]["toolCallId"], "call-1");
            assert_eq!(params["options"].as_array().unwrap().len(), 3);
            assert_eq!(params["options"][0]["optionId"], "allow_once");
            request.id
        }
        other => panic!("unexpected: {other:?}"),
    };
    client
        .send_response(
            permission_id,
            json!({"outcome": {"outcome": "selected", "optionId": "allow_always"}}),
        )
        .await;

    let mut saw_outcome = false;
    loop {
        match client.next().await {
            Incoming::Notification(notification) => {
                let params = notification.params.unwrap();
                assert_eq!(params["update"]["sessionUpdate"], "agent_message_chunk");
                assert_eq!(params["update"]["content"]["text"], "outcome:allow_always");
                saw_outcome = true;
            }
            Incoming::Response(Response::Success { id, result }) => {
                assert_eq!(id, prompt_id);
                assert_eq!(result["stopReason"], "end_turn");
                break;
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(saw_outcome);

    // An error response to the permission request resolves as cancelled.
    let prompt_id = client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "run again"}]
            })),
        )
        .await;
    // Same interaction id can still be used because the previous one resolved.
    let permission_id = match client.next().await {
        Incoming::Request(request) => request.id,
        other => panic!("unexpected: {other:?}"),
    };
    client
        .send_error_response(permission_id, RpcError::internal_error("client failed"))
        .await;
    let mut saw_cancelled = false;
    loop {
        match client.next().await {
            Incoming::Notification(notification) => {
                let params = notification.params.unwrap();
                assert_eq!(params["update"]["content"]["text"], "outcome:cancelled");
                saw_cancelled = true;
            }
            Incoming::Response(Response::Success { id, result }) => {
                assert_eq!(id, prompt_id);
                assert_eq!(result["stopReason"], "end_turn");
                break;
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(saw_cancelled);

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn failed_permission_resolution_cancels_and_surfaces_error_without_hanging() {
    let backend = Arc::new(FakeBackend::new(PromptMode::Simple {
        reply: "ok".to_string(),
    }));
    backend
        .fail_always_allow
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let (mut client, handle) = initialized_client(backend.clone()).await;
    let session_id = new_session(&mut client, "/tmp/work").await;
    backend.set_mode(
        &session_id,
        PromptMode::Permission {
            interaction_id: "int-fail".to_string(),
            tool_call_id: "call-1".to_string(),
        },
    );

    let prompt_id = client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "run shell"}]
            })),
        )
        .await;
    let permission_id = match client.next().await {
        Incoming::Request(request) => {
            assert_eq!(request.method, "session/request_permission");
            request.id
        }
        other => panic!("unexpected: {other:?}"),
    };
    client
        .send_response(
            permission_id,
            json!({"outcome": {"outcome": "selected", "optionId": "allow_always"}}),
        )
        .await;

    let mut saw_error = false;
    let mut saw_cancelled = false;
    loop {
        match client.next().await {
            Incoming::Notification(notification) => {
                let params = notification.params.unwrap();
                let Some(text) = params["update"]["content"]["text"].as_str() else {
                    continue;
                };
                if text.contains("permission resolution failed") {
                    saw_error = true;
                }
                if text == "outcome:cancelled" {
                    saw_cancelled = true;
                }
            }
            Incoming::Response(Response::Success { id, result }) if id == prompt_id => {
                assert_eq!(result["stopReason"], "end_turn");
                break;
            }
            Incoming::Response(Response::Error { id, error }) if id == prompt_id => {
                panic!("prompt failed: {error:?}");
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(
        saw_error,
        "failed resolution must be surfaced to the client"
    );
    assert!(
        saw_cancelled,
        "failed resolution must fall back to cancelling the interaction"
    );
    {
        let attempts = backend.resolve_attempts.lock().unwrap();
        assert!(attempts.iter().any(|(id, outcome)| {
            id == "int-fail"
                && matches!(
                    outcome,
                    RequestPermissionOutcome::Selected { option_id } if option_id == "allow_always"
                )
        }));
        assert!(attempts.iter().any(|(id, outcome)| {
            id == "int-fail" && matches!(outcome, RequestPermissionOutcome::Cancelled)
        }));
    }

    // The failed interaction was removed: the next prompt with the same
    // interaction id resolves normally instead of staying wedged.
    backend
        .fail_always_allow
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let prompt_id = client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "run again"}]
            })),
        )
        .await;
    let permission_id = match client.next().await {
        Incoming::Request(request) => request.id,
        other => panic!("unexpected: {other:?}"),
    };
    client
        .send_response(
            permission_id,
            json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}}),
        )
        .await;
    loop {
        match client.next().await {
            Incoming::Notification(_) => {}
            Incoming::Response(Response::Success { id, result }) if id == prompt_id => {
                assert_eq!(result["stopReason"], "end_turn");
                break;
            }
            other => panic!("unexpected: {other:?}"),
        }
    }

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

fn parse_stop_reason(update: &Value) -> &str {
    update["update"]["content"]["text"].as_str().unwrap_or("")
}

#[tokio::test]
async fn prompts_across_sessions_run_concurrently_and_same_session_serializes() {
    let backend = Arc::new(FakeBackend::new(PromptMode::Simple {
        reply: "ok".to_string(),
    }));
    let (mut client, handle) = initialized_client(backend.clone()).await;
    let s1 = new_session(&mut client, "/tmp/work").await;
    let s2 = new_session(&mut client, "/tmp/work").await;
    let (started_tx, mut started_rx) = mpsc::unbounded_channel::<String>();
    let release = Arc::new(Semaphore::new(0));
    for session in [&s1, &s2] {
        backend.set_mode(
            session,
            PromptMode::Gate {
                started: started_tx.clone(),
                release: release.clone(),
            },
        );
    }
    let id1 = client
        .send_request(
            "session/prompt",
            Some(json!({"sessionId": s1, "prompt": [{"type": "text", "text": "one"}]})),
        )
        .await;
    let id2 = client
        .send_request(
            "session/prompt",
            Some(json!({"sessionId": s2, "prompt": [{"type": "text", "text": "two"}]})),
        )
        .await;

    let mut started = Vec::new();
    started.push(
        tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    started.push(
        tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    started.sort();
    let mut expected = vec![s1.clone(), s2.clone()];
    expected.sort();
    assert_eq!(started, expected, "both sessions must start before release");

    release.add_permits(2);
    let mut completed = Vec::new();
    let mut updates = Vec::new();
    while completed.len() < 2 {
        match client.next().await {
            Incoming::Notification(notification) => {
                let params = notification.params.unwrap();
                updates.push(parse_stop_reason(&params).to_string());
            }
            Incoming::Response(Response::Success { id, result }) => {
                assert_eq!(result["stopReason"], "end_turn");
                completed.push(id);
            }
            other => panic!("unexpected: {other:?}"),
        }
    }
    assert!(completed.contains(&id1));
    assert!(completed.contains(&id2));
    assert_eq!(updates.len(), 2);

    // Same-session prompts are serialized in arrival order.
    let s3 = new_session(&mut client, "/tmp/work").await;
    let sem3 = Arc::new(Semaphore::new(0));
    backend.set_mode(
        &s3,
        PromptMode::Gate {
            started: started_tx.clone(),
            release: sem3.clone(),
        },
    );
    let first = client
        .send_request(
            "session/prompt",
            Some(json!({"sessionId": s3, "prompt": [{"type": "text", "text": "first"}]})),
        )
        .await;
    let started_first = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started_first, s3);
    let second = client
        .send_request(
            "session/prompt",
            Some(json!({"sessionId": s3, "prompt": [{"type": "text", "text": "second"}]})),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        started_rx.try_recv().is_err(),
        "second same-session prompt must wait for the first"
    );

    sem3.add_permits(1);
    let first_response = loop {
        match client.next().await {
            Incoming::Notification(_) => {}
            Incoming::Response(response) => break response,
            other => panic!("unexpected: {other:?}"),
        }
    };
    match first_response {
        Response::Success { id, result } => {
            assert_eq!(id, first);
            assert_eq!(result["stopReason"], "end_turn");
        }
        other => panic!("unexpected: {other:?}"),
    }
    let started_second = tokio::time::timeout(Duration::from_secs(2), started_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(started_second, s3);
    sem3.add_permits(1);
    let second_response = loop {
        match client.next().await {
            Incoming::Notification(_) => {}
            Incoming::Response(response) => break response,
            other => panic!("unexpected: {other:?}"),
        }
    };
    match second_response {
        Response::Success { id, result } => {
            assert_eq!(id, second);
            assert_eq!(result["stopReason"], "end_turn");
        }
        other => panic!("unexpected: {other:?}"),
    }

    drop(client);
    let _ = tokio::time::timeout(Duration::from_secs(2), handle).await;
}

#[tokio::test]
async fn shutdown_cancels_active_turn_and_rejects_new_requests() {
    let backend = Arc::new(FakeBackend::new(PromptMode::CancelWait));
    let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
    let config = AcpServerConfig {
        max_frame_bytes: loom_acp::DEFAULT_MAX_FRAME_BYTES,
        drain_timeout: Duration::from_millis(300),
    };
    let (mut client, handle) = spawn_acp_with(backend.clone(), config, async move {
        let _ = shutdown_rx.await;
    })
    .await;
    let init = client
        .call_ok("initialize", Some(initialize_params()))
        .await;
    assert_eq!(init["protocolVersion"], 1);
    let session_id = new_session(&mut client, "/tmp/work").await;
    let prompt_id = client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "wait"}]
            })),
        )
        .await;
    let _ = client.next().await; // waiting thought chunk

    shutdown_tx.send(()).unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    match tokio::time::timeout(Duration::from_secs(2), client.next())
        .await
        .unwrap()
    {
        Incoming::Response(Response::Success { id, result }) => {
            assert_eq!(id, prompt_id);
            assert_eq!(result["stopReason"], "cancelled");
        }
        other => panic!("unexpected: {other:?}"),
    }
    {
        let cancels = backend.cancels.lock().unwrap();
        assert_eq!(cancels.len(), 1);
        assert_eq!(cancels[0], session_id);
    }

    let new_id = client
        .send_request("session/new", Some(json!({"cwd": "/tmp/work"})))
        .await;
    let error = match tokio::time::timeout(Duration::from_secs(2), client.next())
        .await
        .unwrap()
    {
        Incoming::Response(Response::Error { id, error }) => {
            assert_eq!(id, new_id);
            error
        }
        other => panic!("unexpected: {other:?}"),
    };
    assert_code(&error, error_codes::INVALID_STATE);

    drop(client);
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("server exits after shutdown")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn oversized_frames_and_client_disconnect_clean_up() {
    let backend = Arc::new(FakeBackend::new(PromptMode::CancelWait));
    let config = AcpServerConfig {
        max_frame_bytes: 64,
        drain_timeout: Duration::from_millis(100),
    };
    let (mut client, handle) =
        spawn_acp_with(backend.clone(), config, std::future::pending::<()>()).await;
    let init_line = serde_json::to_string(
        &loom_acp::Request::new(1, "initialize").with_params(initialize_params()),
    )
    .unwrap();
    assert!(init_line.len() > 64);
    client.send_raw_line(&init_line).await;
    match client.next().await {
        Incoming::Response(Response::Error { id, error }) => {
            assert_eq!(id, RequestId::Null);
            assert_code(&error, error_codes::INVALID_REQUEST);
            assert!(error.message.contains("maximum size"));
        }
        other => panic!("unexpected: {other:?}"),
    }
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("server exits after oversized frame")
        .unwrap()
        .unwrap();

    // Disconnect during an active turn cancels the backend and releases work.
    let backend = Arc::new(FakeBackend::new(PromptMode::CancelWait));
    let (mut client, handle) = spawn_acp(backend.clone()).await;
    let init = client
        .call_ok("initialize", Some(initialize_params()))
        .await;
    assert_eq!(init["protocolVersion"], 1);
    let session_id = new_session(&mut client, "/tmp/work").await;
    let _ = client
        .send_request(
            "session/prompt",
            Some(json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "wait"}]
            })),
        )
        .await;
    let _ = client.next().await;
    drop(client);
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("server exits after disconnect")
        .unwrap()
        .unwrap();
    assert_eq!(backend.cancels.lock().unwrap().as_slice(), [session_id]);
}

struct StalledWriter {
    started: Arc<tokio::sync::Notify>,
}

impl tokio::io::AsyncWrite for StalledWriter {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        _buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.started.notify_one();
        std::task::Poll::Pending
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Pending
    }
}

#[tokio::test]
async fn shutdown_returns_within_drain_timeout_when_writer_is_stalled() {
    use tokio::io::AsyncWriteExt;

    let backend = Arc::new(FakeBackend::new(PromptMode::Simple {
        reply: "ok".to_string(),
    }));
    let started = Arc::new(tokio::sync::Notify::new());
    let writer = StalledWriter {
        started: Arc::clone(&started),
    };
    let (client_stream, server_stream) = tokio::io::duplex(4096);
    let (server_read, _) = tokio::io::split(server_stream);
    let (_, mut client_write) = tokio::io::split(client_stream);
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
    let config = AcpServerConfig {
        max_frame_bytes: 16 * 1024,
        drain_timeout: Duration::from_millis(50),
    };

    let handle = tokio::spawn(async move {
        loom_acp::AcpServer::new(backend)
            .with_config(config)
            .serve_with_shutdown(server_read, writer, async {
                let _ = shutdown_rx.await;
            })
            .await
    });

    // Send initialize so writer_task enters poll_write and stalls forever.
    let init = serde_json::to_string(
        &loom_acp::Request::new(1, "initialize").with_params(initialize_params()),
    )
    .unwrap();
    client_write.write_all(init.as_bytes()).await.unwrap();
    client_write.write_all(b"\n").await.unwrap();
    client_write.flush().await.unwrap();

    tokio::time::timeout(Duration::from_secs(2), started.notified())
        .await
        .expect("writer task entered stalled poll_write");

    let _ = shutdown_tx.send(());
    drop(client_write);

    tokio::time::timeout(Duration::from_millis(500), handle)
        .await
        .expect("serve_with_shutdown must return promptly when writer is stalled")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn server_reaps_many_sequential_requests_and_shuts_down_cleanly() {
    let backend = Arc::new(FakeBackend::new(PromptMode::Simple {
        reply: "ok".to_string(),
    }));
    let (mut client, handle) = initialized_client(backend).await;

    for i in 1..=64 {
        let session_id = new_session(&mut client, &format!("/tmp/work-{i}")).await;
        assert_eq!(session_id, format!("s-{i}"));
    }

    drop(client);
    tokio::time::timeout(Duration::from_secs(2), handle)
        .await
        .expect("server exits cleanly after many requests")
        .unwrap()
        .unwrap();
}
