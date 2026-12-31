use std::time::Duration;

use loom_app_client::{
    AppClient, ClientConfig, EventStream, SessionTreeNode, connect_stream, methods,
};
use loom_protocol::{parse_frame_bytes, read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};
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
}

async fn connect_pair() -> (AppClient, EventStream, Peer) {
    let (client_io, peer_io) = tokio::io::duplex(1024 * 1024);
    let (client, events) = connect_stream(client_io, ClientConfig::new("test-client", "0.4.0"))
        .await
        .expect("connect");
    (client, events, Peer::new(peer_io))
}

#[tokio::test]
async fn session_tree_request_and_result_roundtrip() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { client.session_tree("s1").await }
    });
    let request = peer.read_line().await.expect("session/tree request");
    assert_eq!(request["method"], methods::SESSION_TREE);
    assert_eq!(request["params"], json!({"session_id": "s1"}));

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "session_id": "s1",
            "leaf": "a1",
            "active_path": ["u1", "a1"],
            "nodes": [
                {
                    "id": "u1",
                    "kind": "message",
                    "role": "user",
                    "label": "hello",
                    "user_label": "pin",
                    "on_path": true
                },
                {
                    "id": "a1",
                    "parent_id": "u1",
                    "kind": "message",
                    "role": "assistant",
                    "label": "hi",
                    "on_path": true
                },
                {
                    "id": "bs1",
                    "parent_id": "u1",
                    "kind": "branch_summary",
                    "label": "abandoned",
                    "summary": "abandoned branch",
                    "on_path": false
                }
            ]
        }
    }))
    .await;

    let result = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join")
        .expect("result");
    assert_eq!(result.session_id, "s1");
    assert_eq!(result.leaf.as_deref(), Some("a1"));
    assert_eq!(result.active_path, vec!["u1", "a1"]);
    assert_eq!(
        result.nodes,
        vec![
            SessionTreeNode {
                id: "u1".into(),
                parent_id: None,
                kind: "message".into(),
                role: Some("user".into()),
                label: Some("hello".into()),
                user_label: Some("pin".into()),
                summary: None,
                on_path: true,
            },
            SessionTreeNode {
                id: "a1".into(),
                parent_id: Some("u1".into()),
                kind: "message".into(),
                role: Some("assistant".into()),
                label: Some("hi".into()),
                user_label: None,
                summary: None,
                on_path: true,
            },
            SessionTreeNode {
                id: "bs1".into(),
                parent_id: Some("u1".into()),
                kind: "branch_summary".into(),
                role: None,
                label: Some("abandoned".into()),
                user_label: None,
                summary: Some("abandoned branch".into()),
                on_path: false,
            },
        ]
    );
}

#[tokio::test]
async fn session_switch_leaf_serializes_flag_and_parses_optional_summary() {
    let (client, _events, mut peer) = connect_pair().await;

    let first = tokio::spawn({
        let client = client.clone();
        async move { client.session_switch_leaf("s1", "u1", true).await }
    });
    let request = peer.read_line().await.expect("switch_leaf request");
    assert_eq!(request["method"], methods::SESSION_SWITCH_LEAF);
    assert_eq!(
        request["params"],
        json!({"session_id": "s1", "entry_id": "u1", "summarize": true})
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"session_id": "s1", "leaf": "bs1", "summary": "branch summary"}
    }))
    .await;
    let result = first.await.expect("join").expect("result");
    assert_eq!(result.session_id, "s1");
    assert_eq!(result.leaf.as_deref(), Some("bs1"));
    assert_eq!(result.summary.as_deref(), Some("branch summary"));

    let second = tokio::spawn({
        let client = client.clone();
        async move { client.session_switch_leaf("s1", "a1", false).await }
    });
    let request = peer.read_line().await.expect("switch_leaf request");
    assert_eq!(
        request["params"],
        json!({"session_id": "s1", "entry_id": "a1", "summarize": false})
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"session_id": "s1", "leaf": "a1"}
    }))
    .await;
    let result = second.await.expect("join").expect("result");
    assert_eq!(result.session_id, "s1");
    assert_eq!(result.leaf.as_deref(), Some("a1"));
    assert_eq!(result.summary, None);
}

#[tokio::test]
async fn session_switch_leaf_preserves_structured_rpc_error() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { client.session_switch_leaf("s1", "missing", false).await }
    });
    let request = peer.read_line().await.expect("switch_leaf request");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "error": {
            "code": loom_app_client::error_codes::INVALID_PARAMS,
            "message": "unknown session entry: missing",
            "data": {
                "kind": "invalid_request",
                "message": "unknown session entry: missing",
                "retryable": false
            }
        }
    }))
    .await;
    let error = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join")
        .expect_err("expected rpc error");
    let loom_app_client::ClientError::Rpc(rpc) = error else {
        panic!("expected rpc error, got {error:?}");
    };
    assert_eq!(rpc.code, loom_app_client::error_codes::INVALID_PARAMS);
    let data = rpc.data.expect("structured error data");
    assert_eq!(data.kind, loom_core::ErrorKind::InvalidRequest);
    assert_eq!(data.message, "unknown session entry: missing");
}

#[tokio::test]
async fn session_history_serializes_options_and_parses_page() {
    let (client, _events, mut peer) = connect_pair().await;

    let task = tokio::spawn({
        let client = client.clone();
        async move { client.session_history("s1", Some("e3"), Some(2)).await }
    });
    let request = peer.read_line().await.expect("session/history request");
    assert_eq!(request["method"], methods::SESSION_HISTORY);
    assert_eq!(
        request["params"],
        json!({"session_id": "s1", "before_entry_id": "e3", "limit": 2})
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "session_id": "s1",
            "leaf": "e4",
            "messages": [
                {"entry_id": "e1", "message": {"role": "user", "content": []}},
                {"entry_id": "e2", "message": {"role": "assistant", "content": []}}
            ],
            "next_cursor": "e1"
        }
    }))
    .await;
    let result = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join")
        .expect("result");
    assert_eq!(result.session_id, "s1");
    assert_eq!(result.leaf.as_deref(), Some("e4"));
    assert_eq!(result.messages.len(), 2);
    assert_eq!(result.messages[0].entry_id.as_deref(), Some("e1"));
    assert_eq!(result.messages[1].entry_id.as_deref(), Some("e2"));
    assert_eq!(result.next_cursor.as_deref(), Some("e1"));

    let minimal = tokio::spawn({
        let client = client.clone();
        async move { client.session_history("s1", None, None).await }
    });
    let request = peer.read_line().await.expect("minimal history request");
    assert_eq!(request["params"], json!({"session_id": "s1"}));
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"session_id": "s1", "messages": []}
    }))
    .await;
    let result = timeout(Duration::from_secs(5), minimal)
        .await
        .expect("timeout")
        .expect("join")
        .expect("result");
    assert_eq!(result.leaf, None);
    assert!(result.messages.is_empty());
    assert_eq!(result.next_cursor, None);
}
