use std::time::Duration;

use loom_app_client::{
    AppClient, ClientConfig, ClientError, ClientEvent, EventStream, RpcError, SessionEvent,
    SessionEventParams, connect_stream, error_codes, methods,
};
use loom_core::{ErrorKind, LoomError};
use loom_protocol::{parse_frame_bytes, read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::time::timeout;

struct Peer {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
}

impl Peer {
    fn new(stream: DuplexStream) -> Self {
        let (reader, writer) = tokio::io::split(stream);
        Self {
            reader: BufReader::new(reader),
            writer,
        }
    }

    async fn read_line(&mut self) -> Option<Value> {
        let frame = read_frame(&mut self.reader, 4 * 1024 * 1024)
            .await
            .expect("frame read")?;
        let line = parse_frame_bytes(&frame).expect("utf8 frame");
        Some(serde_json::from_str(line).expect("json frame"))
    }

    async fn send(&mut self, value: &Value) {
        let line = serde_json::to_string(value).expect("serialize frame");
        write_frame(&mut self.writer, &line)
            .await
            .expect("write frame");
    }

    async fn send_raw(&mut self, raw: &str) {
        let mut bytes = raw.as_bytes().to_vec();
        bytes.push(b'\n');
        self.writer.write_all(&bytes).await.expect("write raw");
        self.writer.flush().await.expect("flush raw");
    }

    async fn send_raw_bytes(&mut self, raw: &[u8]) {
        self.writer.write_all(raw).await.expect("write raw bytes");
        self.writer.write_all(b"\n").await.expect("write newline");
        self.writer.flush().await.expect("flush raw bytes");
    }

    async fn send_notification(&mut self, method: &str, params: Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await;
    }
}

async fn connect_pair() -> (AppClient, EventStream, Peer) {
    let (client_io, peer_io) = tokio::io::duplex(1024 * 1024);
    let (client, events) = connect_stream(client_io, ClientConfig::new("test-client", "0.4.0"))
        .await
        .expect("connect");
    (client, events, Peer::new(peer_io))
}

fn session_event(session_id: &str, seq: u64, event_id: &str, event: SessionEvent) -> Value {
    serde_json::to_value(SessionEventParams {
        session_id: session_id.to_string(),
        log_epoch: 1,
        seq,
        event_id: event_id.to_string(),
        timestamp: 100 + seq,
        execution: None,
        frame: None,
        event,
    })
    .expect("serialize session event")
}

async fn next_event(events: &mut EventStream) -> ClientEvent {
    timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("event timeout")
        .expect("event stream ended")
}

#[tokio::test]
async fn initialize_returns_typed_result() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { client.initialize().await }
    });
    let request = peer.read_line().await.expect("initialize request");
    assert_eq!(request["method"], methods::INITIALIZE);
    assert_eq!(request["params"]["client_info"]["name"], "test-client");
    assert_eq!(request["params"]["client_info"]["version"], "0.4.0");
    assert_eq!(request["params"]["protocol_version"], 1);
    assert!(request["params"].get("capabilities").is_none());

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "server_info": {"name": "test-server", "version": "0.1.0"},
            "protocol_version": 1,
            "api_version": 1,
            "capabilities": {"attachments": true, "compaction_events": true}
        }
    }))
    .await;

    let result = task.await.expect("join").expect("initialize result");
    assert_eq!(result.protocol_version, 1);
    assert_eq!(result.api_version, 1);
    assert_eq!(result.server_info.name, "test-server");
    assert_eq!(result.server_info.version, "0.1.0");
    assert!(result.capabilities.attachments);
    assert!(result.capabilities.compaction_events);
    assert!(result.workspace.is_none());
}

#[tokio::test]
async fn initialize_parses_workspace_metadata() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { client.initialize().await }
    });
    let request = peer.read_line().await.expect("initialize request");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "server_info": {"name": "test-server", "version": "0.1.0"},
            "protocol_version": 1,
            "api_version": 1,
            "capabilities": {"attachments": true},
            "workspace": {"root": "/tmp/project", "name": "project"}
        }
    }))
    .await;

    let result = task.await.expect("join").expect("initialize result");
    let workspace = result.workspace.expect("workspace metadata");
    assert_eq!(workspace.root, "/tmp/project");
    assert_eq!(workspace.name.as_deref(), Some("project"));
}

