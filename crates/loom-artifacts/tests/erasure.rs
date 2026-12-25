use async_trait::async_trait;
use futures::executor::block_on;
use loom_artifacts::{BlobStore, FileBlobStore, read_artifact_page};
use loom_core::{ArtifactRef, ErrorKind, LoomError};

struct UnsupportedEraseStore;

#[async_trait]
impl BlobStore for UnsupportedEraseStore {
    async fn put(&self, _bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        Err(LoomError::session("unused"))
    }

    async fn len(&self, _artifact: &ArtifactRef) -> Result<u64, LoomError> {
        Err(LoomError::session("unused"))
    }

    async fn read(
        &self,
        _artifact: &ArtifactRef,
        _offset: usize,
        _limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        Err(LoomError::session("unused"))
    }
}

#[test]
fn default_blob_store_erase_fails_closed() {
    let err = block_on(UnsupportedEraseStore.erase(&"a".repeat(64))).unwrap_err();
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
}

#[test]
fn file_blob_store_erase_removes_blob_persists_across_reopen_and_rejects_traversal() {
    let root = std::env::temp_dir().join(format!("loom-artifacts-erase-{}", uuid::Uuid::new_v4()));
    let store = FileBlobStore::for_dir(root.clone());

    let stored = block_on(store.put(b"TOP_SECRET_BLOB_PAYLOAD".to_vec())).unwrap();
    let page = block_on(read_artifact_page(&store, &stored.id, 0, 1024)).unwrap();
    assert_eq!(page.content, "TOP_SECRET_BLOB_PAYLOAD");

    // Path traversal and malformed digests fail closed with InvalidRequest.
    for invalid in ["../escape", "not-a-sha", "", "/etc/passwd"] {
        let err = block_on(store.erase(invalid)).unwrap_err();
        assert_eq!(
            err.kind,
            ErrorKind::InvalidRequest,
            "invalid id {invalid:?} must be rejected"
        );
    }

    // Uppercase hex id is normalized and erased.
    assert!(block_on(store.erase(&stored.id.to_ascii_uppercase())).unwrap());
    // Second erase is idempotent and reports false.
    assert!(!block_on(store.erase(&stored.id)).unwrap());

    // Subsequent len/read/read_artifact_page fail closed with NotFound, including after reopen.
    let reopened = FileBlobStore::for_dir(root.clone());
    assert_eq!(
        block_on(reopened.len(&stored)).unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        block_on(reopened.read(&stored, 0, 64)).unwrap_err().kind,
        ErrorKind::NotFound
    );
    assert_eq!(
        block_on(read_artifact_page(&reopened, &stored.id, 0, 64))
            .unwrap_err()
            .kind,
        ErrorKind::NotFound
    );

    let _ = std::fs::remove_dir_all(root);
}
