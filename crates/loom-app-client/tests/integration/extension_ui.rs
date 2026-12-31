use std::collections::BTreeMap;
use std::time::Duration;

use loom_app_client::{
    AppClient, ClientConfig, ClientEvent, EventStream, ExtensionUiAction, ExtensionUiCloseParams,
    ExtensionUiResolveResult, ExtensionUiShowParams, ExtensionUiUpdateParams, UiDocument, UiNode,
    connect_stream, error_codes, methods,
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

    async fn send_notification(&mut self, method: &str, params: Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }))
        .await;
    }
}

async fn connect_pair(config: ClientConfig) -> (AppClient, EventStream, Peer) {
    let (client_io, peer_io) = tokio::io::duplex(1024 * 1024);
    let (client, events) = connect_stream(client_io, config).await.expect("connect");
    (client, events, Peer::new(peer_io))
}

async fn next_event(events: &mut EventStream) -> ClientEvent {
    timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("event timeout")
        .expect("event stream ended")
}

fn sample_document(title: &str) -> UiDocument {
    UiDocument {
        title: Some(title.to_string()),
        body: vec![UiNode::Confirm {
            id: "confirm".into(),
            label: "Proceed?".into(),
            default: Some(false),
        }],
        actions: Vec::new(),
    }
}

#[tokio::test]
async fn initialize_advertises_extension_ui_capability_when_enabled() {
    let (client, _events, mut peer) =
        connect_pair(ClientConfig::new("test-client", "0.5.0").with_extension_ui(true)).await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { client.initialize().await }
    });
    let request = peer.read_line().await.expect("initialize request");
    assert_eq!(request["method"], methods::INITIALIZE);
    assert_eq!(request["params"]["capabilities"]["extension_ui"], true);

    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "server_info": {"name": "test-server", "version": "0.1.0"},
            "protocol_version": 1,
            "api_version": 1,
            "capabilities": {"attachments": true}
        }
    }))
    .await;
    let result = task.await.expect("join").expect("initialize result");
    assert_eq!(result.protocol_version, 1);
}

#[tokio::test]
async fn initialize_omits_capabilities_by_default() {
    let (client, _events, mut peer) = connect_pair(ClientConfig::new("test-client", "0.5.0")).await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { client.initialize().await }
    });
    let request = peer.read_line().await.expect("initialize request");
    assert!(request["params"].get("capabilities").is_none());
    drop(peer);
    let _ = task.await;
}

#[tokio::test]
async fn parses_extension_ui_notifications_and_keeps_unknown_fallback() {
    let (client, mut events, mut peer) =
        connect_pair(ClientConfig::new("test-client", "0.5.0")).await;
    let show = ExtensionUiShowParams {
        session_id: "s1".into(),
        request_id: "r1".into(),
        extension: "deploy-ext".into(),
        generation: 4,
        document: sample_document("Deploy"),
    };
    let update = ExtensionUiUpdateParams {
        request_id: "r1".into(),
        document: sample_document("Updated"),
    };
    let close = ExtensionUiCloseParams {
        request_id: "r1".into(),
        reason: Some("timeout".into()),
    };
    peer.send_notification(
        methods::EXTENSION_UI_SHOW,
        serde_json::to_value(&show).unwrap(),
    )
    .await;
    peer.send_notification(
        methods::EXTENSION_UI_UPDATE,
        serde_json::to_value(&update).unwrap(),
    )
    .await;
    peer.send_notification(
        methods::EXTENSION_UI_CLOSE,
        serde_json::to_value(&close).unwrap(),
    )
    .await;
    peer.send_notification("custom/ping", json!({"value": 7}))
        .await;
    peer.send_notification(methods::EXTENSION_UI_SHOW, json!({"bogus": true}))
        .await;

    assert_eq!(
        next_event(&mut events).await,
        ClientEvent::ExtensionUiShow(show)
    );
    assert_eq!(
        next_event(&mut events).await,
        ClientEvent::ExtensionUiUpdate(update)
    );
    assert_eq!(
        next_event(&mut events).await,
        ClientEvent::ExtensionUiClose(close)
    );
    assert_eq!(
        next_event(&mut events).await,
        ClientEvent::Notification {
            method: "custom/ping".to_string(),
            params: Some(json!({"value": 7})),
        }
    );
    match next_event(&mut events).await {
        ClientEvent::ProtocolError(error) => {
            assert_eq!(error.code, error_codes::INVALID_PARAMS);
        }
        other => panic!("expected protocol error, got {other:?}"),
    }
    assert!(client.is_connected());
}

#[tokio::test]
async fn extension_ui_resolve_sends_typed_request() {
    let (client, _events, mut peer) = connect_pair(ClientConfig::new("test-client", "0.5.0")).await;
    let values = BTreeMap::from([
        ("target".to_string(), json!("prod")),
        ("confirm".to_string(), json!(true)),
    ]);
    let task = tokio::spawn({
        let client = client.clone();
        let values = values.clone();
        async move {
            client
                .extension_ui_resolve("s1", "r1", ExtensionUiAction::Submitted, values)
                .await
        }
    });
    let request = peer.read_line().await.expect("resolve request");
    assert_eq!(request["method"], methods::EXTENSION_UI_RESOLVE);
    assert_eq!(
        request["params"],
        json!({
            "session_id": "s1",
            "request_id": "r1",
            "action": "submitted",
            "values": {"target": "prod", "confirm": true}
        })
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"request_id": "r1", "resolved": true}
    }))
    .await;
    let result = task.await.expect("join").expect("resolve result");
    assert_eq!(
        result,
        ExtensionUiResolveResult {
            request_id: "r1".into(),
            resolved: true,
        }
    );

    // Empty values are omitted on the wire for a cancellation.
    let task = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .extension_ui_resolve("s1", "r2", ExtensionUiAction::Cancelled, BTreeMap::new())
                .await
        }
    });
    let request = peer.read_line().await.expect("cancel request");
    assert_eq!(request["params"]["action"], "cancelled");
    assert!(request["params"].get("values").is_none());
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"request_id": "r2", "resolved": false}
    }))
    .await;
    let result = task.await.expect("join").expect("cancel result");
    assert_eq!(
        result,
        ExtensionUiResolveResult {
            request_id: "r2".into(),
            resolved: false,
        }
    );
}
