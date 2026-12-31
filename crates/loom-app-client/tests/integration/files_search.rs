use std::time::Duration;

use loom_app_client::{
    AppClient, ClientConfig, EventStream, FileSearchCancelResult, FileSearchResult, LoomError,
    RpcError, connect_stream, error_codes, methods,
};
use loom_core::ErrorKind;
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

    async fn read_line(&mut self) -> Value {
        let frame = timeout(
            Duration::from_secs(5),
            read_frame(&mut self.reader, 1024 * 1024),
        )
        .await
        .expect("frame timeout")
        .expect("frame read")
        .expect("frame before EOF");
        let line = parse_frame_bytes(&frame).expect("utf8 frame");
        serde_json::from_str(line).expect("json frame")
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
async fn files_search_roundtrips_typed_params_and_result() {
    let (client, _events, mut peer) = connect_pair().await;
    let task = tokio::spawn({
        let client = client.clone();
        async move { client.files_search("s1", "main", Some(10)).await }
    });
    let request = peer.read_line().await;
    assert_eq!(request["method"], methods::FILES_SEARCH);
    assert_eq!(
        request["params"],
        json!({"search_id": "s1", "query": "main", "limit": 10})
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {
            "search_id": "s1",
            "query": "main",
            "matches": [{
                "path": "src/main.rs",
                "score": 176,
                "indices": [4, 5, 6, 7]
            }],
            "truncated": true
        }
    }))
    .await;

    let result: FileSearchResult = task.await.expect("join").expect("typed result");
    assert_eq!(result.search_id, "s1");
    assert_eq!(result.query, "main");
    assert!(result.truncated);
    assert_eq!(result.matches.len(), 1);
    assert_eq!(result.matches[0].path, "src/main.rs");
    assert_eq!(result.matches[0].score, 176);
    assert_eq!(result.matches[0].indices, vec![4, 5, 6, 7]);
}

#[tokio::test]
async fn files_search_omits_absent_limit_and_cancel_is_typed() {
    let (client, _events, mut peer) = connect_pair().await;
    let search = tokio::spawn({
        let client = client.clone();
        async move { client.files_search("s2", "lib", None).await }
    });
    let request = peer.read_line().await;
    assert_eq!(request["method"], methods::FILES_SEARCH);
    assert_eq!(
        request["params"],
        json!({"search_id": "s2", "query": "lib"})
    );
    assert!(request["params"].get("limit").is_none());
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"search_id": "s2", "query": "lib", "matches": [], "truncated": false}
    }))
    .await;
    let result = search.await.expect("join").expect("search result");
    assert!(result.matches.is_empty());
    assert!(!result.truncated);

    let cancel = tokio::spawn({
        let client = client.clone();
        async move { client.files_search_cancel("s2").await }
    });
    let request = peer.read_line().await;
    assert_eq!(request["method"], methods::FILES_SEARCH_CANCEL);
    assert_eq!(request["params"], json!({"search_id": "s2"}));
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"search_id": "s2", "cancelled": true}
    }))
    .await;
    let cancel: FileSearchCancelResult = cancel.await.expect("join").expect("cancel result");
    assert_eq!(cancel.search_id, "s2");
    assert!(cancel.cancelled);

    // Cancelling an already finished search is an idempotent successful false.
    let cancel = tokio::spawn({
        let client = client.clone();
        async move { client.files_search_cancel("s2").await }
    });
    let request = peer.read_line().await;
    assert_eq!(request["method"], methods::FILES_SEARCH_CANCEL);
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "result": {"search_id": "s2", "cancelled": false}
    }))
    .await;
    let cancel = cancel.await.expect("join").expect("cancel result");
    assert!(!cancel.cancelled);
}

#[tokio::test]
async fn files_search_surfaces_cancelled_rpc_error() {
    let (client, _events, mut peer) = connect_pair().await;
    let search = tokio::spawn({
        let client = client.clone();
        async move { client.files_search("s3", "main", None).await }
    });
    let request = peer.read_line().await;
    let detail = LoomError::new(ErrorKind::Cancelled, "file search cancelled");
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": request["id"],
        "error": {
            "code": error_codes::CANCELLED,
            "message": "file search cancelled",
            "data": serde_json::to_value(&detail).unwrap(),
        }
    }))
    .await;
    let error = search.await.expect("join").expect_err("cancelled");
    let rpc: &RpcError = error.as_rpc().expect("rpc error");
    assert_eq!(rpc.code, error_codes::CANCELLED);
    assert_eq!(
        rpc.data.as_ref().map(|data| data.kind),
        Some(ErrorKind::Cancelled)
    );
}