#[tokio::test]
async fn concurrent_requests_resolve_out_of_order() {
    let (client, _events, mut peer) = connect_pair().await;
    let first_task = tokio::spawn({
        let client = client.clone();
        async move { client.request_raw("one", None).await }
    });
    let second_task = tokio::spawn({
        let client = client.clone();
        async move { client.request_raw("two", None).await }
    });

    let first = peer.read_line().await.expect("first request");
    let second = peer.read_line().await.expect("second request");
    let first_id = first["id"].as_i64().expect("numeric id");
    let second_id = second["id"].as_i64().expect("numeric id");
    assert_eq!(first_id + 1, second_id);
    let first_method = first["method"].as_str().expect("method").to_string();
    let second_method = second["method"].as_str().expect("method").to_string();
    assert_ne!(first_method, second_method);

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": second["id"],
        "result": {"which": second_method},
    }))
    .await;
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": first["id"],
        "result": {"which": first_method},
    }))
    .await;

    let (first_result, second_result) = tokio::join!(first_task, second_task);
    assert_eq!(first_result.unwrap().unwrap(), json!({"which": "one"}));
    assert_eq!(second_result.unwrap().unwrap(), json!({"which": "two"}));
}

#[tokio::test]
async fn rpc_error_preserves_code_message_and_data() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { client.request_raw("attachment/commit", None).await }
    });
    let request = peer.read_line().await.expect("request");
    let detail = LoomError::new(ErrorKind::InvalidRequest, "missing chunk");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "error": {
            "code": error_codes::ATTACHMENT_ERROR,
            "message": "upload failed",
            "data": serde_json::to_value(&detail).unwrap(),
        }
    }))
    .await;

    let error = task.await.expect("join").expect_err("rpc error");
    assert!(!error.is_disconnected());
    assert!(error.to_string().contains("upload failed"));
    let rpc: &RpcError = error.as_rpc().expect("rpc error");
    assert_eq!(rpc.code, error_codes::ATTACHMENT_ERROR);
    assert_eq!(rpc.message, "upload failed");
    assert_eq!(rpc.data.as_ref(), Some(&detail));
}

#[tokio::test]
async fn session_events_and_unknown_notifications_are_routed_in_order() {
    let (client, mut events, mut peer) = connect_pair().await;
    let first = session_event("sess-1", 1, "e1", SessionEvent::AgentStart);
    let second = session_event(
        "sess-1",
        2,
        "e2",
        SessionEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed,
        },
    );
    peer.send_notification(methods::SESSION_EVENT, first.clone())
        .await;
    peer.send_notification("custom/ping", json!({"value": 7}))
        .await;
    peer.send_notification(methods::SESSION_EVENT, second.clone())
        .await;

    match next_event(&mut events).await {
        ClientEvent::Session(params) => {
            assert_eq!(params.seq, 1);
            assert_eq!(serde_json::to_value(&params).unwrap(), first);
        }
        other => panic!("expected session event, got {other:?}"),
    }
    assert_eq!(
        next_event(&mut events).await,
        ClientEvent::Notification {
            method: "custom/ping".to_string(),
            params: Some(json!({"value": 7})),
        }
    );
    match next_event(&mut events).await {
        ClientEvent::Session(params) => {
            assert_eq!(params.seq, 2);
            assert_eq!(serde_json::to_value(&params).unwrap(), second);
        }
        other => panic!("expected session event, got {other:?}"),
    }
    assert!(client.is_connected());
}

