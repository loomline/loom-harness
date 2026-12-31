//! Secondary-host test proving custom `AttachmentProcessor` replacement and
//! disablement work without `loom-coding-agent`.

use std::collections::HashMap;
use std::sync::Arc;

use loom_app_server::attachments::{begin, chunk, commit, sha256_hex};
use loom_app_server::{
    AttachmentProcessor, BackendCapabilities, DefaultAttachmentProcessor, ProcessedAttachment,
    ServerConfig,
};
use loom_protocol::jsonrpc::RpcError;
use loom_protocol::params::{AttachmentBeginParams, AttachmentChunkParams};
use loom_testing::MemoryBlobStore;

struct CustomMimeProcessor;

impl AttachmentProcessor for CustomMimeProcessor {
    fn process(&self, mime: &str, mut bytes: Vec<u8>) -> Result<ProcessedAttachment, RpcError> {
        if mime != "application/vnd.secondary+bin" {
            return Err(RpcError::attachment_error("only custom mime allowed"));
        }
        bytes.extend_from_slice(b"-tagged");
        Ok(ProcessedAttachment {
            mime: mime.to_string(),
            bytes,
        })
    }
}

#[tokio::test]
async fn secondary_host_can_replace_or_disable_attachment_processing() {
    let store = MemoryBlobStore::new();
    let payload = b"custom-data";
    let sha = sha256_hex(payload);

    // Default processor rejects custom vendor MIME.
    let mut uploads = HashMap::new();
    begin(
        &mut uploads,
        &AttachmentBeginParams {
            upload_id: "u1".to_string(),
            session_id: "s-1".to_string(),
            name: "item.bin".to_string(),
            mime: "application/vnd.secondary+bin".to_string(),
            total_bytes: payload.len(),
            total_chunks: 1,
            sha256: sha.clone(),
        },
    )
    .unwrap();
    chunk(
        &mut uploads,
        &AttachmentChunkParams {
            upload_id: "u1".to_string(),
            chunk_index: 0,
            data_base64: "Y3VzdG9tLWRhdGE=".to_string(),
        },
    )
    .unwrap();
    let default_proc = DefaultAttachmentProcessor::new();
    assert!(
        commit(&mut uploads, &store, &default_proc, "u1")
            .await
            .is_err()
    );

    // Custom processor accepts and transforms the upload.
    let custom_proc = CustomMimeProcessor;
    let (committed, owner) = commit(&mut uploads, &store, &custom_proc, "u1")
        .await
        .unwrap();
    assert_eq!(owner, "s-1");
    assert_eq!(
        committed.attachment_ref.media_type,
        "application/vnd.secondary+bin"
    );
    assert_eq!(committed.attachment_ref.bytes, payload.len() + 7);
    assert_eq!(
        committed.attachment_ref.sha256,
        sha256_hex(b"custom-data-tagged")
    );

    // Disabling attachments removes attachment methods from capabilities.
    let config = ServerConfig::new(Arc::new(store))
        .with_attachment_processor(Arc::new(CustomMimeProcessor))
        .with_capabilities(BackendCapabilities {
            attachments: false,
            media: Vec::new(),
            ..BackendCapabilities::default()
        });
    assert!(
        !config
            .capabilities
            .supports_method(loom_protocol::methods::ATTACHMENT_BEGIN)
    );
    assert!(
        !config
            .capabilities
            .supports_method(loom_protocol::methods::ATTACHMENT_COMMIT)
    );
}
