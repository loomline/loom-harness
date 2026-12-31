use crate::session_support;
use std::sync::{Arc, Mutex};

use crate::session_support::bypass_config;
use async_trait::async_trait;
use loom_artifacts::BlobStore;
use loom_core::{ArtifactRef, ErrorKind, LoomError, Message, ModelEvent, Usage};
use loom_runtime::{RuntimeHooks, RuntimeSession, SecurityErasureRequest, SessionOptions};
use loom_session::{
    EntryId, EntryKind, Session, SessionEntry, SessionStore, SessionSummary, UsageOrigin,
};
use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};

/// Wraps a `SessionStore` and records call ordering so the test can prove
/// `erase_entries` completes before `SecurityErasure` reloads `cache_tracker`.
struct OrderingSessionStore {
    inner: Arc<MemorySessionStore>,
    events: Arc<Mutex<Vec<&'static str>>>,
    erase_usage_input: u64,
}

impl SessionStore for OrderingSessionStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        self.events.lock().unwrap().push("load");
        self.inner.load(id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        self.inner.append(id, kind)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        self.inner.append_from(id, parent_id, kind)
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        self.inner.set_leaf(id, leaf)
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        self.inner.fork(id, entry_id)
    }

    fn preflight_erasure(
        &self,
        id: &str,
        lease: Option<&loom_session::WriterLease>,
        request: &loom_session::EntryErasureRequest,
    ) -> Result<(), LoomError> {
        self.inner.preflight_erasure(id, lease, request)
    }

    fn erase_entries(
        &self,
        id: &str,
        lease: Option<&loom_session::WriterLease>,
        request: loom_session::EntryErasureRequest,
    ) -> Result<loom_session::EntryErasureResult, LoomError> {
        self.events.lock().unwrap().push("erase_entries");
        let result = self.inner.erase_entries(id, lease, request)?;
        // Append a distinct Usage entry representing post-`erase_entries` state
        // so cache-tracker replay immediately distinguishes pre- vs post-erase loads.
        self.inner.append(
            id,
            EntryKind::Usage {
                usage: Usage {
                    input_tokens: self.erase_usage_input,
                    output_tokens: 1,
                    cache_read_input_tokens: Some(0),
                    cache_creation_input_tokens: None,
                    ..Default::default()
                },
                model: Some("mock-model".to_string()),
                origin: UsageOrigin::Main,
            },
        )?;
        Ok(result)
    }
}

/// Fails `erase` for one specific blob ID so `erase_for_security` exercises
/// the partial-blob-failure audit path.
struct FailOneBlobStore {
    inner: Arc<MemoryBlobStore>,
    fail_id: String,
}

#[async_trait]
impl BlobStore for FailOneBlobStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        self.inner.put(bytes).await
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        self.inner.len(artifact).await
    }

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        self.inner.read(artifact, offset, limit).await
    }

    async fn erase(&self, id: &str) -> Result<bool, LoomError> {
        if id == self.fail_id {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "simulated blob erase failure",
            ));
        }
        self.inner.erase(id).await
    }
}

#[tokio::test]
async fn partial_blob_failure_erasure_runs_erase_entries_before_reseeding_cache_tracker() {
    let env = session_support::TestEnv::new();
    let events = Arc::new(Mutex::new(Vec::new()));
    let store = Arc::new(OrderingSessionStore {
        inner: env.store.clone(),
        events: Arc::clone(&events),
        erase_usage_input: 700,
    });
    let b1 = env.blob.put(b"ERASED_FIRST".to_vec()).await.unwrap();
    let b2 = env.blob.put(b"FAILS_SECOND".to_vec()).await.unwrap();
    let blobs = Arc::new(FailOneBlobStore {
        inner: env.blob.clone(),
        fail_id: b2.id.clone(),
    });

    let cfg = bypass_config("mock-model");
    let resolved = env.resolved(&cfg, "mock-model");
    let mut session = RuntimeSession::new(
        env.paths(),
        cfg,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("ok")),
        ]]))),
        SessionOptions::new()
            .with_session_store(store.clone())
            .with_blob_store(blobs)
            .with_api_key_store(env.api_keys.clone()),
        RuntimeHooks::new(),
    )
    .unwrap();

    // Seed two prior main Usage entries so pre-erasure replay would leave
    // prev_prompt_tokens = 111 (not 222, which is only penultimate after
    // `erase_entries` appends 700).
    let sid = session.session_id().to_string();
    for tokens in [111_u64, 222_u64] {
        env.store
            .append(
                &sid,
                EntryKind::Usage {
                    usage: Usage {
                        input_tokens: tokens,
                        output_tokens: 1,
                        cache_read_input_tokens: Some(0),
                        cache_creation_input_tokens: None,
                        ..Default::default()
                    },
                    model: Some("mock-model".to_string()),
                    origin: UsageOrigin::Main,
                },
            )
            .unwrap();
    }

    events.lock().unwrap().clear();
    let err = session
        .erase_for_security(
            SecurityErasureRequest::new("partial blob failure")
                .with_blob_id(&b1.id)
                .unwrap()
                .with_blob_id(&b2.id)
                .unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Session);
    let details = err.details.expect("partial failure details");
    assert_eq!(details["erased_blob_ids"], serde_json::json!([b1.id]));
    assert_eq!(details["failed_blob_ids"], serde_json::json!([b2.id]));
    assert!(details["partial_audit_entry_id"].is_string());

    let recorded = events.lock().unwrap().clone();
    let erase_idx = recorded
        .iter()
        .position(|e| *e == "erase_entries")
        .expect("erase_entries must be invoked");
    let first_load_after_erase = recorded[erase_idx + 1..]
        .iter()
        .position(|e| *e == "load")
        .expect("SecurityErasure must reload session after erase_entries");
    assert!(erase_idx < erase_idx + 1 + first_load_after_erase);

    // Pre-erasure replay gives 111; post-`erase_entries` replay gives 222.
    assert_eq!(
        session
            .request_projector()
            .cache_telemetry()
            .prev_prompt_tokens,
        Some(222),
        "cache_tracker must reflect post-erase_entries session state"
    );
}
