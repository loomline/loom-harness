//! Lease-scoped [`SessionStore`] adapter ensuring every internal
//! `RuntimeSession` write carries the session's active [`WriterLease`] while
//! delegating active-branch resolution atomically to the inner store.

use std::sync::{Arc, Mutex};

use loom_core::{CommitSeq, LoomError};
use loom_session::{
    CommitReceipt, DurabilityLevel, EntryErasureRequest, EntryErasureResult, EntryId, EntryKind,
    Session, SessionEntry, SessionStore, SessionSummary, WriterLease,
};

/// Shared slot holding a session's currently owned [`WriterLease`].
pub type SharedWriterLease = Arc<Mutex<Option<WriterLease>>>;

/// Wraps a raw [`SessionStore`] and stamps the active [`WriterLease`] onto
/// mutations targeting the leased session id via `commit_batch`.
///
/// Active-branch resolution is delegated to `inner` via `branch_id = ""`, so
/// the underlying store resolves `session.branch_id` atomically under its own
/// mutation lock with zero cached branch drift or split-lock races.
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
            "",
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
                    "",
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
                    "",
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
                    "",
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

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::Message;
    use loom_session::{DEFAULT_BRANCH_ID, FileSessionStore, project_client, project_model};

    fn msg(text: &str) -> EntryKind {
        EntryKind::Message {
            message: Message::user(text),
        }
    }

    #[test]
    fn leased_store_follows_commit_batch_branch_switch_and_isolates_other_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let raw = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
        let primary = raw.create().unwrap();
        let other = raw.create().unwrap();

        let lease = raw.acquire_writer(&primary.id).unwrap();
        let shared_lease: SharedWriterLease = Arc::new(Mutex::new(Some(lease)));
        let leased = LeasedSessionStore::new(raw.clone(), Arc::clone(&shared_lease));

        let m1 = leased.append(&primary.id, msg("main-1")).unwrap();
        let m2 = leased.append(&primary.id, msg("main-2")).unwrap();

        // Switch primary to `feature` directly via leased.commit_batch.
        let f1 = leased
            .commit_batch(
                &primary.id,
                None,
                "feature",
                vec![msg("feature-1")],
                Some(&m1.id),
                None,
                DurabilityLevel::Process,
            )
            .unwrap()
            .entries
            .pop()
            .unwrap();
        assert_eq!(f1.parent_id.as_deref(), Some(m1.id.as_str()));

        // Every subsequent mutation through the leased adapter must stay on `feature`.
        let f2 = leased.append(&primary.id, msg("feature-2")).unwrap();
        assert_eq!(f2.parent_id.as_deref(), Some(f1.id.as_str()));

        let f3 = leased
            .append_transaction(&primary.id, &mut |loaded| {
                assert_eq!(loaded.branch_id, "feature");
                assert_eq!(loaded.leaf.as_deref(), Some(f2.id.as_str()));
                Ok(Some(msg("feature-3")))
            })
            .unwrap()
            .expect("tx entry");
        assert_eq!(f3.parent_id.as_deref(), Some(f2.id.as_str()));

        let forked = leased.fork(&primary.id, &f1.id).unwrap();
        assert_eq!(forked.branch_id, "feature");
        assert_eq!(forked.leaf.as_deref(), Some(f1.id.as_str()));

        let f4 = leased
            .fork_and_append(&primary.id, &f1.id, msg("feature-4"))
            .unwrap();
        assert_eq!(f4.parent_id.as_deref(), Some(f1.id.as_str()));

        let f5 = leased
            .fork_checked(&primary.id, Some(&f4.id), &f4.id, Some(msg("feature-5")))
            .unwrap()
            .expect("fork_checked entry");
        assert_eq!(f5.parent_id.as_deref(), Some(f4.id.as_str()));

        leased.set_leaf(&primary.id, &f4.id).unwrap();
        let f6 = leased
            .append_from(&primary.id, &f4.id, msg("feature-6"))
            .unwrap();
        assert_eq!(f6.parent_id.as_deref(), Some(f4.id.as_str()));

        let f7 = leased
            .commit_batch(
                &primary.id,
                None,
                "",
                vec![msg("feature-7")],
                None,
                None,
                DurabilityLevel::Process,
            )
            .unwrap()
            .entries
            .pop()
            .unwrap();
        assert_eq!(f7.parent_id.as_deref(), Some(f6.id.as_str()));

        // Mutations targeting a different session must not inherit primary's lease or branch.
        let other_root = leased.append(&other.id, msg("other-main")).unwrap();
        let other_next = leased.append(&other.id, msg("other-next")).unwrap();
        assert_eq!(
            other_next.parent_id.as_deref(),
            Some(other_root.id.as_str())
        );
        assert_eq!(raw.load(&other.id).unwrap().branch_id, DEFAULT_BRANCH_ID);

        let loaded = raw.load(&primary.id).unwrap();
        assert_eq!(loaded.branch_id, "feature");
        assert_eq!(loaded.leaf.as_deref(), Some(f7.id.as_str()));
        assert_eq!(loaded.branches.get(DEFAULT_BRANCH_ID), Some(&Some(m2.id)));
        assert_eq!(loaded.branches.get("feature"), Some(&Some(f7.id)));
        assert_eq!(
            project_model(&loaded).unwrap().messages,
            vec![
                Message::user("main-1"),
                Message::user("feature-1"),
                Message::user("feature-4"),
                Message::user("feature-6"),
                Message::user("feature-7"),
            ]
        );
        assert_eq!(project_client(&loaded).unwrap().branch_id, "feature");
        for commit in &loaded.commits[2..] {
            assert_eq!(commit.branch_id, "feature");
        }
    }

    #[test]
    fn explicit_takeover_lease_with_empty_branch_preserves_canonical_active_branch() {
        let dir = tempfile::tempdir().unwrap();
        let raw = Arc::new(FileSessionStore::new(dir.path().join("sessions")));
        let created = raw.create().unwrap();
        let m1 = raw.append(&created.id, msg("main-1")).unwrap();
        let m2 = raw.append(&created.id, msg("main-2")).unwrap();

        let lease1 = raw.acquire_writer(&created.id).unwrap();
        let shared_lease: SharedWriterLease = Arc::new(Mutex::new(Some(lease1)));
        let leased = LeasedSessionStore::new(raw.clone(), Arc::clone(&shared_lease));

        // Another owner takes over and switches the session to `feature`.
        let takeover = raw.takeover_writer(&created.id).unwrap();
        let f1 = raw
            .commit_batch(
                &created.id,
                Some(&takeover),
                "feature",
                vec![msg("feature-takeover")],
                Some(&m1.id),
                None,
                DurabilityLevel::Process,
            )
            .unwrap()
            .entries
            .pop()
            .unwrap();

        // Calling leased.commit_batch with explicit `Some(&takeover)` and `""`
        // must preserve canonical `feature` without stamping stale state.
        let f2 = leased
            .commit_batch(
                &created.id,
                Some(&takeover),
                "",
                vec![msg("feature-after-takeover")],
                None,
                None,
                DurabilityLevel::Process,
            )
            .unwrap()
            .entries
            .pop()
            .unwrap();
        assert_eq!(f2.parent_id.as_deref(), Some(f1.id.as_str()));

        let loaded = raw.load(&created.id).unwrap();
        assert_eq!(loaded.branch_id, "feature");
        assert_eq!(loaded.branches.get(DEFAULT_BRANCH_ID), Some(&Some(m2.id)));
        assert_eq!(loaded.branches.get("feature"), Some(&Some(f2.id)));
    }
}
