use std::time::Duration;

use loom_app_client::{
    AppClient, ClientConfig, ClientEvent, EventStream, SessionEvent, SessionEventParams, Snapshot,
    UiCapabilitySlot, UiCspPolicy, UiDescriptor, UiDescriptorLevel, UiDescriptorProgress,
    UiRenderDescriptor, UiRenderKind, UiResourceDeclaration, UiResourcePermission, UiSlot,
    connect_stream, methods,
};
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
}

async fn connect_pair(config: ClientConfig) -> (AppClient, EventStream, Peer) {
    let (client_io, peer_io) = tokio::io::duplex(1024 * 1024);
    let (client, events) = connect_stream(client_io, config).await.expect("connect");
    (client, events, Peer::new(peer_io))
}

async fn initialize_request_capabilities(config: ClientConfig) -> Value {
    let (client, _events, mut peer) = connect_pair(config).await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { client.initialize().await }
    });
    let request = peer.read_line().await.expect("initialize request");
    assert_eq!(request["method"], methods::INITIALIZE);
    let capabilities = request["params"].get("capabilities").cloned();
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "server_info": {"name": "test-server", "version": "0.1.0"},
            "protocol_version": 1,
            "api_version": 1,
            "capabilities": {
                "attachments": true,
                "ui_descriptors": ["footer", "render"],
                "ui_rich_documents": true,
                "ui_resources": true
            }
        }
    }))
    .await;
    let result = wait_initialize(task).await;
    assert_eq!(result.capabilities.ui_descriptors, vec!["footer", "render"]);
    assert!(result.capabilities.ui_rich_documents);
    assert!(result.capabilities.ui_resources);
    capabilities.unwrap_or(Value::Null)
}

async fn wait_initialize(
    task: tokio::task::JoinHandle<
        Result<loom_app_client::InitializeResult, loom_app_client::ClientError>,
    >,
) -> loom_app_client::InitializeResult {
    timeout(Duration::from_secs(5), task)
        .await
        .expect("initialize timeout")
        .expect("join")
        .expect("initialize result")
}

#[tokio::test]
async fn initialize_advertises_object_capabilities_for_slots_and_rich_resources() {
    let capabilities =
        initialize_request_capabilities(ClientConfig::new("test-client", "0.5.0").with_ui_slots([
            UiCapabilitySlot::Render,
            UiCapabilitySlot::Footer,
            UiCapabilitySlot::Footer,
        ]))
        .await;
    assert_eq!(
        capabilities,
        json!({
            "extension_ui": {
                "slots": ["footer", "render"],
                "modals": true,
                "rich_ui": false,
                "ui_resources": false
            }
        })
    );

    let capabilities = initialize_request_capabilities(
        ClientConfig::new("test-client", "0.5.0")
            .with_extension_ui(true)
            .with_rich_ui(true)
            .with_ui_resources(true),
    )
    .await;
    assert_eq!(
        capabilities,
        json!({
            "extension_ui": {
                "slots": [
                    "status",
                    "widget",
                    "header",
                    "footer",
                    "toast",
                    "above_editor",
                    "below_editor",
                    "render"
                ],
                "modals": true,
                "rich_ui": true,
                "ui_resources": true
            }
        })
    );

    let capabilities = initialize_request_capabilities(
        ClientConfig::new("test-client", "0.5.0").with_extension_ui(true),
    )
    .await;
    assert_eq!(capabilities, json!({"extension_ui": true}));
}

#[tokio::test]
async fn session_event_and_snapshot_decode_ui_descriptors_and_resources() {
    let (client_io, mut peer_io) = tokio::io::duplex(64 * 1024);
    let (_client, mut events) =
        connect_stream(client_io, ClientConfig::new("test-client", "0.5.0"))
            .await
            .expect("connect");

    let descriptor = UiDescriptor {
        extension: "loom-goal".to_string(),
        id: "goal".to_string(),
        slot: UiSlot::Footer,
        text: "goal active".to_string(),
        title: Some("Goal".to_string()),
        detail: None,
        level: Some(UiDescriptorLevel::Success),
        progress: Some(UiDescriptorProgress {
            current: 1,
            total: Some(2),
        }),
        custom_type: None,
        ephemeral: true,
        ttl_ms: None,
        lines: Vec::new(),
    };
    let render = UiRenderDescriptor {
        extension: "loom-goal".to_string(),
        kind: UiRenderKind::Message,
        custom_type: "card".to_string(),
        fallback_text: "card fallback".to_string(),
        title: None,
        label: None,
        accent: None,
        structured_content: Some(json!({"rows": [1]})),
        slots: None,
        group_key: None,
        group_label: None,
    };
    let expected = SessionEvent::UiDescriptors {
        descriptors: vec![descriptor.clone()],
        render_descriptors: vec![render.clone()],
    };
    let params = SessionEventParams {
        session_id: "sess-1".to_string(),
        log_epoch: 1,
        seq: 2,
        event_id: "e2".to_string(),
        timestamp: 43,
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
        ClientEvent::Session(params) => assert_eq!(params.event, expected),
        other => panic!("expected session event, got {other:?}"),
    }

    let resource = UiResourceDeclaration {
        uri: "ui://loom-goal/panel".to_string(),
        extension: "loom-goal".to_string(),
        title: Some("Goal Panel".to_string()),
        fallback_text: "panel fallback".to_string(),
        structured_content: Some(json!({"state": "active"})),
        csp: UiCspPolicy {
            script_src: vec!["https://cdn.example.com".to_string()],
            connect_src: Vec::new(),
            style_src: Vec::new(),
            img_src: Vec::new(),
        },
        permissions: vec![UiResourcePermission::ReadSession],
    };
    let snapshot: Snapshot = serde_json::from_value(json!({
        "session_id": "sess-1",
        "log_epoch": 1,
        "seq": 2,
        "status": "idle",
        "ui_descriptors": [serde_json::to_value(&descriptor).unwrap()],
        "ui_render_descriptors": [serde_json::to_value(&render).unwrap()],
        "ui_resources": [serde_json::to_value(&resource).unwrap()]
    }))
    .expect("snapshot");
    assert_eq!(snapshot.ui_descriptors, vec![descriptor]);
    assert_eq!(snapshot.ui_render_descriptors, vec![render]);
    assert_eq!(snapshot.ui_resources, vec![resource]);

    let legacy: Snapshot = serde_json::from_value(json!({
        "session_id": "sess-1",
        "log_epoch": 1,
        "seq": 0,
        "status": "idle"
    }))
    .expect("legacy snapshot");
    assert!(legacy.ui_descriptors.is_empty());
    assert!(legacy.ui_render_descriptors.is_empty());
    assert!(legacy.ui_resources.is_empty());
}
