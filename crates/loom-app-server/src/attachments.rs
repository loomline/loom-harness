use std::collections::HashMap;
use std::fmt::Write as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use loom_artifacts::BlobStore;
use loom_core::MediaKind;
use loom_protocol::jsonrpc::RpcError;
use loom_protocol::params::{AttachmentBeginParams, AttachmentChunkParams};
use loom_protocol::results::{
    AttachmentBeginResult, AttachmentBeginState, AttachmentChunkResult, AttachmentCommitResult,
    AttachmentRef,
};

use crate::attachment_processor::AttachmentProcessor;
use crate::error::storage_error;

pub const MAX_ATTACHMENT_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_ATTACHMENT_CHUNK_BYTES: usize = 512 * 1024;
pub const MAX_ATTACHMENT_CHUNKS: usize = 64;
/// Maximum byte length of an attachment display name.
pub const MAX_ATTACHMENT_NAME_BYTES: usize = 1024;
/// Maximum byte length of an attachment media type.
pub const MAX_ATTACHMENT_MIME_BYTES: usize = 255;
/// Maximum retained upload records (staged or committed) per connection before
/// the oldest committed records are evicted.
pub const MAX_TRACKED_UPLOADS: usize = 256;

/// Removes every staged or committed upload belonging to `session_id`.
pub fn remove_session_uploads(uploads: &mut HashMap<String, Upload>, session_id: &str) {
    uploads.retain(|_, upload| upload.session_id != session_id);
}

pub struct Upload {
    pub(crate) session_id: String,
    name: String,
    mime: String,
    total_bytes: usize,
    total_chunks: usize,
    sha256: String,
    chunks: Vec<Option<Vec<u8>>>,
    committed: Option<AttachmentRef>,
}

impl Upload {
    fn matches(&self, params: &AttachmentBeginParams) -> bool {
        self.session_id == params.session_id
            && self.name == params.name
            && self.mime == params.mime
            && self.total_bytes == params.total_bytes
            && self.total_chunks == params.total_chunks
            && self.sha256.eq_ignore_ascii_case(&params.sha256)
    }

    fn next_chunk_index(&self) -> usize {
        self.chunks
            .iter()
            .position(Option::is_none)
            .unwrap_or(self.total_chunks)
    }

    fn begin_result(&self, upload_id: &str) -> AttachmentBeginResult {
        match &self.committed {
            Some(attachment_ref) => AttachmentBeginResult {
                upload_id: upload_id.to_string(),
                state: AttachmentBeginState::Committed,
                next_chunk_index: None,
                attachment_ref: Some(attachment_ref.clone()),
            },
            None => AttachmentBeginResult {
                upload_id: upload_id.to_string(),
                state: AttachmentBeginState::Staging,
                next_chunk_index: Some(self.next_chunk_index()),
                attachment_ref: None,
            },
        }
    }
}

fn validate_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, bytes);
    let mut out = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

pub fn media_kind_from_mime(mime: &str) -> MediaKind {
    let lower = mime.to_ascii_lowercase();
    if lower.starts_with("image/") {
        MediaKind::Image
    } else if lower.starts_with("audio/") {
        MediaKind::Audio
    } else if lower.starts_with("video/") {
        MediaKind::Video
    } else {
        MediaKind::File
    }
}

