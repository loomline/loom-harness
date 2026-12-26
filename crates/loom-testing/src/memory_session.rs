use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use loom_core::{CommitSeq, LoomError};
use loom_session::commit::{
    BranchId, CommitReceipt, CommitRecord, DEFAULT_BRANCH_ID, DurabilityLevel, WriterLease,
};
use loom_session::entry::{EntryId, EntryKind, SessionEntry};
use loom_session::erasure::{
    EntryErasureRequest, EntryErasureResult, apply_erasure_in_memory, validate_erasure_request,
    validate_erasure_targets,
};
use loom_session::session::Session;
use loom_session::store::{SessionStore, SessionSummary, validate_session_id};

struct StoredSession {
    entries: Vec<SessionEntry>,
    leaf: Option<EntryId>,
    commit_seq: CommitSeq,
    writer_epoch: u64,
    active_writer_epoch: Option<u64>,
    branch_id: BranchId,
    branches: BTreeMap<BranchId, Option<EntryId>>,
    commits: Vec<CommitRecord>,
    updated_at: u64,
    next_entry: u64,
}

impl Default for StoredSession {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            leaf: None,
            commit_seq: CommitSeq::ZERO,
            writer_epoch: 0,
            active_writer_epoch: None,
            branch_id: DEFAULT_BRANCH_ID.to_string(),
            branches: BTreeMap::new(),
            commits: Vec::new(),
            updated_at: 0,
            next_entry: 0,
        }
    }
}

impl StoredSession {
    fn snapshot(&self, id: &str) -> Session {
        Session {
            id: id.to_string(),
            entries: self.entries.clone(),
            leaf: self.leaf.clone(),
            commit_seq: self.commit_seq,
            writer_epoch: self.writer_epoch,
            branch_id: self.branch_id.clone(),
            branches: self.branches.clone(),
            commits: self.commits.clone(),
        }
    }

    fn generate_entry_id(&mut self, staged: &[SessionEntry]) -> EntryId {
        loop {
            self.next_entry += 1;
            let id = format!("entry-{}", self.next_entry);
            if self.entries.iter().all(|entry| entry.id != id)
                && staged.iter().all(|entry| entry.id != id)
            {
                return id;
            }
        }
    }

    fn check_authority(
        &self,
        session_id: &str,
        lease: Option<&WriterLease>,
    ) -> Result<u64, LoomError> {
        match lease {
            Some(lease) => {
                if lease.session_id != session_id {
                    return Err(LoomError::writer_fenced(format!(
                        "writer lease is for session `{}`, not `{session_id}`",
                        lease.session_id
                    )));
                }
                match self.active_writer_epoch {
                    Some(active) if active == lease.writer_epoch => Ok(active),
                    Some(active) => Err(LoomError::writer_fenced(format!(
                        "stale writer epoch {} (active epoch is {active})",
                        lease.writer_epoch
                    ))),
                    None => Err(LoomError::writer_fenced(format!(
                        "writer lease epoch {} is no longer active",
                        lease.writer_epoch
                    ))),
                }
            }
            None => {
                if let Some(active) = self.active_writer_epoch {
                    return Err(LoomError::session_active(format!(
                        "session is locked by active writer epoch {active}"
                    )));
                }
                Ok(self.writer_epoch)
            }
        }
    }

    fn commit(
        &mut self,
        writer_epoch: u64,
        branch_id: &str,
        kinds: Vec<EntryKind>,
        explicit_parent: Option<&EntryId>,
        durability: DurabilityLevel,
    ) -> Result<CommitReceipt, LoomError> {
        if !branch_id.is_empty() && branch_id.trim().is_empty() {
            return Err(LoomError::session("commit branch_id must not be blank"));
        }
        let effective_branch = if branch_id.is_empty() {
            if self.branch_id.is_empty() {
                DEFAULT_BRANCH_ID.to_string()
            } else {
                self.branch_id.clone()
            }
        } else {
            branch_id.to_string()
        };
        let branch_head = if effective_branch == self.branch_id {
            self.leaf.clone()
        } else {
            self.branches.get(&effective_branch).cloned().flatten()
        };
        let mut current_parent = match explicit_parent {
            Some(parent_id) => {
                if self.entries.iter().all(|entry| &entry.id != parent_id) {
                    return Err(LoomError::session(format!(
                        "unknown parent entry: {parent_id}"
                    )));
                }
                Some(parent_id.clone())
            }
            None => {
                if let Some(leaf) = branch_head.as_deref()
                    && self.entries.iter().all(|entry| entry.id != leaf)
                {
                    return Err(LoomError::session(format!(
                        "leaf references unknown entry: {leaf}"
                    )));
                }
                branch_head
            }
        };

        let mut new_entries = Vec::with_capacity(kinds.len());
        for kind in kinds {
            let id = self.generate_entry_id(&new_entries);
            let entry = SessionEntry::new(id, current_parent, kind);
            current_parent = Some(entry.id.clone());
            new_entries.push(entry);
        }

        let head = if new_entries.is_empty() {
            current_parent
        } else {
            new_entries.last().map(|entry| entry.id.clone())
        };
        let commit_seq = self.commit_seq.next();
        let record = CommitRecord::new(
            commit_seq,
            writer_epoch,
            &effective_branch,
            head.clone(),
            &new_entries,
            durability,
        );

        self.commit_seq = commit_seq;
        self.writer_epoch = self.writer_epoch.max(writer_epoch);
        self.entries.extend(new_entries.iter().cloned());
        self.branches.insert(effective_branch.clone(), head.clone());
        self.branch_id = effective_branch.clone();
        self.leaf = head.clone();
        self.commits.push(record);
        self.updated_at = now_millis();

        Ok(CommitReceipt {
            commit_seq,
            writer_epoch,
            branch_id: effective_branch,
            head,
            entries: new_entries,
        })
    }
}

