use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;

use loom_core::{InteractionResolution, LoomError, PendingInteraction};
use loom_session::entry::{EntryId, EntryKind, SessionEntry};
use loom_session::{FileSessionStore, Session, SessionStore, SessionSummary, resolve_interaction};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-interaction-race-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&path).unwrap();
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// Delays every plain `load` until both racing threads have loaded the same
/// stale snapshot; atomic transactions bypass the barrier through the inner
/// store.
struct BarrierStore {
    inner: FileSessionStore,
    barrier: Arc<Barrier>,
}

impl SessionStore for BarrierStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        let session = self.inner.load(id)?;
        self.barrier.wait();
        Ok(session)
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

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        self.inner.append_transaction(id, decide)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
}

#[test]
fn concurrent_resolve_interaction_succeeds_once() {
    let dir = TempDir::new();
    let inner = FileSessionStore::new(dir.path.clone());
    let session = inner.create().unwrap();
    inner
        .append(
            &session.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::user_input("i1", "question?"),
            },
        )
        .unwrap();
    let store = Arc::new(BarrierStore {
        inner: inner.clone(),
        barrier: Arc::new(Barrier::new(2)),
    });
    let mut handles = Vec::new();
    for _ in 0..2 {
        let store = store.clone();
        let session_id = session.id.clone();
        handles.push(thread::spawn(move || {
            resolve_interaction(
                store.as_ref(),
                &session_id,
                "i1",
                InteractionResolution::approved(),
            )
        }));
    }
    let results: Vec<Result<SessionEntry, LoomError>> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();

    let successes = results.iter().filter(|result| result.is_ok()).count();
    assert_eq!(successes, 1, "exactly one resolve must win: {results:?}");
    if let Some(Err(error)) = results.iter().find(|result| result.is_err()) {
        assert!(
            error.message.contains("not pending"),
            "loser must observe the interaction as no longer pending: {error:?}"
        );
    }
    let entries = inner.load(&session.id).unwrap().entries;
    let resolutions = entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::InteractionResolved { .. }))
        .count();
    assert_eq!(resolutions, 1, "only one resolution entry may be appended");
}
