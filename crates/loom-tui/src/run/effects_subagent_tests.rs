use std::time::Duration;

use loom_app_client::{AppClient, ClientConfig, EventStream, connect_stream};
use loom_protocol::{parse_frame_bytes, read_frame, write_frame};
use serde_json::{Value, json};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf};
use tokio::time::timeout;

use super::effects::{execute_effect, open_session};
use crate::app::{RpcEffect, RpcOutcome, SUBAGENT_HISTORY_LIMIT, SessionTarget};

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
        let frame = read_frame(&mut self.reader, 1024 * 1024)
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
async fn load_subagent_history_effect_reads_child_session_with_bounded_limit() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move {
            execute_effect(
                RpcEffect::LoadSubagentHistory {
                    session_id: "child-1".to_string(),
                    load_id: 7,
                },
                &client,
                "parent-session",
            )
            .await
        }
    });
    let request = peer.read_line().await.expect("session/history request");
    assert_eq!(request["method"], "session/history");
    assert_eq!(request["params"]["session_id"], "child-1");
    assert!(request["params"].get("before_entry_id").is_none());
    assert_eq!(
        request["params"]["limit"],
        u64::from(SUBAGENT_HISTORY_LIMIT)
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "session_id": "child-1",
            "messages": [],
            "next_cursor": null
        }
    }))
    .await;
    let outcome = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join");
    match outcome {
        RpcOutcome::ChildSessionHistory {
            session_id,
            load_id,
            result: Ok(page),
        } => {
            assert_eq!(session_id, "child-1");
            assert_eq!(load_id, 7);
            assert_eq!(page.session_id, "child-1");
            assert!(page.messages.is_empty());
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

#[tokio::test]
async fn refresh_commands_effect_calls_command_list_for_current_session() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { execute_effect(RpcEffect::RefreshCommands, &client, "parent-session").await }
    });
    let request = peer.read_line().await.expect("command/list request");
    assert_eq!(request["method"], "command/list");
    assert_eq!(request["params"]["session_id"], "parent-session");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "commands": [
                {
                    "name": "lint",
                    "description": "Run linter",
                    "kind": "extension",
                    "output_action": "display"
                }
            ]
        }
    }))
    .await;
    let outcome = timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join");
    match outcome {
        RpcOutcome::Commands {
            session_id,
            result: Ok(list),
        } => {
            assert_eq!(session_id, "parent-session");
            assert_eq!(list.commands.len(), 1);
            assert_eq!(list.commands[0].name, "lint");
        }
        other => panic!("unexpected outcome: {other:?}"),
    }
}

fn snapshot_json(session_id: &str) -> Value {
    json!({
        "session_id": session_id,
        "log_epoch": 1,
        "seq": 0,
        "status": "idle",
        "info": {},
        "messages": []
    })
}

#[tokio::test]
async fn open_session_skips_optional_lists_when_methods_not_advertised() {
    let (client, _events, mut peer) = connect_pair().await;
    let init_task = tokio::spawn({
        let client = client.clone();
        async move { client.initialize().await.expect("initialize") }
    });
    let initialize = peer.read_line().await.expect("initialize request");
    assert_eq!(initialize["method"], "initialize");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": initialize["id"],
        "result": {
            "server_info": {"name": "test", "version": "0.1.0"},
            "protocol_version": 1,
            "capabilities": {"methods": []}
        }
    }))
    .await;
    timeout(Duration::from_secs(5), init_task)
        .await
        .expect("initialize timeout")
        .expect("join");

    let task = tokio::spawn({
        let client = client.clone();
        async move { open_session(&client, &SessionTarget::Resume("s1".to_string())).await }
    });
    let subscribe = peer.read_line().await.expect("session/subscribe request");
    assert_eq!(subscribe["method"], "session/subscribe");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": subscribe["id"],
        "result": {"snapshot": snapshot_json("s1"), "replayed": false}
    }))
    .await;
    let opened = timeout(Duration::from_secs(5), task)
        .await
        .expect("open timeout")
        .expect("join")
        .expect("opened");
    assert_eq!(opened.session_id, "s1");
    assert!(opened.commands.is_empty());
    assert!(opened.models.is_empty());
    assert!(opened.capabilities.methods.is_empty());
    assert!(
        timeout(Duration::from_millis(100), peer.read_line())
            .await
            .is_err(),
        "no command/list or model/list request is sent when not advertised"
    );
}

#[tokio::test]
async fn open_session_tolerates_failed_advertised_command_and_model_lists() {
    let (client, _events, mut peer) = connect_pair().await;
    let init_task = tokio::spawn({
        let client = client.clone();
        async move { client.initialize().await.expect("initialize") }
    });
    let initialize = peer.read_line().await.expect("initialize request");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": initialize["id"],
        "result": {
            "server_info": {"name": "test", "version": "0.1.0"},
            "protocol_version": 1,
            "capabilities": {"methods": ["command/list", "model/list"]}
        }
    }))
    .await;
    timeout(Duration::from_secs(5), init_task)
        .await
        .expect("initialize timeout")
        .expect("join");

    let task = tokio::spawn({
        let client = client.clone();
        async move { open_session(&client, &SessionTarget::Resume("s1".to_string())).await }
    });
    let subscribe = peer.read_line().await.expect("session/subscribe request");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": subscribe["id"],
        "result": {"snapshot": snapshot_json("s1"), "replayed": false}
    }))
    .await;
    let commands = peer.read_line().await.expect("command/list request");
    assert_eq!(commands["method"], "command/list");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": commands["id"],
        "error": {"code": -32601, "message": "method not found"}
    }))
    .await;
    let models = peer.read_line().await.expect("model/list request");
    assert_eq!(models["method"], "model/list");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": models["id"],
        "result": {"models": []}
    }))
    .await;
    let opened = timeout(Duration::from_secs(5), task)
        .await
        .expect("open timeout")
        .expect("join")
        .expect("opened");
    assert!(opened.commands.is_empty());
    assert!(opened.models.is_empty());
    assert_eq!(
        opened.capabilities.methods,
        vec!["command/list".to_string(), "model/list".to_string()]
    );
}
