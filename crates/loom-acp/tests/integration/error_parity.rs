//! Regression tests for ACP parity with `ToolResult.synthetic`,
//! sanitized `ToolResult.failure`, and `SessionInfo.last_error`.

use crate::support;
use std::sync::Arc;

use crate::support::fake_app_server::session_event_notification;
use crate::support::{initialize_params, spawn_acp};
use loom_acp::{AppClientBackend, Incoming, Response, SessionUpdate, ToolCallStatus, methods};
use loom_core::{
    ErrorDisposition, ErrorKind, ErrorPhase, ErrorVisibility, FailureOrigin, FailureRecord,
    LoomError, SideEffectState, ToolFailure,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const SECRET: &str = "sk-proj-1234567890abcdefghijklmnop";

async fn send_line(writer: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>, value: Value) {
    let mut line = serde_json::to_string(&value).unwrap();
    line.push('\n');
    writer.write_all(line.as_bytes()).await.unwrap();
    writer.flush().await.unwrap();
}

async fn recv_line(
    lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
) -> Value {
    let line = lines.next_line().await.unwrap().expect("json-rpc line");
    serde_json::from_str(&line).unwrap()
}

fn snapshot(
    session_id: &str,
    seq: u64,
    active_turn: Value,
    last_error: Option<FailureRecord>,
) -> Value {
    json!({
        "session_id": session_id,
        "log_epoch": 1,
        "seq": seq,
        "status": "idle",
        "active_turn": active_turn,
        "info": {
            "id": session_id,
            "last_error": last_error,
        },
        "messages": [],
        "pending_interactions": []
    })
}

async fn drive_prompt(
    acp: &mut support::AcpTestClient,
    session_id: &str,
) -> (Value, Vec<SessionUpdate>) {
    let req_id = acp
        .send_request(
            methods::SESSION_PROMPT,
            Some(json!({
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "go"}]
            })),
        )
        .await;
    let mut updates = Vec::new();
    loop {
        match acp.next().await {
            Incoming::Notification(n) if n.method == methods::SESSION_UPDATE => {
                let raw = n.params.unwrap()["update"].clone();
                updates.push(serde_json::from_value(raw).unwrap());
            }
            Incoming::Response(Response::Success { id, result, .. }) if id == req_id => {
                return (result, updates);
            }
            other => panic!("unexpected ACP message: {other:?}"),
        }
    }
}

