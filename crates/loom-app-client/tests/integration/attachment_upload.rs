use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_app_client::{
    AppClient, ArtifactReadParams, ArtifactRef, AttachmentRef, ClientConfig, ClientError,
    MediaKind, connect_stream, error_codes, methods,
};
use loom_app_server::attachments::sha256_hex;
use loom_app_server::{BackendFactory, BackendRequest, ServerConfig, serve};
use loom_artifacts::BlobStore;
use loom_core::{ErrorKind, LoomError};
use loom_protocol::{parse_frame_bytes, read_frame, write_frame};
use loom_session::{FileSessionStore, SessionStore};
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

async fn connect_pair() -> (AppClient, Peer) {
    let (client_io, peer_io) = tokio::io::duplex(4 * 1024 * 1024);
    let (client, _events) = connect_stream(client_io, ClientConfig::new("upload-client", "0.1.0"))
        .await
        .expect("connect");
    (client, Peer::new(peer_io))
}

#[tokio::test]
async fn upload_splits_chunks_and_commits() {
    let (client, mut peer) = connect_pair().await;
    let bytes = vec![7u8; loom_app_client::MAX_ATTACHMENT_CHUNK_BYTES + 3];
    let expected_sha = sha256_hex(&bytes);
    let expected_ref = AttachmentRef {
        artifact_ref: ArtifactRef {
            id: expected_sha.clone(),
            location: format!("memory://{expected_sha}"),
            bytes: bytes.len(),
            sha256: Some(expected_sha.clone()),
        },
        name: "chunked.bin".to_string(),
        media_type: "application/octet-stream".to_string(),
        bytes: bytes.len(),
        sha256: expected_sha.clone(),
        kind: MediaKind::File,
    };
    let upload_bytes = bytes.clone();
    let upload = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .upload_attachment(
                    "session-1",
                    "chunked.bin",
                    "application/octet-stream",
                    &upload_bytes,
                )
                .await
        }
    });

    let begin = peer.read_line().await.expect("begin request");
    assert_eq!(begin["method"], methods::ATTACHMENT_BEGIN);
    assert_eq!(begin["params"]["session_id"], "session-1");
    assert_eq!(begin["params"]["name"], "chunked.bin");
    assert_eq!(begin["params"]["mime"], "application/octet-stream");
    assert_eq!(begin["params"]["total_bytes"], bytes.len());
    assert_eq!(begin["params"]["total_chunks"], 2);
    assert_eq!(begin["params"]["sha256"], expected_sha);
    let upload_id = begin["params"]["upload_id"]
        .as_str()
        .expect("upload id")
        .to_string();
    assert!(!upload_id.is_empty());
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": begin["id"],
        "result": {"upload_id": upload_id, "state": "staging", "next_chunk_index": 0},
    }))
    .await;

    let chunk0 = peer.read_line().await.expect("chunk 0");
    assert_eq!(chunk0["method"], methods::ATTACHMENT_CHUNK);
    assert_eq!(chunk0["params"]["upload_id"], upload_id);
    assert_eq!(chunk0["params"]["chunk_index"], 0);
    let decoded0 = STANDARD
        .decode(chunk0["params"]["data_base64"].as_str().expect("base64"))
        .expect("chunk 0 base64");
    assert_eq!(decoded0.len(), loom_app_client::MAX_ATTACHMENT_CHUNK_BYTES);
    assert_eq!(
        decoded0,
        &bytes[..loom_app_client::MAX_ATTACHMENT_CHUNK_BYTES]
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": chunk0["id"],
        "result": {"upload_id": upload_id, "next_chunk_index": 1},
    }))
    .await;

    let chunk1 = peer.read_line().await.expect("chunk 1");
    assert_eq!(chunk1["method"], methods::ATTACHMENT_CHUNK);
    assert_eq!(chunk1["params"]["chunk_index"], 1);
    let decoded1 = STANDARD
        .decode(chunk1["params"]["data_base64"].as_str().expect("base64"))
        .expect("chunk 1 base64");
    assert_eq!(
        decoded1,
        &bytes[loom_app_client::MAX_ATTACHMENT_CHUNK_BYTES..]
    );
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": chunk1["id"],
        "result": {"upload_id": upload_id, "next_chunk_index": 2},
    }))
    .await;

    let commit = peer.read_line().await.expect("commit request");
    assert_eq!(commit["method"], methods::ATTACHMENT_COMMIT);
    assert_eq!(commit["params"]["upload_id"], upload_id);
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": commit["id"],
        "result": {"ref": expected_ref},
    }))
    .await;

    let result = upload.await.expect("join").expect("upload result");
    assert_eq!(result.attachment_ref, expected_ref);
}

