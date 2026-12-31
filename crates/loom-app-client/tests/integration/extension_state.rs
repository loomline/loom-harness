use std::time::Duration;

use loom_app_client::{
    ClientConfig, ClientEvent, ExtensionStateLevel, ExtensionStateSnapshot, ExtensionStateStatus,
    SessionEvent, SessionEventParams, Snapshot, connect_stream, methods,
};
use serde_json::json;
use tokio::io::AsyncWriteExt;
use tokio::time::timeout;

#[tokio::test]
async fn extension_state_event_and_snapshot_round_trip() {
    let (client_io, mut peer_io) = tokio::io::duplex(64 * 1024);
    let (_client, mut events) =
        connect_stream(client_io, ClientConfig::new("test-client", "0.4.0"))
            .await
            .expect("connect");

    let expected = SessionEvent::ExtensionState {
        extension: "loom-goal".to_string(),
        key: "goal".to_string(),
        revision: 3,
        value: json!({"status": "active"}),
        status: Some(ExtensionStateStatus {
            text: "active 2/5".to_string(),
            level: ExtensionStateLevel::Success,
        }),
    };
    let params = SessionEventParams {
        session_id: "sess-1".to_string(),
        log_epoch: 1,
        seq: 1,
        event_id: "e1".to_string(),
        timestamp: 42,
        execution: None,
        frame: None,
        event: expected.clone(),
    };
    let frame = serde_json::to_string(&json!({
        "jsonrpc": "2.0",
        "method": methods::SESSION_EVENT,
        "params": params,
    }))
    .expect("serialize event");
    peer_io
        .write_all(frame.as_bytes())
        .await
        .expect("write event");
    peer_io.write_all(b"\n").await.expect("write newline");
    peer_io.flush().await.expect("flush event");

    let received = timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("event timeout")
        .expect("event stream closed");
    match received {
        ClientEvent::Session(params) => {
            assert_eq!(params.session_id, "sess-1");
            assert_eq!(params.event, expected);
        }
        other => panic!("expected session event, got {other:?}"),
    }

    let snapshot: Snapshot = serde_json::from_value(json!({
        "session_id": "sess-1",
        "log_epoch": 1,
        "seq": 4,
        "status": "idle",
        "extension_states": [{
            "extension": "loom-goal",
            "key": "goal",
            "revision": 3,
            "value": {"status": "active"},
            "status": {"text": "active 2/5", "level": "success"}
        }]
    }))
    .expect("snapshot");
    assert_eq!(
        snapshot.extension_states,
        vec![ExtensionStateSnapshot {
            extension: "loom-goal".to_string(),
            key: "goal".to_string(),
            revision: 3,
            value: json!({"status": "active"}),
            status: Some(ExtensionStateStatus {
                text: "active 2/5".to_string(),
                level: ExtensionStateLevel::Success,
            }),
        }]
    );
}