#[tokio::test]
async fn tool_end_preserves_synthetic_and_sanitized_failure_and_state_changed_surfaces_last_error()
{
    let (client_stream, server_stream) = tokio::io::duplex(65536);
    let (server_read, mut server_write) = tokio::io::split(server_stream);
    let mut server_lines = BufReader::new(server_read).lines();

    let server = tokio::spawn(async move {
        let init = recv_line(&mut server_lines).await;
        send_line(
            &mut server_write,
            json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": support::fake_app_server::initialize_result(None)
            }),
        )
        .await;

        let create = recv_line(&mut server_lines).await;
        send_line(
            &mut server_write,
            json!({
                "jsonrpc": "2.0",
                "id": create["id"],
                "result": {"session_id": "s1"}
            }),
        )
        .await;

        let sub = recv_line(&mut server_lines).await;
        send_line(
            &mut server_write,
            json!({
                "jsonrpc": "2.0",
                "id": sub["id"],
                "result": {"snapshot": snapshot("s1", 1, Value::Null, None), "replayed": false}
            }),
        )
        .await;

        let prompt = recv_line(&mut server_lines).await;
        send_line(
            &mut server_write,
            json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": {"turn_id": "t1", "queued": false}
            }),
        )
        .await;

        let tool_failure = ToolFailure {
            origin: FailureOrigin::Tool,
            kind: ErrorKind::ToolError,
            phase: Some(ErrorPhase::Tool),
            retryable: false,
            side_effect: SideEffectState::None,
            code: Some(format!("bad:{SECRET}")),
            hint: Some(format!("check token {SECRET} {}", "x".repeat(300))),
        };
        send_line(
            &mut server_write,
            session_event_notification(
                "s1",
                1,
                2,
                json!({
                    "type": "tool_end",
                    "tool_call_id": "c1",
                    "tool_name": "read",
                    "result": {
                        "content": [{"type": "text", "text": "blocked"}],
                        "is_error": true,
                        "synthetic": true,
                        "failure": tool_failure
                    },
                    "is_error": true,
                    "error": {"kind": "tool_error", "message": "synthetic failure"}
                }),
            ),
        )
        .await;

        let audit_only = FailureRecord::from_error(
            &LoomError::new(ErrorKind::Internal, "secret internal detail"),
            FailureOrigin::Harness,
            ErrorDisposition::HostOnly,
            SideEffectState::None,
            ErrorVisibility::AuditOnly,
        );
        let visible = FailureRecord::from_error(
            &LoomError::new(
                ErrorKind::Upstream,
                format!("provider failed with {SECRET}"),
            ),
            FailureOrigin::Provider,
            ErrorDisposition::AbortTurn,
            SideEffectState::Unknown,
            ErrorVisibility::User,
        )
        .with_code("rate_limit")
        .with_hint("retry later");

        // AuditOnly must be suppressed.
        send_line(
            &mut server_write,
            session_event_notification(
                "s1",
                1,
                3,
                json!({
                    "type": "state_changed",
                    "info": {"last_error": audit_only}
                }),
            ),
        )
        .await;

        // Visible last_error sent twice must deduplicate.
        for seq in [4, 5] {
            send_line(
                &mut server_write,
                session_event_notification(
                    "s1",
                    1,
                    seq,
                    json!({
                        "type": "state_changed",
                        "info": {"last_error": visible}
                    }),
                ),
            )
            .await;
        }

        send_line(
            &mut server_write,
            session_event_notification(
                "s1",
                1,
                6,
                json!({"type": "turn_start", "turn_id": "t1", "index": 0}),
            ),
        )
        .await;
        send_line(
            &mut server_write,
            session_event_notification(
                "s1",
                1,
                7,
                json!({"type": "agent_end", "reason": "completed"}),
            ),
        )
        .await;
        let _ = server_lines.next_line().await;
    });

    let backend = Arc::new(
        AppClientBackend::connect_stream(client_stream)
            .await
            .unwrap(),
    );
    let (mut acp, acp_handle) = spawn_acp(backend).await;

    acp.call_ok(methods::INITIALIZE, Some(initialize_params()))
        .await;
    let created = acp
        .call_ok(methods::SESSION_NEW, Some(json!({"cwd": "/tmp"})))
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_string();

    let (prompt_result, updates) = drive_prompt(&mut acp, &session_id).await;
    assert_eq!(prompt_result["stopReason"], "end_turn");

    let tool_update = updates
        .iter()
        .find_map(|u| match u {
            SessionUpdate::ToolCallUpdate {
                status: Some(ToolCallStatus::Failed),
                raw_output: Some(raw),
                ..
            } => Some(raw),
            _ => None,
        })
        .expect("failed ToolCallUpdate");
    assert_eq!(tool_update["synthetic"], true);
    let failure_json = serde_json::to_string(&tool_update["failure"]).unwrap();
    assert!(
        !failure_json.contains(SECRET),
        "secret leaked in failure: {failure_json}"
    );
    assert!(
        tool_update["failure"]["hint"]
            .as_str()
            .unwrap()
            .chars()
            .count()
            <= 240,
        "hint must be bounded"
    );

    let chunks: Vec<String> = updates
        .iter()
        .filter_map(|u| match u {
            SessionUpdate::AgentMessageChunk { content } => Some(
                serde_json::to_value(content).unwrap()["text"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        chunks.len(),
        1,
        "AuditOnly must be suppressed and duplicate last_error deduplicated, got: {chunks:?}"
    );
    assert!(
        !chunks[0].contains(SECRET),
        "secret leaked in chunk: {}",
        chunks[0]
    );
    assert!(chunks[0].contains("[rate_limit]"));
    assert!(chunks[0].contains("(hint: retry later)"));

    drop(acp);
    let _ = acp_handle.await;
    let _ = server.await;
}

#[tokio::test]
async fn resync_snapshot_with_last_error_surfaces_error_and_returns_refusal() {
    let (client_stream, server_stream) = tokio::io::duplex(65536);
    let (server_read, mut server_write) = tokio::io::split(server_stream);
    let mut server_lines = BufReader::new(server_read).lines();

    let server = tokio::spawn(async move {
        let init = recv_line(&mut server_lines).await;
        send_line(
            &mut server_write,
            json!({
                "jsonrpc": "2.0",
                "id": init["id"],
                "result": support::fake_app_server::initialize_result(None)
            }),
        )
        .await;
        let create = recv_line(&mut server_lines).await;
        send_line(
            &mut server_write,
            json!({
                "jsonrpc": "2.0",
                "id": create["id"],
                "result": {"session_id": "s1"}
            }),
        )
        .await;
        let sub = recv_line(&mut server_lines).await;
        send_line(
            &mut server_write,
            json!({
                "jsonrpc": "2.0",
                "id": sub["id"],
                "result": {"snapshot": snapshot("s1", 1, Value::Null, None), "replayed": false}
            }),
        )
        .await;
        let prompt = recv_line(&mut server_lines).await;
        send_line(
            &mut server_write,
            json!({
                "jsonrpc": "2.0",
                "id": prompt["id"],
                "result": {"turn_id": "t1", "queued": false}
            }),
        )
        .await;

        // Gap event triggers session/resume.
        send_line(
            &mut server_write,
            session_event_notification(
                "s1",
                1,
                5,
                json!({"type": "turn_start", "turn_id": "t1", "index": 0}),
            ),
        )
        .await;

        let resume = recv_line(&mut server_lines).await;
        let last_error = FailureRecord::from_error(
            &LoomError::new(ErrorKind::Upstream, "turn crashed during gap"),
            FailureOrigin::Provider,
            ErrorDisposition::AbortTurn,
            SideEffectState::None,
            ErrorVisibility::User,
        );
        send_line(
            &mut server_write,
            json!({
                "jsonrpc": "2.0",
                "id": resume["id"],
                "result": {"snapshot": snapshot("s1", 6, Value::Null, Some(last_error)), "replayed": false}
            }),
        )
        .await;
        let _ = server_lines.next_line().await;
    });

    let backend = Arc::new(
        AppClientBackend::connect_stream(client_stream)
            .await
            .unwrap(),
    );
    let (mut acp, acp_handle) = spawn_acp(backend).await;

    acp.call_ok(methods::INITIALIZE, Some(initialize_params()))
        .await;
    let created = acp
        .call_ok(methods::SESSION_NEW, Some(json!({"cwd": "/tmp"})))
        .await;
    let session_id = created["sessionId"].as_str().unwrap().to_string();

    let (prompt_result, updates) = drive_prompt(&mut acp, &session_id).await;
    assert_eq!(prompt_result["stopReason"], "refusal");

    let text = serde_json::to_string(&updates).unwrap();
    assert!(text.contains("turn crashed during gap"), "updates: {text}");

    drop(acp);
    let _ = acp_handle.await;
    let _ = server.await;
}
