//! File-backed atomic commit-enveloped [`SessionStore`].

use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use loom_core::{CommitSeq, LoomError};
use uuid::Uuid;

use crate::commit::{CommitReceipt, CommitRecord, DEFAULT_BRANCH_ID, DurabilityLevel, WriterLease};
use crate::entry::{EntryId, EntryKind, SessionEntry};
use crate::erasure::{
    EntryErasureRequest, EntryErasureResult, apply_erasure_in_memory, serialize_committed_session,
    validate_erasure_request, validate_erasure_targets,
};
use crate::session::Session;

use super::lock::{
    acquire_writer_lease, check_commit_authority, current_epoch, release_writer_lease,
    remove_lock_file_if_idle, session_lock, takeover_writer_lease,
};
use super::parse::{parse_committed_contents, read_session_contents};
use super::{SessionStore, SessionSummary, validate_session_id};

#[derive(Debug, Clone)]
pub struct FileSessionStore {
    root: PathBuf,
}

impl FileSessionStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn session_path(&self, id: &str) -> PathBuf {
        self.root.join(format!("{id}.jsonl"))
    }

    pub(super) fn write_append_buffer(
        path: &Path,
        buffer: &str,
        durability: DurabilityLevel,
    ) -> Result<(), LoomError> {
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|err| {
                LoomError::session(format!(
                    "failed to open session file {}: {err}",
                    path.display()
                ))
            })?;
        file.write_all(buffer.as_bytes()).map_err(|err| {
            LoomError::session(format!(
                "failed to write session file {}: {err}",
                path.display()
            ))
        })?;
        file.flush().map_err(|err| {
            LoomError::session(format!(
                "failed to flush session file {}: {err}",
                path.display()
            ))
        })?;
        if durability == DurabilityLevel::PowerLoss {
            file.sync_data().map_err(|err| {
                LoomError::session(format!(
                    "failed to sync session file {}: {err}",
                    path.display()
                ))
            })?;
        }
        Ok(())
    }

    fn atomic_write(
        path: &Path,
        bytes: &[u8],
        durability: DurabilityLevel,
    ) -> Result<(), LoomError> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("session");
        let temp = parent.join(format!("{name}.tmp-{}", Uuid::new_v4().simple()));
        write_file_atomically(path, &temp, bytes, durability, |temp, bytes, dur| {
            let mut file = File::create(temp)?;
            file.write_all(bytes)?;
            file.flush()?;
            if dur == DurabilityLevel::PowerLoss {
                file.sync_data()?;
            }
            Ok(())
        })
        .map_err(|err| {
            LoomError::session(format!(
                "failed to replace session file {}: {err}",
                path.display()
            ))
        })
    }

    fn append_raw_lines(
        path: &Path,
        contents: &str,
        valid_bytes: usize,
        force_rewrite: bool,
        lines: &[String],
        durability: DurabilityLevel,
    ) -> Result<(), LoomError> {
        let mut buffer = String::new();
        for line in lines {
            buffer.push_str(line);
            buffer.push('\n');
        }
        let needs_normalize = force_rewrite
            || valid_bytes != contents.len()
            || (!contents.is_empty() && !contents.ends_with('\n'));
        if needs_normalize {
            let mut normalized = String::from(&contents[..valid_bytes]);
            if !normalized.is_empty() && !normalized.ends_with('\n') {
                normalized.push('\n');
            }
            normalized.push_str(&buffer);
            return Self::atomic_write(path, normalized.as_bytes(), durability);
        }
        Self::write_append_buffer(path, &buffer, durability)
    }

    fn load_unlocked(&self, id: &str) -> Result<Session, LoomError> {
        let path = self.session_path(id);
        let (contents, _) = read_session_contents(id, &path)?;
        parse_committed_contents(id, &contents).map(|(session, _)| session)
    }

    pub(super) fn load_for_mutation(
        &self,
        id: &str,
    ) -> Result<(Session, String, usize, bool), LoomError> {
        let path = self.session_path(id);
        let (contents, recovered) = read_session_contents(id, &path)?;
        let (session, valid_bytes) = parse_committed_contents(id, &contents)?;
        Ok((session, contents, valid_bytes, recovered))
    }

    fn generate_entry_id(session: &Session, staged: &[SessionEntry]) -> EntryId {
        loop {
            let id = Uuid::new_v4().simple().to_string();
            if session.get(&id).is_none() && staged.iter().all(|entry| entry.id != id) {
                return id;
            }
        }
    }

    fn write_commit_unlocked(&self, args: WriteCommitArgs<'_>) -> Result<CommitReceipt, LoomError> {
        let WriteCommitArgs {
            id,
            path,
            session,
            contents,
            valid_bytes,
            force_rewrite,
            writer_epoch,
            branch_id,
            kinds,
            explicit_parent,
            durability,
        } = args;
        if !branch_id.is_empty() && branch_id.trim().is_empty() {
            return Err(LoomError::session("commit branch_id must not be blank"));
        }
        let effective_branch = if branch_id.is_empty() {
            if session.branch_id.is_empty() {
                DEFAULT_BRANCH_ID
            } else {
                session.branch_id.as_str()
            }
        } else {
            branch_id
        };
        let branch_head = if effective_branch == session.branch_id {
            session.leaf.clone()
        } else {
            session.branches.get(effective_branch).cloned().flatten()
        };
        let mut current_parent = match explicit_parent {
            Some(parent_id) => {
                if session.get(parent_id).is_none() {
                    return Err(LoomError::session(format!(
                        "unknown parent entry: {parent_id}"
                    )));
                }
                Some(parent_id.clone())
            }
            None => {
                if let Some(leaf) = branch_head.as_deref()
                    && session.get(leaf).is_none()
                {
                    return Err(LoomError::session(format!(
                        "leaf references unknown entry: {leaf}"
                    )));
                }
                branch_head.clone()
            }
        };

        let mut new_entries = Vec::with_capacity(kinds.len());
        for kind in kinds {
            let entry_id = Self::generate_entry_id(session, &new_entries);
            let entry = SessionEntry::new(entry_id, current_parent, kind);
            current_parent = Some(entry.id.clone());
            new_entries.push(entry);
        }

        let head = if new_entries.is_empty() {
            current_parent
        } else {
            new_entries.last().map(|entry| entry.id.clone())
        };
        let commit_seq = session.commit_seq.next();
        let _commit_span = tracing::info_span!(
            loom_core::observability::SPAN_SESSION_COMMIT,
            session_id = %id,
            branch_id = %effective_branch,
            commit_seq = commit_seq.as_u64(),
            entry_count = new_entries.len(),
        )
        .entered();
        let commit = CommitRecord::new(
            commit_seq,
            writer_epoch,
            effective_branch,
            head.clone(),
            &new_entries,
            durability,
        );

        let mut lines = Vec::with_capacity(new_entries.len() + 1);
        for entry in &new_entries {
            lines.push(entry.to_json_line());
        }
        lines.push(commit.to_json_line());

        Self::append_raw_lines(
            path,
            contents,
            valid_bytes,
            force_rewrite,
            &lines,
            durability,
        )?;
        let _ = id;
        Ok(CommitReceipt {
            commit_seq,
            writer_epoch,
            branch_id: effective_branch.to_string(),
            head,
            entries: new_entries,
        })
    }
}