#[derive(Default)]
struct State {
    sessions: BTreeMap<String, StoredSession>,
    next_session: u64,
}

/// In-memory [`SessionStore`] with deterministic ids (`session-1`, `session-2`,
/// per-session `entry-1`, `entry-2`, ...) and the same commit, lease, branch,
/// fork, and error semantics as `FileSessionStore`.
#[derive(Clone, Default)]
pub struct MemorySessionStore {
    state: Arc<Mutex<State>>,
}

impl MemorySessionStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn session_mut<'a>(state: &'a mut State, id: &str) -> Result<&'a mut StoredSession, LoomError> {
        state
            .sessions
            .get_mut(id)
            .ok_or_else(|| LoomError::session(format!("session not found: {id}")))
    }

    /// Snapshot of every session summary, sorted by id.
    pub fn sessions(&self) -> Vec<SessionSummary> {
        let state = self.lock();
        state
            .sessions
            .iter()
            .map(|(id, session)| summary(id, session))
            .collect()
    }

    /// Inspect the stored entries of a session.
    pub fn entries(&self, id: &str) -> Result<Vec<SessionEntry>, LoomError> {
        validate_session_id(id)?;
        let state = self.lock();
        let session = state
            .sessions
            .get(id)
            .ok_or_else(|| LoomError::session(format!("session not found: {id}")))?;
        Ok(session.entries.clone())
    }
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
        .unwrap_or(0)
}

fn summary(id: &str, session: &StoredSession) -> SessionSummary {
    let message_count = session
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::Message { .. }))
        .count();
    SessionSummary {
        id: id.to_string(),
        leaf: session.leaf.clone(),
        entry_count: session.entries.len(),
        message_count,
        updated_at: Some(session.updated_at),
    }
}

impl SessionStore for MemorySessionStore {
    fn create(&self) -> Result<Session, LoomError> {
        let mut state = self.lock();
        let id = loop {
            state.next_session += 1;
            let candidate = format!("session-{}", state.next_session);
            if !state.sessions.contains_key(&candidate) {
                break candidate;
            }
        };
        state.sessions.insert(
            id.clone(),
            StoredSession {
                updated_at: now_millis(),
                ..StoredSession::default()
            },
        );
        Ok(Session::empty(id))
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        validate_session_id(id)?;
        let state = self.lock();
        let session = state
            .sessions
            .get(id)
            .ok_or_else(|| LoomError::session(format!("session not found: {id}")))?;
        Ok(session.snapshot(id))
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        Ok(self.sessions())
    }

    fn supports_writer_leases(&self) -> bool {
        true
    }

