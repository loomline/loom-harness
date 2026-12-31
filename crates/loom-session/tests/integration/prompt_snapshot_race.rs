use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Barrier};
use std::thread;

use loom_core::{LoomError, PromptSection};
use loom_session::entry::{EntryId, EntryKind, SessionEntry};
use loom_session::{
    FileSessionStore, Session, SessionStore, SessionSummary, record_prompt_snapshot,
};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "loom-session-prompt-snapshot-race-test-{}-{}",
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
fn concurrent_prompt_snapshot_compare_and_append_is_serialized() {
    let dir = TempDir::new();
    let inner = FileSessionStore::new(dir.path.clone());
    let session = inner.create().unwrap();
    let store = Arc::new(BarrierStore {
        inner: inner.clone(),
        barrier: Arc::new(Barrier::new(2)),
    });
    let sections = vec![PromptSection::new("a", "A", "body")];
    let inputs = [
        ("prompt-1", vec!["tool-1".to_string()]),
        ("prompt-2", vec!["tool-2".to_string()]),
    ];
    let mut handles = Vec::new();
    for (prompt, tools) in inputs {
        let store = store.clone();
        let session_id = session.id.clone();
        let sections = sections.clone();
        handles.push(thread::spawn(move || {
            record_prompt_snapshot(store.as_ref(), &session_id, prompt, &sections, &tools)
        }));
    }
    let results: Vec<Result<Option<SessionEntry>, LoomError>> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    for result in &results {
        assert!(result.is_ok(), "snapshot failed: {result:?}");
        assert!(result.as_ref().unwrap().is_some());
    }

    let entries = inner.load(&session.id).unwrap().entries;
    let snapshots: Vec<(Option<Vec<String>>, bool)> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::PromptSnapshot {
                changed_sections,
                tools_changed,
                ..
            } => Some((changed_sections.clone(), *tools_changed)),
            _ => None,
        })
        .collect();
    assert_eq!(snapshots.len(), 2, "both snapshots should be appended");
    let first_count = snapshots
        .iter()
        .filter(|(sections, tools_changed)| sections.is_none() && !tools_changed)
        .count();
    let changed_count = snapshots
        .iter()
        .filter(|(sections, tools_changed)| {
            sections.as_deref() == Some(&["system".to_string()][..]) && *tools_changed
        })
        .count();
    assert_eq!(
        (first_count, changed_count),
        (1, 1),
        "second snapshot must compare against the first: {snapshots:?}"
    );
}