#[tokio::test]
async fn upload_aborts_on_chunk_error() {
    let (client, mut peer) = connect_pair().await;
    let bytes = b"abc".to_vec();
    let upload = tokio::spawn({
        let client = client.clone();
        async move {
            client
                .upload_attachment("session-1", "tiny.txt", "text/plain", &bytes)
                .await
        }
    });

    let begin = peer.read_line().await.expect("begin request");
    let upload_id = begin["params"]["upload_id"]
        .as_str()
        .expect("upload id")
        .to_string();
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": begin["id"],
        "result": {"upload_id": upload_id, "state": "staging", "next_chunk_index": 0},
    }))
    .await;

    let chunk = peer.read_line().await.expect("chunk request");
    assert_eq!(chunk["method"], methods::ATTACHMENT_CHUNK);
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": chunk["id"],
        "error": {"code": error_codes::ATTACHMENT_ERROR, "message": "chunk rejected"},
    }))
    .await;

    let abort = peer.read_line().await.expect("abort request");
    assert_eq!(abort["method"], methods::ATTACHMENT_ABORT);
    assert_eq!(abort["params"]["upload_id"], upload_id);
    peer.send(&json!({
        "jsonrpc": "2.0",
        "id": abort["id"],
        "result": {},
    }))
    .await;

    let error = upload
        .await
        .expect("join")
        .expect_err("chunk error propagates");
    let rpc = error.as_rpc().expect("rpc error");
    assert_eq!(rpc.code, error_codes::ATTACHMENT_ERROR);
    assert_eq!(rpc.message, "chunk rejected");
}

#[tokio::test]
async fn upload_rejects_oversized_attachment_locally() {
    let (client, mut peer) = connect_pair().await;
    let bytes = vec![0u8; loom_app_client::MAX_ATTACHMENT_BYTES + 1];
    let error = client
        .upload_attachment("session-1", "huge.bin", "application/octet-stream", &bytes)
        .await
        .expect_err("oversized upload");
    assert!(matches!(error, ClientError::Protocol(_)));
    assert!(error.to_string().contains("maximum"));
    let lookup = timeout(Duration::from_millis(50), peer.read_line()).await;
    assert!(
        lookup.is_err(),
        "no request should be sent for oversized upload"
    );
}

#[derive(Default)]
struct MemoryBlobStore {
    blobs: Mutex<HashMap<String, Vec<u8>>>,
}

#[async_trait]
impl BlobStore for MemoryBlobStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let sha = sha256_hex(&bytes);
        self.blobs
            .lock()
            .unwrap()
            .insert(sha.clone(), bytes.clone());
        Ok(ArtifactRef {
            id: sha.clone(),
            location: format!("memory://{sha}"),
            bytes: bytes.len(),
            sha256: Some(sha),
        })
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        let blobs = self.blobs.lock().unwrap();
        let data = blobs.get(&artifact.id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::NotFound,
                format!("artifact not found: {}", artifact.id),
            )
        })?;
        Ok(data.len() as u64)
    }

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        let blobs = self.blobs.lock().unwrap();
        let data = blobs.get(&artifact.id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::NotFound,
                format!("artifact not found: {}", artifact.id),
            )
        })?;
        if offset >= data.len() {
            return Ok(Vec::new());
        }
        let end = if limit == 0 {
            offset
        } else {
            offset.saturating_add(limit).min(data.len())
        };
        Ok(data[offset..end].to_vec())
    }
}

#[tokio::test]
async fn upload_round_trips_through_real_server() {
    let blobs = Arc::new(MemoryBlobStore::default());
    let factory: BackendFactory = Arc::new(|_request: BackendRequest| {
        Err(LoomError::new(ErrorKind::Internal, "backend not used"))
    });
    let dir = tempfile::tempdir().expect("tempdir");
    let store = Arc::new(FileSessionStore::new(dir.path())) as Arc<dyn SessionStore>;
    let session_id = store.create().expect("session").id;
    let (server_io, client_io) = tokio::io::duplex(2 * 1024 * 1024);
    let (server_reader, server_writer) = tokio::io::split(server_io);
    let server = tokio::spawn(serve(
        server_reader,
        server_writer,
        ServerConfig::new(blobs.clone())
            .with_attachment_processor(Arc::new(loom_app_server::PassthroughAttachmentProcessor))
            .with_store(store),
        factory,
    ));
    let (client, events) = connect_stream(client_io, ClientConfig::new("upload-client", "0.1.0"))
        .await
        .expect("connect");
    let initialize = client.initialize().await.expect("initialize");
    assert!(initialize.capabilities.attachments);

    let bytes = b"hello attachment";
    let committed = client
        .upload_attachment(&session_id, "note.txt", "text/plain", bytes)
        .await
        .expect("upload");
    let attachment = committed.attachment_ref;
    assert_eq!(attachment.name, "note.txt");
    assert_eq!(attachment.media_type, "text/plain");
    assert_eq!(attachment.bytes, bytes.len());
    assert_eq!(attachment.sha256, sha256_hex(bytes));
    assert_eq!(attachment.kind, MediaKind::File);
    assert_eq!(attachment.artifact_ref.bytes, bytes.len());
    assert_eq!(
        attachment.artifact_ref.sha256.as_deref(),
        Some(attachment.sha256.as_str())
    );
    let stored = blobs
        .blobs
        .lock()
        .unwrap()
        .get(&attachment.sha256)
        .cloned()
        .expect("blob stored");
    assert_eq!(stored, bytes);

    let read = client
        .artifact_read(ArtifactReadParams {
            artifact_ref: attachment.artifact_ref.clone(),
            offset: 0,
            limit: 64,
        })
        .await
        .expect("artifact read");
    assert_eq!(read.total_bytes, bytes.len());
    assert_eq!(read.next_offset, None);
    assert_eq!(STANDARD.decode(&read.data_base64).expect("base64"), bytes);

    drop(client);
    drop(events);
    timeout(Duration::from_secs(5), server)
        .await
        .expect("server shutdown timeout")
        .expect("server join")
        .expect("serve");
}
