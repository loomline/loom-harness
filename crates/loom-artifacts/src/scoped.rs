//! Capability-scoped facade over [`BlobStore`] with optional read allowlist,
//! bounded paging, and mandatory SHA-256 digest verification on writes and reads.

use std::collections::BTreeSet;
use std::sync::Arc;

use loom_core::ArtifactRef;
use loom_core::error::{ErrorKind, LoomError};

use crate::handle::{
    ArtifactPage, DEFAULT_CONTEXT_READ_PAGE_BYTES, normalize_blob_id, read_artifact_page,
};
use crate::{BlobStore, sha256_hex};

/// Default maximum byte limit per page returned by [`ScopedArtifactFacade`].
pub const DEFAULT_ARTIFACT_PAGE_BYTES: usize = DEFAULT_CONTEXT_READ_PAGE_BYTES;

/// Capability-scoped wrapper around a [`BlobStore`].
///
/// Enforces an optional read allowlist (by normalized 64-hex SHA-256 digest),
/// caps returned page size to `max_page_bytes`, and verifies SHA-256 integrity
/// on both writes (`put_verified`) and reads (`read_page`).
#[derive(Clone)]
pub struct ScopedArtifactFacade {
    store: Arc<dyn BlobStore>,
    allowlist: Option<BTreeSet<String>>,
    max_page_bytes: usize,
}

impl ScopedArtifactFacade {
    /// Wrap `store` with no read allowlist and [`DEFAULT_ARTIFACT_PAGE_BYTES`].
    pub fn new(store: Arc<dyn BlobStore>) -> Self {
        Self {
            store,
            allowlist: None,
            max_page_bytes: DEFAULT_ARTIFACT_PAGE_BYTES,
        }
    }

    /// Restrict reads to the specified artifact IDs (accepts raw `<64-hex>` or
    /// canonical `blob:<64-hex>` forms; normalized to lowercase 64-hex).
    pub fn with_allowlist<I, S>(mut self, ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut normalized = BTreeSet::new();
        for id in ids {
            let raw = id.as_ref().trim();
            let stripped = raw.strip_prefix("blob:").unwrap_or(raw);
            if let Ok(hex) = normalize_blob_id(stripped) {
                normalized.insert(hex);
            }
        }
        self.allowlist = Some(normalized);
        self
    }

    /// Override the maximum page byte size enforced by [`Self::read_page`].
    /// Passing `0` falls back to [`DEFAULT_ARTIFACT_PAGE_BYTES`].
    pub fn with_max_page_bytes(mut self, max_page_bytes: usize) -> Self {
        self.max_page_bytes = if max_page_bytes == 0 {
            DEFAULT_ARTIFACT_PAGE_BYTES
        } else {
            max_page_bytes
        };
        self
    }

    pub fn store(&self) -> &Arc<dyn BlobStore> {
        &self.store
    }

    pub fn max_page_bytes(&self) -> usize {
        self.max_page_bytes
    }

    pub fn allowlist(&self) -> Option<&BTreeSet<String>> {
        self.allowlist.as_ref()
    }

    /// Whether `artifact_id` is permitted for reads under this facade.
    pub fn is_allowed(&self, artifact_id: &str) -> bool {
        let Ok(normalized) = normalize_artifact_id(artifact_id) else {
            return false;
        };
        match &self.allowlist {
            Some(set) => set.contains(&normalized),
            None => true,
        }
    }

    /// Store `bytes` in the backing store and verify the returned
    /// [`ArtifactRef`]'s identifier and SHA-256 digest match the written bytes.
    pub async fn put_verified(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let expected_sha256 = sha256_hex(&bytes);
        let expected_len = bytes.len();
        let receipt = self.store.put(bytes).await?;
        let returned_id = receipt.id.trim().to_ascii_lowercase();
        if returned_id != expected_sha256 {
            return Err(LoomError::session(format!(
                "artifact write digest mismatch: expected id {expected_sha256}, store returned {}",
                receipt.id
            )));
        }
        if let Some(sha) = &receipt.sha256
            && sha.trim().to_ascii_lowercase() != expected_sha256
        {
            return Err(LoomError::session(format!(
                "artifact write sha256 mismatch: expected {expected_sha256}, store returned {sha}"
            )));
        }
        if receipt.bytes != expected_len {
            return Err(LoomError::session(format!(
                "artifact write length mismatch: expected {expected_len}, store returned {}",
                receipt.bytes
            )));
        }
        Ok(receipt)
    }

    /// Read a bounded UTF-8 page from `artifact_id`, enforcing the optional
    /// read allowlist, clamping `limit` to `max_page_bytes`, and verifying the
    /// stored blob's SHA-256 digest against its ID.
    pub async fn read_page(
        &self,
        artifact_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<ArtifactPage, LoomError> {
        let normalized = normalize_artifact_id(artifact_id)?;
        if let Some(allowlist) = &self.allowlist
            && !allowlist.contains(&normalized)
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!("artifact read denied: blob:{normalized} is not in allowlist"),
            ));
        }
        let effective_limit = if limit == 0 {
            self.max_page_bytes
        } else {
            limit.min(self.max_page_bytes)
        };
        read_artifact_page(self.store.as_ref(), &normalized, offset, effective_limit).await
    }
}

