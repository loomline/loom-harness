use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use loom_artifacts::{BlobStore, sha256_hex};
use loom_core::{ArtifactRef, ErrorKind, LoomError};

fn normalize_id(id: &str) -> Option<String> {
    let normalized = id.to_ascii_lowercase();
    let valid = normalized.len() == 64 && normalized.bytes().all(|byte| byte.is_ascii_hexdigit());
    valid.then_some(normalized)
}

fn blob_not_found(id: &str) -> LoomError {
    LoomError::new(ErrorKind::NotFound, format!("blob not found: {id}"))
}

/// In-memory content-addressed [`BlobStore`] using the same SHA-256 keys,
/// normalization, pagination, and error semantics as `FileBlobStore`.
#[derive(Clone, Default)]
pub struct MemoryBlobStore {
    blobs: Arc<Mutex<HashMap<String, Vec<u8>>>>,
}

impl MemoryBlobStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<String, Vec<u8>>> {
        self.blobs.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn lookup(&self, id: &str) -> Result<(String, Vec<u8>), LoomError> {
        let Some(normalized) = normalize_id(id) else {
            return Err(blob_not_found(id));
        };
        let blobs = self.lock();
        let bytes = blobs
            .get(&normalized)
            .cloned()
            .ok_or_else(|| blob_not_found(id))?;
        Ok((normalized, bytes))
    }
}

#[async_trait]
impl BlobStore for MemoryBlobStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let digest = sha256_hex(&bytes);
        let len = bytes.len();
        self.lock().entry(digest.clone()).or_insert(bytes);
        Ok(ArtifactRef {
            location: format!("memory://blobs/{digest}"),
            id: digest.clone(),
            bytes: len,
            sha256: Some(digest),
        })
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        let (_, bytes) = self.lookup(&artifact.id)?;
        Ok(bytes.len() as u64)
    }

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        let (_, bytes) = self.lookup(&artifact.id)?;
        let offset = offset.min(bytes.len());
        let take = limit.min(bytes.len() - offset);
        if take == 0 {
            return Ok(Vec::new());
        }
        Ok(bytes[offset..offset + take].to_vec())
    }

    async fn erase(&self, id: &str) -> Result<bool, LoomError> {
        let Some(normalized) = normalize_id(id) else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("invalid blob id {id:?}: expected 64 hex characters"),
            ));
        };
        Ok(self.lock().remove(&normalized).is_some())
    }
}
