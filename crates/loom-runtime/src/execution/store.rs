//! Lease-scoped [`SessionStore`] adapter ensuring every internal
//! `RuntimeSession` write carries the session's active [`WriterLease`].

use std::sync::{Arc, Mutex};

use loom_core::{CommitSeq, LoomError};
use loom_session::{
    CommitReceipt, DEFAULT_BRANCH_ID, DurabilityLevel, EntryErasureRequest, EntryErasureResult,
    EntryId, EntryKind, Session, SessionEntry, SessionStore, SessionSummary, WriterLease,
};

/// Shared slot holding a session's currently owned [`WriterLease`].
pub type SharedWriterLease = Arc<Mutex<Option<WriterLease>>>;

/// Wraps a raw [`SessionStore`] and stamps the active [`WriterLease`] onto
/// mutations targeting the leased session id via `commit_batch`.
///
/// External callers holding the raw underlying store remain subject to
/// single-writer fencing and fail with `session_active` while the lease is
/// held; stale leases fail with `writer_fenced`.
pub struct LeasedSessionStore {
    inner: Arc<dyn SessionStore>,
    lease: SharedWriterLease,
}

impl LeasedSessionStore {
    pub fn new(inner: Arc<dyn SessionStore>, lease: SharedWriterLease) -> Self {
        Self { inner, lease }
    }

    pub fn inner(&self) -> &Arc<dyn SessionStore> {
        &self.inner
    }

    fn active_lease_for(&self, id: &str) -> Option<WriterLease> {
        let guard = self.lease.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().filter(|l| l.session_id == id).cloned()
    }

    fn commit_one(
        &self,
        id: &str,
        lease: &WriterLease,
        kind: EntryKind,
        parent_id: Option<&EntryId>,
        expected_revision: Option<CommitSeq>,
    ) -> Result<SessionEntry, LoomError> {
        let mut receipt = self.inner.commit_batch(
            id,
            Some(lease),
            DEFAULT_BRANCH_ID,
            vec![kind],
            parent_id,
            expected_revision,
            DurabilityLevel::Process,
        )?;
        receipt
            .entries
            .pop()
            .ok_or_else(|| LoomError::session("commit_batch returned no entry"))
    }
}

impl SessionStore for LeasedSessionStore {
    fn create(&self) -> Result<Session, LoomError> {
        self.inner.create()
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        self.inner.load(id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        self.inner.list()
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        match self.active_lease_for(id) {
            Some(lease) => self.commit_one(id, &lease, kind, None, None),
            None => self.inner.append(id, kind),
        }
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        match self.active_lease_for(id) {
            Some(lease) => self.commit_one(id, &lease, kind, Some(parent_id), None),
            None => self.inner.append_from(id, parent_id, kind),
        }
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        match self.active_lease_for(id) {
            Some(lease) => {
                self.inner.commit_batch(
                    id,
                    Some(&lease),
                    DEFAULT_BRANCH_ID,
                    Vec::new(),
                    Some(leaf),
                    None,
                    DurabilityLevel::Process,
                )?;
                Ok(())
            }
            None => self.inner.set_leaf(id, leaf),
        }
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        match self.active_lease_for(id) {
            Some(lease) => {
                let session = self.inner.load(id)?;
                if session.get(entry_id).is_none() {
                    return Err(LoomError::session(format!("unknown entry: {entry_id}")));
                }
                self.inner.commit_batch(
                    id,
                    Some(&lease),
                    DEFAULT_BRANCH_ID,
                    Vec::new(),
                    Some(entry_id),
                    Some(session.commit_seq),
                    DurabilityLevel::Process,
                )?;
                self.inner.load(id)
            }
            None => self.inner.fork(id, entry_id),
        }
    }

    fn fork_and_append(
        &self,
        id: &str,
        entry_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        match self.active_lease_for(id) {
            Some(lease) => self.commit_one(id, &lease, kind, Some(entry_id), None),
            None => self.inner.fork_and_append(id, entry_id, kind),
        }
    }

    fn fork_checked(
        &self,
        id: &str,
        expected_leaf: Option<&EntryId>,
        entry_id: &EntryId,
        kind: Option<EntryKind>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        match self.active_lease_for(id) {
            Some(lease) => {
                let session = self.inner.load(id)?;
                if session.leaf.as_ref() != expected_leaf {
                    return Err(LoomError::session("session branch changed concurrently"));
                }
                if session.get(entry_id).is_none() {
                    return Err(LoomError::session(format!("unknown entry: {entry_id}")));
                }
                let entries = match kind {
                    Some(kind) => vec![kind],
                    None => Vec::new(),
                };
                let mut receipt = self.inner.commit_batch(
                    id,
                    Some(&lease),
                    DEFAULT_BRANCH_ID,
                    entries,
                    Some(entry_id),
                    Some(session.commit_seq),
                    DurabilityLevel::Process,
                )?;
                Ok(receipt.entries.pop())
            }
            None => self.inner.fork_checked(id, expected_leaf, entry_id, kind),
        }
    }

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        match self.active_lease_for(id) {
            Some(lease) => {
                let session = self.inner.load(id)?;
                match decide(&session)? {
                    Some(kind) => Ok(Some(self.commit_one(
                        id,
                        &lease,
                        kind,
                        None,
                        Some(session.commit_seq),
                    )?)),
                    None => Ok(None),
                }
            }
            None => self.inner.append_transaction(id, decide),
        }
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
        expected_revision: Option<CommitSeq>,
        durability: DurabilityLevel,
    ) -> Result<CommitReceipt, LoomError> {
        let fallback = if lease.is_none() {
            self.active_lease_for(id)
        } else {
            None
        };
        let effective = lease.or(fallback.as_ref());
        self.inner.commit_batch(
            id,
            effective,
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
        let fallback = if lease.is_none() {
            self.active_lease_for(id)
        } else {
            None
        };
        let effective = lease.or(fallback.as_ref());
        self.inner.preflight_erasure(id, effective, request)
    }

    fn erase_entries(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        request: EntryErasureRequest,
    ) -> Result<EntryErasureResult, LoomError> {
        let fallback = if lease.is_none() {
            self.active_lease_for(id)
        } else {
            None
        };
        let effective = lease.or(fallback.as_ref());
        self.inner.erase_entries(id, effective, request)
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        self.inner.delete(id)
    }
}