fn normalize_artifact_id(raw: &str) -> Result<String, LoomError> {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_prefix("blob:").unwrap_or(trimmed);
    normalize_blob_id(stripped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::collections::HashMap;
    use std::sync::Mutex;

    #[derive(Default)]
    struct LocalBlobStore {
        blobs: Mutex<HashMap<String, Vec<u8>>>,
    }

    #[async_trait]
    impl BlobStore for LocalBlobStore {
        async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
            let digest = sha256_hex(&bytes);
            let len = bytes.len();
            self.blobs.lock().unwrap().insert(digest.clone(), bytes);
            Ok(ArtifactRef {
                id: digest.clone(),
                location: digest.clone(),
                bytes: len,
                sha256: Some(digest),
            })
        }

        async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
            let key = artifact.id.to_ascii_lowercase();
            self.blobs
                .lock()
                .unwrap()
                .get(&key)
                .map(|b| b.len() as u64)
                .ok_or_else(|| LoomError::new(ErrorKind::NotFound, "blob not found"))
        }

        async fn read(
            &self,
            artifact: &ArtifactRef,
            offset: usize,
            limit: usize,
        ) -> Result<Vec<u8>, LoomError> {
            let key = artifact.id.to_ascii_lowercase();
            let guard = self.blobs.lock().unwrap();
            let bytes = guard
                .get(&key)
                .ok_or_else(|| LoomError::new(ErrorKind::NotFound, "blob not found"))?;
            let start = offset.min(bytes.len());
            let end = start.saturating_add(limit).min(bytes.len());
            Ok(bytes[start..end].to_vec())
        }
    }

    struct TamperingPutStore;

    #[async_trait]
    impl BlobStore for TamperingPutStore {
        async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
            Ok(ArtifactRef {
                id: "0".repeat(64),
                location: "tampered".to_string(),
                bytes: bytes.len(),
                sha256: Some("0".repeat(64)),
            })
        }

        async fn len(&self, _artifact: &ArtifactRef) -> Result<u64, LoomError> {
            Ok(0)
        }

        async fn read(
            &self,
            _artifact: &ArtifactRef,
            _offset: usize,
            _limit: usize,
        ) -> Result<Vec<u8>, LoomError> {
            Ok(Vec::new())
        }
    }

    struct CorruptReadStore {
        bytes: Vec<u8>,
    }

    #[async_trait]
    impl BlobStore for CorruptReadStore {
        async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
            let digest = sha256_hex(&bytes);
            Ok(ArtifactRef {
                id: digest.clone(),
                location: digest.clone(),
                bytes: bytes.len(),
                sha256: Some(digest),
            })
        }

        async fn len(&self, _artifact: &ArtifactRef) -> Result<u64, LoomError> {
            Ok(self.bytes.len() as u64)
        }

        async fn read(
            &self,
            _artifact: &ArtifactRef,
            offset: usize,
            limit: usize,
        ) -> Result<Vec<u8>, LoomError> {
            let start = offset.min(self.bytes.len());
            let end = start.saturating_add(limit).min(self.bytes.len());
            Ok(self.bytes[start..end].to_vec())
        }
    }

    #[test]
    fn put_verified_and_read_page_enforce_allowlist_and_bounds() {
        futures::executor::block_on(async {
            let store = Arc::new(LocalBlobStore::default());
            let facade = ScopedArtifactFacade::new(store.clone()).with_max_page_bytes(5);
            let allowed = facade.put_verified(b"hello world!".to_vec()).await.unwrap();
            let denied = facade.put_verified(b"secret data".to_vec()).await.unwrap();

            let restricted = ScopedArtifactFacade::new(store)
                .with_allowlist([format!("blob:{}", allowed.id.to_ascii_uppercase())])
                .with_max_page_bytes(5);

            assert!(restricted.is_allowed(&allowed.id));
            assert!(!restricted.is_allowed(&denied.id));

            let page1 = restricted.read_page(&allowed.id, 0, 100).await.unwrap();
            assert_eq!(page1.content, "hello");
            assert_eq!(page1.total_bytes, 12);
            assert!(page1.has_more);
            assert_eq!(page1.next_offset, Some(5));
            assert_eq!(page1.verified_sha256, allowed.id);

            let page2 = restricted
                .read_page(&format!("blob:{}", allowed.id), 5, 0)
                .await
                .unwrap();
            assert_eq!(page2.content, " worl");
            assert!(page2.has_more);
            assert_eq!(page2.next_offset, Some(10));

            let page3 = restricted.read_page(&allowed.id, 10, 10).await.unwrap();
            assert_eq!(page3.content, "d!");
            assert!(!page3.has_more);
            assert_eq!(page3.next_offset, None);

            let err = restricted.read_page(&denied.id, 0, 10).await.unwrap_err();
            assert_eq!(err.kind, ErrorKind::Permission);
        });
    }

    #[test]
    fn put_verified_rejects_mismatched_store_digest() {
        futures::executor::block_on(async {
            let facade = ScopedArtifactFacade::new(Arc::new(TamperingPutStore));
            let err = facade.put_verified(b"payload".to_vec()).await.unwrap_err();
            assert_eq!(err.kind, ErrorKind::Session);
            assert!(err.message.contains("digest mismatch"));
        });
    }

    #[test]
    fn read_page_rejects_corrupted_blob_bytes() {
        futures::executor::block_on(async {
            let original = b"authentic bytes".to_vec();
            let valid_id = sha256_hex(&original);
            let facade = ScopedArtifactFacade::new(Arc::new(CorruptReadStore {
                bytes: b"corrupted bytes".to_vec(),
            }));
            let err = facade.read_page(&valid_id, 0, 100).await.unwrap_err();
            assert_eq!(err.kind, ErrorKind::Session);
            assert!(err.message.contains("digest mismatch"));
        });
    }
}
