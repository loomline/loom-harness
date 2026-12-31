use std::time::Duration;

use loom_app_client::{ClientConfig, SessionUnsubscribeResult, connect_stream, methods};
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

async fn connect_pair() -> (loom_app_client::AppClient, Peer) {
    let (client_io, peer_io) = tokio::io::duplex(1024 * 1024);
    let (client, _events) = connect_stream(client_io, ClientConfig::new("test-client", "0.4.0"))
        .await
        .expect("connect");
    (client, Peer::new(peer_io))
}

async fn call_unsubscribe(
    client: &loom_app_client::AppClient,
    peer: &mut Peer,
    session_id: &str,
    unsubscribed: bool,
) -> SessionUnsubscribeResult {
    let task = tokio::spawn({
        let client = client.clone();
        let session_id = session_id.to_string();
        async move { client.session_unsubscribe(&session_id).await }
    });
    let request = peer.read_line().await.expect("session/unsubscribe request");
    assert_eq!(request["method"], methods::SESSION_UNSUBSCRIBE);
    assert_eq!(request["params"], json!({"session_id": session_id}));
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"session_id": session_id, "unsubscribed": unsubscribed}
    }))
    .await;
    timeout(Duration::from_secs(5), task)
        .await
        .expect("timeout")
        .expect("join")
        .expect("result")
}

#[tokio::test]
async fn session_unsubscribe_serializes_id_and_parses_both_outcomes() {
    let (client, mut peer) = connect_pair().await;
    let result = call_unsubscribe(&client, &mut peer, "s1", true).await;
    assert_eq!(
        result,
        SessionUnsubscribeResult {
            session_id: "s1".into(),
            unsubscribed: true,
        }
    );
    let result = call_unsubscribe(&client, &mut peer, "missing", false).await;
    assert_eq!(
        result,
        SessionUnsubscribeResult {
            session_id: "missing".into(),
            unsubscribed: false,
        }
    );
}