    fn acquire_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        if session.active_writer_epoch.is_some() {
            return Err(LoomError::session_active(format!(
                "session already has an active writer lease: {id}"
            )));
        }
        session.writer_epoch = session.writer_epoch.saturating_add(1);
        session.active_writer_epoch = Some(session.writer_epoch);
        Ok(WriterLease {
            session_id: id.to_string(),
            writer_epoch: session.writer_epoch,
        })
    }

    fn takeover_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        session.writer_epoch = session.writer_epoch.saturating_add(1);
        session.active_writer_epoch = Some(session.writer_epoch);
        Ok(WriterLease {
            session_id: id.to_string(),
            writer_epoch: session.writer_epoch,
        })
    }

    fn release_writer(&self, lease: &WriterLease) -> Result<(), LoomError> {
        validate_session_id(&lease.session_id)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, &lease.session_id)?;
        if let Some(active) = session.active_writer_epoch
            && active != lease.writer_epoch
        {
            return Err(LoomError::writer_fenced(format!(
                "cannot release fenced lease epoch {} (active epoch is {active})",
                lease.writer_epoch
            )));
        }
        session.active_writer_epoch = None;
        Ok(())
    }

    fn current_writer_epoch(&self, id: &str) -> Result<u64, LoomError> {
        validate_session_id(id)?;
        let state = self.lock();
        let session = state
            .sessions
            .get(id)
            .ok_or_else(|| LoomError::session(format!("session not found: {id}")))?;
        Ok(session.writer_epoch)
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
        validate_session_id(id)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        let epoch = session.check_authority(id, lease)?;
        if let Some(expected) = expected_revision
            && session.commit_seq != expected
        {
            return Err(LoomError::stale_revision(format!(
                "expected revision {expected}, found {}",
                session.commit_seq
            )));
        }
        session.commit(epoch, branch_id, entries, parent_id, durability)
    }

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        let mut receipt = self.commit_batch(
            id,
            None,
            "",
            vec![kind],
            None,
            None,
            DurabilityLevel::Process,
        )?;
        Ok(receipt.entries.pop().expect("single entry committed"))
    }

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let (epoch, snapshot, branch) = {
            let session = Self::session_mut(&mut state, id)?;
            let epoch = session.check_authority(id, None)?;
            if let Some(leaf) = session.leaf.as_deref()
                && session.entries.iter().all(|entry| entry.id != leaf)
            {
                return Err(LoomError::session(format!(
                    "leaf references unknown entry: {leaf}"
                )));
            }
            (epoch, session.snapshot(id), session.branch_id.clone())
        };
        let Some(kind) = decide(&snapshot)? else {
            return Ok(None);
        };
        let session = Self::session_mut(&mut state, id)?;
        let mut receipt =
            session.commit(epoch, &branch, vec![kind], None, DurabilityLevel::Process)?;
        Ok(receipt.entries.pop())
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        let mut receipt = self.commit_batch(
            id,
            None,
            "",
            vec![kind],
            Some(parent_id),
            None,
            DurabilityLevel::Process,
        )?;
        Ok(receipt.entries.pop().expect("single entry committed"))
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        let epoch = session.check_authority(id, None)?;
        if session.entries.iter().all(|entry| &entry.id != leaf) {
            return Err(LoomError::session(format!("unknown leaf entry: {leaf}")));
        }
        let branch = session.branch_id.clone();
        session.commit(
            epoch,
            &branch,
            Vec::new(),
            Some(leaf),
            DurabilityLevel::Process,
        )?;
        Ok(())
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        let epoch = session.check_authority(id, None)?;
        if session.entries.iter().all(|entry| &entry.id != entry_id) {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        let branch = session.branch_id.clone();
        session.commit(
            epoch,
            &branch,
            Vec::new(),
            Some(entry_id),
            DurabilityLevel::Process,
        )?;
        Ok(session.snapshot(id))
    }

    fn fork_and_append(
        &self,
        id: &str,
        entry_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        let epoch = session.check_authority(id, None)?;
        if session.entries.iter().all(|entry| &entry.id != entry_id) {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        let branch = session.branch_id.clone();
        let mut receipt = session.commit(
            epoch,
            &branch,
            vec![kind],
            Some(entry_id),
            DurabilityLevel::Process,
        )?;
        Ok(receipt.entries.pop().expect("single entry committed"))
    }

    fn fork_checked(
        &self,
        id: &str,
        expected_leaf: Option<&EntryId>,
        entry_id: &EntryId,
        kind: Option<EntryKind>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        let epoch = session.check_authority(id, None)?;
        if session.leaf.as_ref() != expected_leaf {
            return Err(LoomError::session("session branch changed concurrently"));
        }
        if session.entries.iter().all(|entry| &entry.id != entry_id) {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        let branch = session.branch_id.clone();
        let kinds = kind.into_iter().collect();
        let mut receipt = session.commit(
            epoch,
            &branch,
            kinds,
            Some(entry_id),
            DurabilityLevel::Process,
        )?;
        Ok(receipt.entries.pop())
    }

    fn preflight_erasure(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        request: &EntryErasureRequest,
    ) -> Result<(), LoomError> {
        validate_session_id(id)?;
        let validated = validate_erasure_request(request)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        let _ = session.check_authority(id, lease)?;
        validate_erasure_targets(&session.entries, &validated.entry_ids)
    }

    fn erase_entries(
        &self,
        id: &str,
        lease: Option<&WriterLease>,
        request: EntryErasureRequest,
    ) -> Result<EntryErasureResult, LoomError> {
        validate_session_id(id)?;
        let validated = validate_erasure_request(&request)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        let epoch = session.check_authority(id, lease)?;
        apply_erasure_in_memory(
            &mut session.entries,
            &mut session.commits,
            &validated.entry_ids,
            &validated.blob_ids,
        )?;
        let branch = session.branch_id.clone();
        let mut receipt = session.commit(
            epoch,
            &branch,
            vec![EntryKind::SecurityErasure {
                reason: validated.reason,
                erased_entry_ids: validated.entry_ids.clone(),
                erased_blob_ids: validated.blob_ids.clone(),
                erased_at_ms: validated.erased_at_ms,
            }],
            None,
            DurabilityLevel::PowerLoss,
        )?;
        let audit_entry = receipt
            .entries
            .pop()
            .expect("security erasure audit entry committed");
        Ok(EntryErasureResult {
            audit_entry,
            erased_entry_ids: validated.entry_ids,
            erased_blob_ids: validated.blob_ids,
        })
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        match state.sessions.remove(id) {
            Some(_) => Ok(()),
            None => Err(LoomError::session(format!("session not found: {id}"))),
        }
    }
}