#[tokio::test]
async fn malformed_notifications_do_not_kill_the_stream() {
    let (client, mut events, mut peer) = connect_pair().await;
    peer.send_notification(methods::SESSION_EVENT, json!({"bogus": true}))
        .await;
    peer.send_raw("{not json").await;
    let valid = session_event("sess-1", 1, "e1", SessionEvent::AgentStart);
    peer.send_notification(methods::SESSION_EVENT, valid).await;

    match next_event(&mut events).await {
        ClientEvent::ProtocolError(error) => {
            assert_eq!(error.code, error_codes::INVALID_PARAMS);
        }
        other => panic!("expected protocol error, got {other:?}"),
    }
    match next_event(&mut events).await {
        ClientEvent::ProtocolError(error) => {
            assert_eq!(error.code, error_codes::PARSE_ERROR);
        }
        other => panic!("expected protocol error, got {other:?}"),
    }
    match next_event(&mut events).await {
        ClientEvent::Session(params) => assert_eq!(params.seq, 1),
        other => panic!("expected session event, got {other:?}"),
    }
    assert!(client.is_connected());
}

#[tokio::test]
async fn invalid_utf8_frame_fails_pending_and_closes_connection() {
    let (client, mut events, mut peer) = connect_pair().await;
    let pending_task = tokio::spawn({
        let client = client.clone();
        async move { client.request_raw("pending", None).await }
    });
    let request = peer.read_line().await.expect("pending request");
    assert_eq!(request["method"], "pending");
    peer.send_raw_bytes(&[0xff, 0xfe]).await;

    let error = pending_task
        .await
        .expect("join")
        .expect_err("pending error");
    assert!(error.is_disconnected());
    match next_event(&mut events).await {
        ClientEvent::Disconnected(Some(detail)) => {
            assert!(detail.contains("UTF-8"), "detail: {detail}");
        }
        other => panic!("expected disconnect detail, got {other:?}"),
    }
    assert!(!client.is_connected());
}

#[tokio::test]
async fn server_close_fails_pending_and_subsequent_requests() {
    let (client, mut events, mut peer) = connect_pair().await;
    let pending_task = tokio::spawn({
        let client = client.clone();
        async move { client.request_raw("pending", None).await }
    });
    let request = peer.read_line().await.expect("pending request");
    assert_eq!(request["method"], "pending");
    drop(peer);

    let error = pending_task
        .await
        .expect("join")
        .expect_err("pending error");
    assert_eq!(error, ClientError::Disconnected);
    assert!(error.is_disconnected());
    assert_eq!(
        next_event(&mut events).await,
        ClientEvent::Disconnected(None)
    );
    assert_eq!(
        timeout(Duration::from_secs(5), events.recv())
            .await
            .expect("stream close timeout"),
        None
    );
    assert!(!client.is_connected());
    let error = client
        .request_raw("after-close", None)
        .await
        .expect_err("post-close error");
    assert_eq!(error, ClientError::Disconnected);
}

#[tokio::test]
async fn dropped_request_does_not_break_later_requests() {
    let (client, _events, mut peer) = connect_pair().await;
    let timed_out = timeout(Duration::from_millis(20), client.request_raw("slow", None)).await;
    assert!(timed_out.is_err());

    let slow = peer.read_line().await.expect("slow request");
    assert_eq!(slow["method"], "slow");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": slow["id"],
        "result": {"late": true},
    }))
    .await;

    let next_task = tokio::spawn({
        let client = client.clone();
        async move { client.request_raw("fast", None).await }
    });
    let next = peer.read_line().await.expect("fast request");
    assert_eq!(next["method"], "fast");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": next["id"],
        "result": {"ok": true},
    }))
    .await;
    assert_eq!(
        next_task.await.expect("join").expect("fast result"),
        json!({"ok": true})
    );
}

#[tokio::test]
async fn dropping_last_handles_stops_background_tasks() {
    let (client, events, mut peer) = connect_pair().await;
    drop(client);
    drop(events);
    let frame = timeout(Duration::from_secs(5), peer.read_line())
        .await
        .expect("transport should close after drop");
    assert!(frame.is_none());
}

#[test]
fn app_client_is_send_sync_clone() {
    fn assert_traits<T: Send + Sync + Clone>() {}
    assert_traits::<AppClient>();
}
