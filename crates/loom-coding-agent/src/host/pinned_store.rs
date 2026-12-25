use std::sync::{Arc, Mutex};

use loom_core::LoomError;
use loom_session::{
    CommitReceipt, DurabilityLevel, EntryErasureRequest, EntryErasureResult, EntryId, EntryKind,
    Session, SessionEntry, SessionStore, SessionSummary, WriterLease,
};

pub(super) struct PinnedSessionStore {
    inner: Arc<dyn SessionStore>,
    pinned: Mutex<Option<Session>>,
}

impl PinnedSessionStore {
    pub(super) fn new(inner: Arc<dyn SessionStore>, pinned: Session) -> Self {
        Self {
            inner,
            pinned: Mutex::new(Some(pinned)),
        }
    }
}

impl SessionStore for PinnedSessionStore {
    fn create(&self) -> Result<Session, LoomError> {
        if let Some(session) = self
            .pinned
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            return Ok(session);
        }
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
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

    fn fork_and_append(
        &self,
        id: &str,
        entry_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        self.inner.fork_and_append(id, entry_id, kind)
    }

    fn fork_checked(
        &self,
        id: &str,
        expected_leaf: Option<&EntryId>,
        entry_id: &EntryId,
        kind: Option<EntryKind>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        self.inner.fork_checked(id, expected_leaf, entry_id, kind)
    }

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        self.inner.append_transaction(id, decide)
    }

    fn supports_writer_leases(&self) -> bool {
        self.inner.supports_writer_leases()
    }

    fn acquire_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        self.inner.acquire_writer(id)
    }

    fn takeover_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        self.inner.takeover_writer(id)
    }

    fn release_writer(&self, lease: &WriterLease) -> Result<(), LoomError> {
        self.inner.release_writer(lease)
    }

    fn current_writer_epoch(&self, id: &str) -> Result<u64, LoomError> {
        self.inner.current_writer_epoch(id)
    }

    fn commit_batch(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        branch_id: &str,
        entries: Vec<EntryKind>,
        parent_id: Option<&EntryId>,
        expected_revision: Option<loom_core::CommitSeq>,
        durability: DurabilityLevel,
    ) -> Result<CommitReceipt, LoomError> {
        self.inner.commit_batch(
            id,
            lease,
            branch_id,
            entries,
            parent_id,
            expected_revision,
            durability,
        )
    }

    fn preflight_erasure(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        request: &EntryErasureRequest,
    ) -> Result<(), LoomError> {
        self.inner.preflight_erasure(id, lease, request)
    }

    fn erase_entries(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        request: EntryErasureRequest,
    ) -> Result<EntryErasureResult, LoomError> {
        self.inner.erase_entries(id, lease, request)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
}