struct WriteCommitArgs<'a> {
    id: &'a str,
    path: &'a Path,
    session: &'a Session,
    contents: &'a str,
    valid_bytes: usize,
    force_rewrite: bool,
    writer_epoch: u64,
    branch_id: &'a str,
    kinds: Vec<EntryKind>,
    explicit_parent: Option<&'a EntryId>,
    durability: DurabilityLevel,
}

fn sync_parent_dir(path: &Path) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let dir = File::open(parent)?;
    dir.sync_all()
}

/// Write `bytes` through `temp` and rename it into `path`, removing the temp
/// file on any failure so repeated errors do not leak partial files.
fn write_file_atomically(
    path: &Path,
    temp: &Path,
    bytes: &[u8],
    durability: DurabilityLevel,
    write: impl FnOnce(&Path, &[u8], DurabilityLevel) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Err(err) = write(temp, bytes, durability) {
        let _ = fs::remove_file(temp);
        return Err(err);
    }
    if let Err(err) = fs::rename(temp, path) {
        let _ = fs::remove_file(temp);
        return Err(err);
    }
    if durability == DurabilityLevel::PowerLoss {
        let _ = sync_parent_dir(path);
    }
    Ok(())
}

impl SessionStore for FileSessionStore {
    fn create(&self) -> Result<Session, LoomError> {
        fs::create_dir_all(&self.root).map_err(|err| {
            LoomError::session(format!(
                "failed to create session root {}: {err}",
                self.root.display()
            ))
        })?;
        loop {
            let id = Uuid::new_v4().simple().to_string();
            let path = self.session_path(&id);
            match OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(_) => return Ok(Session::empty(id)),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(LoomError::session(format!(
                        "failed to create session file {}: {err}",
                        path.display()
                    )));
                }
            }
        }
    }

    fn load(&self, id: &str) -> Result<Session, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        self.load_unlocked(id)
    }

    fn list(&self) -> Result<Vec<SessionSummary>, LoomError> {
        let read_dir = match fs::read_dir(&self.root) {
            Ok(read_dir) => read_dir,
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(LoomError::session(format!(
                    "failed to read session root {}: {err}",
                    self.root.display()
                )));
            }
        };
        let mut file_names: Vec<String> = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|err| {
                LoomError::session(format!(
                    "failed to list session root {}: {err}",
                    self.root.display()
                ))
            })?;
            let file_name = entry.file_name();
            let Some(file_name) = file_name.to_str() else {
                continue;
            };
            if let Some(id) = file_name.strip_suffix(".jsonl") {
                let is_file = entry.file_type().map(|ft| ft.is_file()).unwrap_or(true);
                if is_file && !id.is_empty() {
                    file_names.push(format!("{id}.jsonl"));
                }
            }
        }
        file_names.sort();
        let mut summaries = Vec::with_capacity(file_names.len());
        for file_name in file_names {
            let id = file_name
                .strip_suffix(".jsonl")
                .expect("filtered to .jsonl files");
            let Ok(session) = self.load(id) else {
                continue;
            };
            let message_count = session
                .entries
                .iter()
                .filter(|entry| matches!(entry.kind, EntryKind::Message { .. }))
                .count();
            let updated_at = fs::metadata(self.session_path(id))
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| {
                    modified
                        .duration_since(std::time::UNIX_EPOCH)
                        .ok()
                        .map(|duration| duration.as_millis() as u64)
                });
            summaries.push(SessionSummary {
                id: id.to_string(),
                leaf: session.leaf,
                entry_count: session.entries.len(),
                message_count,
                updated_at,
            });
        }
        Ok(summaries)
    }

    fn supports_writer_leases(&self) -> bool {
        true
    }

    fn acquire_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let session = self.load_unlocked(id)?;
        let epoch = acquire_writer_lease(&path, session.writer_epoch)?;
        Ok(WriterLease {
            session_id: id.to_string(),
            writer_epoch: epoch,
        })
    }

    fn takeover_writer(&self, id: &str) -> Result<WriterLease, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let session = self.load_unlocked(id)?;
        let epoch = takeover_writer_lease(&path, session.writer_epoch)?;
        Ok(WriterLease {
            session_id: id.to_string(),
            writer_epoch: epoch,
        })
    }

    fn release_writer(&self, lease: &WriterLease) -> Result<(), LoomError> {
        validate_session_id(&lease.session_id)?;
        let path = self.session_path(&lease.session_id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        release_writer_lease(&path, lease.writer_epoch)
    }

    fn current_writer_epoch(&self, id: &str) -> Result<u64, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let session = self.load_unlocked(id)?;
        Ok(current_epoch(&path, session.writer_epoch))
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
        if let Some(lease) = lease
            && lease.session_id != id
        {
            return Err(LoomError::writer_fenced(format!(
                "writer lease is for session `{}`, not `{id}`",
                lease.session_id
            )));
        }
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (base_epoch, _file_lock) =
            check_commit_authority(&path, 0, lease.map(|l| l.writer_epoch))?;
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        let writer_epoch = match lease {
            Some(_) => base_epoch,
            None => base_epoch.max(session.writer_epoch),
        };
        if let Some(expected) = expected_revision
            && session.commit_seq != expected
        {
            return Err(LoomError::stale_revision(format!(
                "expected revision {expected}, found {}",
                session.commit_seq
            )));
        }
        self.write_commit_unlocked(WriteCommitArgs {
            id,
            path: &path,
            session: &session,
            contents: &contents,
            valid_bytes,
            force_rewrite,
            writer_epoch,
            branch_id,
            kinds: entries,
            explicit_parent: parent_id,
            durability,
        })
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
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (base_epoch, _file_lock) = check_commit_authority(&path, 0, None)?;
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        let writer_epoch = base_epoch.max(session.writer_epoch);
        if let Some(leaf) = session.leaf.as_deref()
            && session.get(leaf).is_none()
        {
            return Err(LoomError::session(format!(
                "leaf references unknown entry: {leaf}"
            )));
        }
        let Some(kind) = decide(&session)? else {
            return Ok(None);
        };
        let branch = session.branch_id.clone();
        let mut receipt = self.write_commit_unlocked(WriteCommitArgs {
            id,
            path: &path,
            session: &session,
            contents: &contents,
            valid_bytes,
            force_rewrite,
            writer_epoch,
            branch_id: &branch,
            kinds: vec![kind],
            explicit_parent: None,
            durability: DurabilityLevel::Process,
        })?;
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
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (base_epoch, _file_lock) = check_commit_authority(&path, 0, None)?;
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        let writer_epoch = base_epoch.max(session.writer_epoch);
        if session.get(leaf).is_none() {
            return Err(LoomError::session(format!("unknown leaf entry: {leaf}")));
        }
        let branch = session.branch_id.clone();
        self.write_commit_unlocked(WriteCommitArgs {
            id,
            path: &path,
            session: &session,
            contents: &contents,
            valid_bytes,
            force_rewrite,
            writer_epoch,
            branch_id: &branch,
            kinds: Vec::new(),
            explicit_parent: Some(leaf),
            durability: DurabilityLevel::Process,
        })?;
        Ok(())
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (base_epoch, _file_lock) = check_commit_authority(&path, 0, None)?;
        let (mut session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        let writer_epoch = base_epoch.max(session.writer_epoch);
        if session.get(entry_id).is_none() {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        let branch = session.branch_id.clone();
        let receipt = self.write_commit_unlocked(WriteCommitArgs {
            id,
            path: &path,
            session: &session,
            contents: &contents,
            valid_bytes,
            force_rewrite,
            writer_epoch,
            branch_id: &branch,
            kinds: Vec::new(),
            explicit_parent: Some(entry_id),
            durability: DurabilityLevel::Process,
        })?;
        session.leaf = Some(entry_id.clone());
        session.commit_seq = receipt.commit_seq;
        session.writer_epoch = receipt.writer_epoch;
        session
            .branches
            .insert(branch.clone(), Some(entry_id.clone()));
        session.commits.push(CommitRecord::new(
            receipt.commit_seq,
            receipt.writer_epoch,
            branch,
            receipt.head,
            &[],
            DurabilityLevel::Process,
        ));
        Ok(session)
    }

    fn fork_and_append(
        &self,
        id: &str,
        entry_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (base_epoch, _file_lock) = check_commit_authority(&path, 0, None)?;
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        let writer_epoch = base_epoch.max(session.writer_epoch);
        if session.get(entry_id).is_none() {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        let branch = session.branch_id.clone();
        let mut receipt = self.write_commit_unlocked(WriteCommitArgs {
            id,
            path: &path,
            session: &session,
            contents: &contents,
            valid_bytes,
            force_rewrite,
            writer_epoch,
            branch_id: &branch,
            kinds: vec![kind],
            explicit_parent: Some(entry_id),
            durability: DurabilityLevel::Process,
        })?;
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
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (base_epoch, _file_lock) = check_commit_authority(&path, 0, None)?;
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        let writer_epoch = base_epoch.max(session.writer_epoch);
        if session.leaf.as_ref() != expected_leaf {
            return Err(LoomError::session("session branch changed concurrently"));
        }
        if session.get(entry_id).is_none() {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        let branch = session.branch_id.clone();
        let kinds = kind.into_iter().collect();
        let mut receipt = self.write_commit_unlocked(WriteCommitArgs {
            id,
            path: &path,
            session: &session,
            contents: &contents,
            valid_bytes,
            force_rewrite,
            writer_epoch,
            branch_id: &branch,
            kinds,
            explicit_parent: Some(entry_id),
            durability: DurabilityLevel::Process,
        })?;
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
        if let Some(lease) = lease
            && lease.session_id != id
        {
            return Err(LoomError::writer_fenced(format!(
                "writer lease is for session `{}`, not `{id}`",
                lease.session_id
            )));
        }
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (_, _file_lock) = check_commit_authority(&path, 0, lease.map(|l| l.writer_epoch))?;
        let (session, _, _, _) = self.load_for_mutation(id)?;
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
        if let Some(lease) = lease
            && lease.session_id != id
        {
            return Err(LoomError::writer_fenced(format!(
                "writer lease is for session `{}`, not `{id}`",
                lease.session_id
            )));
        }
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (base_epoch, _file_lock) =
            check_commit_authority(&path, 0, lease.map(|l| l.writer_epoch))?;
        let (mut session, _, _, _) = self.load_for_mutation(id)?;
        let writer_epoch = match lease {
            Some(_) => base_epoch,
            None => base_epoch.max(session.writer_epoch),
        };

        apply_erasure_in_memory(
            &mut session.entries,
            &mut session.commits,
            &validated.entry_ids,
            &validated.blob_ids,
        )?;

        let audit_id = Self::generate_entry_id(&session, &[]);
        let audit_entry = SessionEntry::new(
            audit_id,
            session.leaf.clone(),
            EntryKind::SecurityErasure {
                reason: validated.reason,
                erased_entry_ids: validated.entry_ids.clone(),
                erased_blob_ids: validated.blob_ids.clone(),
                erased_at_ms: validated.erased_at_ms,
            },
        );
        let commit_seq = session.commit_seq.next();
        let _commit_span = tracing::info_span!(
            loom_core::observability::SPAN_SESSION_COMMIT,
            session_id = %id,
            branch_id = %session.branch_id,
            commit_seq = commit_seq.as_u64(),
            entry_count = 1usize,
        )
        .entered();
        let commit = CommitRecord::new(
            commit_seq,
            writer_epoch,
            &session.branch_id,
            Some(audit_entry.id.clone()),
            std::slice::from_ref(&audit_entry),
            DurabilityLevel::PowerLoss,
        );
        session.entries.push(audit_entry.clone());
        session.commits.push(commit);

        let serialized = serialize_committed_session(&session.entries, &session.commits)?;
        Self::atomic_write(&path, serialized.as_bytes(), DurabilityLevel::PowerLoss)?;

        Ok(EntryErasureResult {
            audit_entry,
            erased_entry_ids: validated.entry_ids,
            erased_blob_ids: validated.blob_ids,
        })
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        match fs::remove_file(&path) {
            Ok(()) => {
                remove_lock_file_if_idle(&path);
                Ok(())
            }
            Err(err) if err.kind() == ErrorKind::NotFound => {
                Err(LoomError::session(format!("session not found: {id}")))
            }
            Err(err) => Err(LoomError::session(format!(
                "failed to delete session file {}: {err}",
                path.display()
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::lock::{lock_key, session_locks};
    use super::*;

    #[test]
    fn relative_lock_keys_do_not_depend_on_ambient_cwd() {
        let store = FileSessionStore::new("relative-root/sessions");
        let path = store.session_path("session-1");
        assert_eq!(
            path,
            PathBuf::from("relative-root/sessions/session-1.jsonl")
        );
        assert_eq!(lock_key(&path), path);
        assert_eq!(
            lock_key(Path::new("relative-root/sessions/./a/../session-1.jsonl")),
            path
        );
        assert_eq!(
            lock_key(Path::new("/tmp/../tmp/loom-root/./session-1.jsonl")),
            PathBuf::from("/tmp/loom-root/session-1.jsonl")
        );
    }

    #[test]
    fn session_lock_is_shared_across_store_instances_and_pruned() {
        let first = FileSessionStore::new("shared-relative-root");
        let second = FileSessionStore::new("shared-relative-root");
        let path = first.session_path("same-session");
        let left = session_lock(&path);
        let right = session_lock(&second.session_path("same-session"));
        assert!(Arc::ptr_eq(&left, &right));
        drop(left);
        drop(right);

        for index in 0..64 {
            let other = first.session_path(&format!("session-{index}"));
            let lock = session_lock(&other);
            drop(lock);
        }
        let lock = session_lock(&first.session_path("final"));
        let live = session_locks()
            .lock()
            .unwrap()
            .values()
            .filter(|entry| entry.strong_count() > 0)
            .count();
        assert_eq!(live, 1, "only the held lock should remain live");
        drop(lock);
        let lock = session_lock(&first.session_path("final-2"));
        let registry_len = session_locks().lock().unwrap().len();
        assert_eq!(
            registry_len, 1,
            "dead weak entries must be pruned on lookup"
        );
        drop(lock);
    }

    #[test]
    fn failed_atomic_write_removes_temp_file() {
        let dir = std::env::temp_dir().join(format!(
            "loom-session-atomic-write-test-{}-{}",
            std::process::id(),
            Uuid::new_v4().simple()
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("session.jsonl");
        let temp = dir.join("session.jsonl.tmp");
        let error = write_file_atomically(
            &path,
            &temp,
            b"data",
            DurabilityLevel::Process,
            |temp, bytes, _| {
                fs::write(temp, &bytes[..1])?;
                Err(std::io::Error::other("disk full"))
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("disk full"));
        assert!(!temp.exists(), "partial temp file must be removed");
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