pub fn begin(
    uploads: &mut HashMap<String, Upload>,
    params: &AttachmentBeginParams,
) -> Result<AttachmentBeginResult, RpcError> {
    if params.upload_id.trim().is_empty() {
        return Err(RpcError::attachment_error("upload_id must not be empty"));
    }
    if params.session_id.trim().is_empty() {
        return Err(RpcError::attachment_error("session_id must not be empty"));
    }
    if params.name.trim().is_empty() || params.name.len() > MAX_ATTACHMENT_NAME_BYTES {
        return Err(RpcError::attachment_error(format!(
            "name must be 1..={MAX_ATTACHMENT_NAME_BYTES} bytes"
        )));
    }
    if params.mime.trim().is_empty()
        || params.mime.len() > MAX_ATTACHMENT_MIME_BYTES
        || params
            .mime
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace())
        || !params.mime.contains('/')
    {
        return Err(RpcError::attachment_error(
            "mime must be a valid media type",
        ));
    }
    if params.total_chunks == 0 || params.total_chunks > MAX_ATTACHMENT_CHUNKS {
        return Err(RpcError::attachment_error(format!(
            "total_chunks must be between 1 and {MAX_ATTACHMENT_CHUNKS}"
        )));
    }
    if params.total_bytes == 0 {
        return Err(RpcError::attachment_error("attachment must not be empty"));
    }
    if params.total_bytes > MAX_ATTACHMENT_BYTES {
        return Err(RpcError::attachment_error(format!(
            "attachment exceeds maximum size of {MAX_ATTACHMENT_BYTES} bytes"
        )));
    }
    if params.total_bytes
        > params
            .total_chunks
            .saturating_mul(MAX_ATTACHMENT_CHUNK_BYTES)
    {
        return Err(RpcError::attachment_error(
            "total_bytes exceeds total_chunks * chunk capacity",
        ));
    }
    if !validate_sha256(&params.sha256) {
        return Err(RpcError::attachment_error(
            "sha256 must be 64 hex characters",
        ));
    }
    if let Some(existing) = uploads.get(&params.upload_id) {
        if !existing.matches(params) {
            return Err(RpcError::attachment_error(
                "upload_id already exists with different metadata",
            ));
        }
        return Ok(existing.begin_result(&params.upload_id));
    }
    if uploads.len() >= MAX_TRACKED_UPLOADS {
        let evict = uploads
            .iter()
            .find(|(_, upload)| upload.committed.is_some())
            .map(|(id, _)| id.clone())
            .ok_or_else(|| RpcError::attachment_error("too many active attachment uploads"))?;
        uploads.remove(&evict);
    }
    let upload = Upload {
        session_id: params.session_id.clone(),
        name: params.name.clone(),
        mime: params.mime.clone(),
        total_bytes: params.total_bytes,
        total_chunks: params.total_chunks,
        sha256: params.sha256.to_ascii_lowercase(),
        chunks: vec![None; params.total_chunks],
        committed: None,
    };
    let result = upload.begin_result(&params.upload_id);
    uploads.insert(params.upload_id.clone(), upload);
    Ok(result)
}

pub fn chunk(
    uploads: &mut HashMap<String, Upload>,
    params: &AttachmentChunkParams,
) -> Result<AttachmentChunkResult, RpcError> {
    let upload = uploads.get_mut(&params.upload_id).ok_or_else(|| {
        RpcError::attachment_error(format!("unknown upload_id: {}", params.upload_id))
    })?;
    if upload.committed.is_some() {
        return Err(RpcError::attachment_error("upload already committed"));
    }
    if params.chunk_index >= upload.total_chunks {
        return Err(RpcError::attachment_error(format!(
            "chunk_index {} out of range",
            params.chunk_index
        )));
    }
    let decoded = STANDARD
        .decode(params.data_base64.as_bytes())
        .map_err(|_| RpcError::attachment_error("chunk data_base64 is not valid base64"))?;
    if decoded.len() > MAX_ATTACHMENT_CHUNK_BYTES {
        return Err(RpcError::attachment_error(format!(
            "chunk exceeds maximum size of {MAX_ATTACHMENT_CHUNK_BYTES} bytes"
        )));
    }
    match &upload.chunks[params.chunk_index] {
        Some(existing) if existing != &decoded => {
            return Err(RpcError::attachment_error(
                "chunk already stored with different data",
            ));
        }
        Some(_) => {}
        None => upload.chunks[params.chunk_index] = Some(decoded),
    }
    Ok(AttachmentChunkResult {
        upload_id: params.upload_id.clone(),
        next_chunk_index: upload.next_chunk_index(),
    })
}

