//! Canonical session store trait, summaries, and file-backed implementation.

mod async_file;
mod file;
mod lock;
mod parse;

use loom_core::{CommitSeq, LoomError};

use crate::commit::{CommitReceipt, DEFAULT_BRANCH_ID, DurabilityLevel, WriterLease};
use crate::entry::{EntryId, EntryKind, SessionEntry};
use crate::erasure::{EntryErasureRequest, EntryErasureResult};
use crate::session::Session;

pub use async_file::{AsyncFileSessionStore, DEFAULT_WRITER_QUEUE_CAPACITY};
pub use file::FileSessionStore;

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSummary {
    pub id: String,
    pub leaf: Option<EntryId>,
    pub entry_count: usize,
    pub message_count: usize,
    /// Session file modification time in Unix milliseconds, when available.
    pub updated_at: Option<u64>,
}

pub trait SessionStore: Send + Sync {
    fn create(&self) -> Result<Session, LoomError>;
    fn load(&self, id: &str) -> Result<Session, LoomError>;
    fn list(&self) -> Result<Vec<SessionSummary>, LoomError>;
    /// Append a child of the current leaf (root entry if the session has no leaf yet) and move the leaf to it.
    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError>;
    /// Append a child of an explicit parent entry and move the leaf to the new entry.
    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError>;
    /// Move the recorded leaf pointer (branch switch).
    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError>;
    /// Fork: verify `entry_id` exists in the session, set the leaf to it, and return the reloaded session.
    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError>;
    /// Fork at `entry_id` and append `kind` as its child as one coherent
    /// transaction. Stores may override this with a single locked/batched
    /// write; the default rolls the leaf back when the append fails.
    fn fork_and_append(
        &self,
        id: &str,
        entry_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        let before = self.load(id)?;
        let previous_leaf = before.leaf.clone();
        // With no previous leaf there is nothing `set_leaf` could restore on
        // failure, so append directly from the target parent instead of
        // moving the leaf first; `append_from` only moves it on success.
        if previous_leaf.is_none() {
            return self.append_from(id, entry_id, kind);
        }
        self.fork(id, entry_id)?;
        match self.append(id, kind) {
            Ok(entry) => Ok(entry),
            Err(error) => {
                if let Some(leaf) = previous_leaf
                    && let Err(rollback_error) = self.set_leaf(id, &leaf)
                {
                    return Err(LoomError::session(format!(
                        "failed to append after fork: {error}; rollback failed: {rollback_error}"
                    )));
                }
                Err(error)
            }
        }
    }
    /// Verify the session leaf still equals `expected_leaf`, then fork at
    /// `entry_id` and optionally append `kind` as its child. Stores that can
    /// hold a lock across the check and writes should override this so a
    /// concurrent branch change cannot be silently abandoned.
    fn fork_checked(
        &self,
        id: &str,
        expected_leaf: Option<&EntryId>,
        entry_id: &EntryId,
        kind: Option<EntryKind>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        let session = self.load(id)?;
        if session.leaf.as_ref() != expected_leaf {
            return Err(LoomError::session("session branch changed concurrently"));
        }
        match kind {
            Some(kind) => Ok(Some(self.fork_and_append(id, entry_id, kind)?)),
            None => {
                self.fork(id, entry_id)?;
                Ok(None)
            }
        }
    }
    /// Load the session under the store's mutation lock, let `decide` inspect
    /// it, and append the returned entry (if any) before releasing the lock.
    /// Default impls are not atomic; stores that can hold a lock across the
    /// check and append should override this so read-modify-append operations
    /// (interaction resolution, prompt snapshots) cannot race.
    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        let session = self.load(id)?;
        match decide(&session)? {
            Some(kind) => Ok(Some(self.append(id, kind)?)),
            None => Ok(None),
        }
    }
    /// Whether this store supports exclusive single-writer leases and epoch
    /// fencing via `acquire_writer`/`takeover_writer`/`release_writer`.
    fn supports_writer_leases(&self) -> bool {
        false
    }
    /// Acquire an exclusive single-writer lease for `id`.
    /// Fails closed with `LoomError::session_active` when another active lease exists.
    fn acquire_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        validate_session_id(id)?;
        Err(LoomError::session(
            "writer leases are not supported by this store",
        ))
    }
    /// Take over writer ownership for `id`, incrementing `writer_epoch` and
    /// fencing the previous owner.
    fn takeover_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        validate_session_id(id)?;
        Err(LoomError::session(
            "writer takeover is not supported by this store",
        ))
    }
    /// Release a previously acquired writer lease.
    fn release_writer(&self, lease: &WriterLease) -> Result<(), LoomError> {
        validate_session_id(&lease.session_id)?;
        Ok(())
    }
    /// Return the current highest `writer_epoch` known for `id`.
    fn current_writer_epoch(&self, id: &str) -> Result<u64, LoomError> {
        Ok(self.load(id)?.writer_epoch)
    }
    /// Atomically commit zero or more entries and advance the branch head as a
    /// single `CommitRecord` envelope.
    // Trait method implemented by `loom-coding-agent` and external stores; keep signature stable.
    #[allow(clippy::too_many_arguments)]
    fn commit_batch(
        &self,
        id: &str,
        _lease: Option<&WriterLease>,
        branch_id: &str,
        entries: Vec<EntryKind>,
        parent_id: Option<&EntryId>,
        expected_revision: Option<CommitSeq>,
        _durability: DurabilityLevel,
    ) -> Result<CommitReceipt, LoomError> {
        if !branch_id.is_empty() && branch_id.trim().is_empty() {
            return Err(LoomError::session("commit branch_id must not be blank"));
        }
        let session = self.load(id)?;
        if let Some(expected) = expected_revision
            && session.commit_seq != expected
        {
            return Err(LoomError::stale_revision(format!(
                "expected revision {expected}, found {}",
                session.commit_seq
            )));
        }
        let mut parent = parent_id.cloned().or(session.leaf);
        let mut committed = Vec::with_capacity(entries.len());
        for kind in entries {
            let entry = match &parent {
                Some(pid) => self.append_from(id, pid, kind)?,
                None => self.append(id, kind)?,
            };
            parent = Some(entry.id.clone());
            committed.push(entry);
        }
        if committed.is_empty()
            && let Some(pid) = parent_id
        {
            self.set_leaf(id, pid)?;
            parent = Some(pid.clone());
        }
        let reloaded = self.load(id)?;
        Ok(CommitReceipt {
            commit_seq: reloaded.commit_seq,
            writer_epoch: reloaded.writer_epoch,
            branch_id: if branch_id.is_empty() {
                if reloaded.branch_id.trim().is_empty() {
                    DEFAULT_BRANCH_ID.to_string()
                } else {
                    reloaded.branch_id
                }
            } else {
                branch_id.to_string()
            },
            head: parent,
            entries: committed,
        })
    }
    /// Validate that this store supports security erasure, that `lease` holds
    /// commit authority for session `id`, and that all targets in `request` are
    /// valid before any external side effects (such as blob deletion) run.
    fn preflight_erasure(
        &self,
        _id: &str,
        _lease: Option<&WriterLease>,
        _request: &EntryErasureRequest,
    ) -> Result<(), LoomError> {
        Err(LoomError::session(
            "security entry erasure is not supported by this store",
        ))
    }

    /// Permanently redact targeted entries in session `id` and append a durable
    /// [`EntryKind::SecurityErasure`] audit record (respecting any active
    /// writer lease). Stores that do not implement security erasure fail closed.
    fn erase_entries(
        &self,
        _id: &str,
        _lease: Option<&WriterLease>,
        _request: EntryErasureRequest,
    ) -> Result<EntryErasureResult, LoomError> {
        Err(LoomError::session(
            "security entry erasure is not supported by this store",
        ))
    }

    /// Delete a session and its history. Stores that cannot delete sessions
    /// inherit this default error so existing mocks keep compiling.
    fn delete(&self, _id: &str) -> Result<(), LoomError> {
        Err(LoomError::session("session deletion is not supported"))
    }
}

pub fn validate_session_id(id: &str) -> Result<(), LoomError> {
    if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        return Err(LoomError::session(format!("invalid session id: {id}")));
    }
    Ok(())
}
