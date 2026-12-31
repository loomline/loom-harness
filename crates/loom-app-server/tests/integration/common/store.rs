use std::collections::HashMap;
use std::sync::Mutex;

use async_trait::async_trait;
use loom_app_server::attachments::sha256_hex;
use loom_artifacts::BlobStore;
use loom_core::{ArtifactRef, ErrorKind, LoomError};

#[derive(Default)]
pub struct MemoryBlobStore {
    pub blobs: Mutex<HashMap<String, Vec<u8>>>,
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