pub async fn commit(
    uploads: &mut HashMap<String, Upload>,
    blob_store: &dyn BlobStore,
    processor: &dyn AttachmentProcessor,
    upload_id: &str,
) -> Result<(AttachmentCommitResult, String), RpcError> {
    let upload = uploads
        .get_mut(upload_id)
        .ok_or_else(|| RpcError::attachment_error(format!("unknown upload_id: {upload_id}")))?;
    if let Some(attachment_ref) = &upload.committed {
        return Ok((
            AttachmentCommitResult {
                attachment_ref: attachment_ref.clone(),
            },
            upload.session_id.clone(),
        ));
    }
    let mut bytes = Vec::with_capacity(upload.total_bytes);
    for (index, slot) in upload.chunks.iter().enumerate() {
        let chunk = slot
            .as_ref()
            .ok_or_else(|| RpcError::attachment_error(format!("missing chunk {index}")))?;
        bytes.extend_from_slice(chunk);
    }
    if bytes.len() != upload.total_bytes {
        return Err(RpcError::attachment_error(format!(
            "assembled attachment is {} bytes, expected {}",
            bytes.len(),
            upload.total_bytes
        )));
    }
    let digest = sha256_hex(&bytes);
    if !digest.eq_ignore_ascii_case(&upload.sha256) {
        return Err(RpcError::attachment_error(
            "attachment sha256 does not match declared digest",
        ));
    }
    let processed = processor.process(&upload.mime, bytes)?;
    let stored_bytes = processed.bytes.len();
    let stored_sha256 = sha256_hex(&processed.bytes);
    let stored_mime = processed.mime;
    let artifact_ref = blob_store
        .put(processed.bytes)
        .await
        .map_err(storage_error)?;
    let attachment_ref = AttachmentRef {
        artifact_ref,
        name: upload.name.clone(),
        media_type: stored_mime.clone(),
        bytes: stored_bytes,
        sha256: stored_sha256,
        kind: media_kind_from_mime(&stored_mime),
    };
    let owner_session_id = upload.session_id.clone();
    upload.committed = Some(attachment_ref.clone());
    // The committed blob lives in the blob store; drop the raw staging chunks
    // so a committed upload does not retain the full payload in memory.
    upload.chunks.clear();
    Ok((AttachmentCommitResult { attachment_ref }, owner_session_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(value: &[u8]) -> String {
        sha256_hex(value)
    }

    #[tokio::test]
    async fn commit_drops_staged_chunks_and_session_cleanup_removes_uploads() {
        let mut uploads = HashMap::new();
        let bytes = b"\x89PNG\r\n\x1a\nabc";
        let digest = sha(bytes);
        begin(
            &mut uploads,
            &AttachmentBeginParams {
                upload_id: "u1".to_string(),
                session_id: "session-a".to_string(),
                name: "a.png".to_string(),
                mime: "image/png".to_string(),
                total_bytes: bytes.len(),
                total_chunks: 1,
                sha256: digest.clone(),
            },
        )
        .unwrap();
        chunk(
            &mut uploads,
            &AttachmentChunkParams {
                upload_id: "u1".to_string(),
                chunk_index: 0,
                data_base64: STANDARD.encode(bytes),
            },
        )
        .unwrap();
        assert_eq!(
            uploads["u1"]
                .chunks
                .iter()
                .filter(|slot| slot.is_some())
                .count(),
            1
        );
        let dir = tempfile::tempdir().unwrap();
        let store = loom_artifacts::FileBlobStore::for_dir(dir.path());
        let processor = crate::attachment_processor::DefaultAttachmentProcessor::new();
        let (committed, owner) = commit(&mut uploads, &store, &processor, "u1")
            .await
            .unwrap();
        assert_eq!(owner, "session-a");
        assert_eq!(committed.attachment_ref.sha256, digest);
        assert!(
            uploads["u1"].chunks.is_empty(),
            "committed upload must release raw staging chunks"
        );
        remove_session_uploads(&mut uploads, "session-a");
        assert!(uploads.is_empty());
    }

    #[test]
    fn begin_validates_attachment_metadata() {
        let mut uploads = HashMap::new();
        let digest = sha(b"abc");
        let mut params = AttachmentBeginParams {
            upload_id: "u1".to_string(),
            session_id: "session-a".to_string(),
            name: "a.txt".to_string(),
            mime: "text/plain".to_string(),
            total_bytes: 3,
            total_chunks: 1,
            sha256: digest,
        };
        params.session_id.clear();
        assert_eq!(begin(&mut uploads, &params).unwrap_err().code, -32007);
        params.session_id = "session-a".to_string();
        params.name = " ".to_string();
        assert_eq!(begin(&mut uploads, &params).unwrap_err().code, -32007);
        params.name = "a.txt".to_string();
        params.mime = "plain".to_string();
        assert_eq!(begin(&mut uploads, &params).unwrap_err().code, -32007);
        params.mime = "image/png".to_string();
        params.total_bytes = 0;
        assert_eq!(begin(&mut uploads, &params).unwrap_err().code, -32007);
    }
}
