use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use loom_core::LoomError;
use uuid::Uuid;

use crate::entry::{EntryId, EntryKind, LeafRecord, ParsedLine, SessionEntry, parse_entry_line_at};
use crate::session::Session;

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
    /// Delete a session and its history. Stores that cannot delete sessions
    /// inherit this default error so existing mocks keep compiling.
    fn delete(&self, _id: &str) -> Result<(), LoomError> {
        Err(LoomError::session("session deletion is not supported"))
    }
}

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

    fn parse_contents(id: &str, contents: &str) -> Result<(Session, usize), LoomError> {
        let mut entries: Vec<SessionEntry> = Vec::new();
        let mut leaf: Option<EntryId> = None;
        let mut valid_bytes = 0usize;
        let mut line_number = 0usize;
        let mut rest = contents;
        while !rest.is_empty() {
            line_number += 1;
            let (line, consumed) = match rest.find('\n') {
                Some(pos) => (&rest[..pos], pos + 1),
                None => (rest, rest.len()),
            };
            let unterminated = !rest.ends_with('\n');
            match parse_entry_line_at(line, line_number) {
                Ok(ParsedLine::Entry(entry)) => entries.push(entry),
                Ok(ParsedLine::Leaf(record)) => {
                    if !entries.iter().any(|entry| entry.id == record.leaf_id) {
                        return Err(LoomError::session(format!(
                            "invalid session record at line {line_number}: leaf references unknown entry {}",
                            record.leaf_id
                        )));
                    }
                    leaf = Some(record.leaf_id);
                }
                Err(error) => {
                    // Recover only an interrupted final write: the last line
                    // has no newline terminator and is syntactically incomplete
                    // JSON. Complete corrupt lines (even at EOF) stay errors.
                    let truncated_tail =
                        unterminated && consumed == rest.len() && json_is_incomplete(line);
                    if !truncated_tail {
                        return Err(error);
                    }
                    break;
                }
            }
            valid_bytes += consumed;
            rest = &rest[consumed..];
        }
        Ok((
            Session {
                id: id.to_string(),
                entries,
                leaf,
            },
            valid_bytes,
        ))
    }

    fn load_from_contents(id: &str, contents: &str) -> Result<Session, LoomError> {
        Self::parse_contents(id, contents).map(|(session, _)| session)
    }

    fn write_append_buffer(path: &Path, buffer: &str) -> Result<(), LoomError> {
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
        })
    }

    fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), LoomError> {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("session");
        let temp = parent.join(format!("{name}.tmp-{}", Uuid::new_v4().simple()));
        write_file_atomically(path, &temp, bytes, |temp, bytes| fs::write(temp, bytes)).map_err(
            |err| {
                LoomError::session(format!(
                    "failed to replace session file {}: {err}",
                    path.display()
                ))
            },
        )
    }

    fn append_raw_lines(
        path: &Path,
        contents: &str,
        valid_bytes: usize,
        force_rewrite: bool,
        lines: &[String],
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
            return Self::atomic_write(path, normalized.as_bytes());
        }
        Self::write_append_buffer(path, &buffer)
    }

    fn session_locks() -> &'static Mutex<HashMap<PathBuf, Weak<Mutex<()>>>> {
        static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>> = OnceLock::new();
        LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
    }

    /// Lock registry shared across store instances pointing at the same path.
    /// Keys are derived only from explicit paths (never the ambient process
    /// cwd) and dead weak entries are pruned on every lookup so long-lived
    /// hosts touching many session directories do not grow the map without
    /// bound.
    fn session_lock(&self, path: &Path) -> Arc<Mutex<()>> {
        let key = lock_key(path);
        let mut locks = Self::session_locks()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
            return lock;
        }
        let lock = Arc::new(Mutex::new(()));
        locks.insert(key, Arc::downgrade(&lock));
        lock
    }

    fn read_contents(&self, id: &str) -> Result<(String, bool), LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == ErrorKind::NotFound => {
                return Err(LoomError::session(format!("session not found: {id}")));
            }
            Err(err) => {
                return Err(LoomError::session(format!(
                    "failed to read session file {}: {err}",
                    path.display()
                )));
            }
        };
        match String::from_utf8(bytes) {
            Ok(contents) => Ok((contents, false)),
            Err(err) => {
                // An interrupted append can truncate the final line in the
                // middle of a multi-byte UTF-8 sequence. Invalid bytes limited
                // to the unterminated last line are recoverable; anything else
                // (including invalid bytes in newline-terminated lines) is not.
                let valid_up_to = err.utf8_error().valid_up_to();
                let bytes = err.into_bytes();
                let tail = &bytes[valid_up_to..];
                if tail.is_empty() || tail.contains(&b'\n') {
                    return Err(LoomError::session(format!(
                        "failed to read session file {}: stream did not contain valid UTF-8",
                        path.display()
                    )));
                }
                let valid_prefix = &bytes[..valid_up_to];
                let line_start = valid_prefix
                    .iter()
                    .rposition(|&byte| byte == b'\n')
                    .map(|index| index + 1)
                    .unwrap_or(0);
                let contents = std::str::from_utf8(&bytes[..line_start]).map_err(|err| {
                    LoomError::session(format!(
                        "failed to read session file {}: {err}",
                        path.display()
                    ))
                })?;
                Ok((contents.to_string(), true))
            }
        }
    }

    fn load_unlocked(&self, id: &str) -> Result<Session, LoomError> {
        let (contents, _) = self.read_contents(id)?;
        Self::load_from_contents(id, &contents)
    }

    fn load_for_mutation(&self, id: &str) -> Result<(Session, String, usize, bool), LoomError> {
        let (contents, recovered) = self.read_contents(id)?;
        let (session, valid_bytes) = Self::parse_contents(id, &contents)?;
        Ok((session, contents, valid_bytes, recovered))
    }

    fn generate_entry_id(session: &Session) -> EntryId {
        loop {
            let id = Uuid::new_v4().simple().to_string();
            if session.get(&id).is_none() {
                return id;
            }
        }
    }

    fn append_entry_lines(
        &self,
        id: &str,
        contents: &str,
        valid_bytes: usize,
        force_rewrite: bool,
        entry: SessionEntry,
    ) -> Result<SessionEntry, LoomError> {
        let leaf = LeafRecord::new(entry.id.clone());
        let path = self.session_path(id);
        Self::append_raw_lines(
            &path,
            contents,
            valid_bytes,
            force_rewrite,
            &[entry.to_json_line(), leaf.to_json_line()],
        )?;
        Ok(entry)
    }
}

/// Lock key for an explicit session path without consulting the ambient
/// process cwd. Relative paths stay relative after lexical normalization;
/// absolute paths canonicalize when possible so symlinked directories share a
/// lock, falling back to the lexically normalized path when the file does not
/// exist yet.
fn lock_key(path: &Path) -> PathBuf {
    let normalized = normalize_lock_path(path);
    if normalized.is_absolute() {
        fs::canonicalize(&normalized).unwrap_or(normalized)
    } else {
        normalized
    }
}

fn normalize_lock_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    let absolute = path.is_absolute();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if matches!(
                    normalized.components().next_back(),
                    Some(Component::Normal(_))
                ) {
                    normalized.pop();
                } else if !absolute {
                    normalized.push(component.as_os_str());
                }
            }
            Component::RootDir | Component::Prefix(_) | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    if normalized.as_os_str().is_empty() && !absolute {
        PathBuf::from(".")
    } else {
        normalized
    }
}

/// Write `bytes` through `temp` and rename it into `path`, removing the temp
/// file on any failure so repeated errors do not leak partial files.
fn write_file_atomically(
    path: &Path,
    temp: &Path,
    bytes: &[u8],
    write: impl FnOnce(&Path, &[u8]) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if let Err(err) = write(temp, bytes) {
        let _ = fs::remove_file(temp);
        return Err(err);
    }
    if let Err(err) = fs::rename(temp, path) {
        let _ = fs::remove_file(temp);
        return Err(err);
    }
    Ok(())
}

/// True when `line` is not valid JSON because it ended before the document
/// was complete, which is what an interrupted append leaves behind.
fn json_is_incomplete(line: &str) -> bool {
    match serde_json::from_str::<serde_json::Value>(line.trim()) {
        Err(error) => error.is_eof(),
        Ok(_) => false,
    }
}

pub fn validate_session_id(id: &str) -> Result<(), LoomError> {
    if id.is_empty() || id == "." || id == ".." || id.contains('/') || id.contains('\\') {
        return Err(LoomError::session(format!("invalid session id: {id}")));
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
                Ok(_) => {
                    return Ok(Session {
                        id,
                        entries: Vec::new(),
                        leaf: None,
                    });
                }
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
        let lock = self.session_lock(&path);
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
                // A single unreadable/corrupt session must not hide the other
                // healthy sessions in the store.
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

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = self.session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        if let Some(leaf) = session.leaf.as_deref()
            && session.get(leaf).is_none()
        {
            return Err(LoomError::session(format!(
                "leaf references unknown entry: {leaf}"
            )));
        }
        let parent_id = session.leaf.clone();
        let entry_id = Self::generate_entry_id(&session);
        let entry = SessionEntry::new(entry_id, parent_id, kind);
        self.append_entry_lines(id, &contents, valid_bytes, force_rewrite, entry)
    }

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = self.session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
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
        let parent_id = session.leaf.clone();
        let entry_id = Self::generate_entry_id(&session);
        let entry = SessionEntry::new(entry_id, parent_id, kind);
        self.append_entry_lines(id, &contents, valid_bytes, force_rewrite, entry)
            .map(Some)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = self.session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        if session.get(parent_id).is_none() {
            return Err(LoomError::session(format!(
                "unknown parent entry: {parent_id}"
            )));
        }
        let entry_id = Self::generate_entry_id(&session);
        let entry = SessionEntry::new(entry_id, Some(parent_id.clone()), kind);
        self.append_entry_lines(id, &contents, valid_bytes, force_rewrite, entry)
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = self.session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        if session.get(leaf).is_none() {
            return Err(LoomError::session(format!("unknown leaf entry: {leaf}")));
        }
        let record = LeafRecord::new(leaf.clone());
        Self::append_raw_lines(
            &path,
            &contents,
            valid_bytes,
            force_rewrite,
            &[record.to_json_line()],
        )
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = self.session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (mut session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        if session.get(entry_id).is_none() {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        let record = LeafRecord::new(entry_id.clone());
        Self::append_raw_lines(
            &path,
            &contents,
            valid_bytes,
            force_rewrite,
            &[record.to_json_line()],
        )?;
        session.leaf = Some(entry_id.clone());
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
        let lock = self.session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        if session.get(entry_id).is_none() {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        let new_id = Self::generate_entry_id(&session);
        let entry = SessionEntry::new(new_id, Some(entry_id.clone()), kind);
        self.append_entry_lines(id, &contents, valid_bytes, force_rewrite, entry)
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
        let lock = self.session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        let (session, contents, valid_bytes, force_rewrite) = self.load_for_mutation(id)?;
        if session.leaf.as_ref() != expected_leaf {
            return Err(LoomError::session("session branch changed concurrently"));
        }
        if session.get(entry_id).is_none() {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        let Some(kind) = kind else {
            let record = LeafRecord::new(entry_id.clone());
            Self::append_raw_lines(
                &path,
                &contents,
                valid_bytes,
                force_rewrite,
                &[record.to_json_line()],
            )?;
            return Ok(None);
        };
        let new_id = Self::generate_entry_id(&session);
        let entry = SessionEntry::new(new_id, Some(entry_id.clone()), kind);
        let entry = self.append_entry_lines(id, &contents, valid_bytes, force_rewrite, entry)?;
        Ok(Some(entry))
    }

    fn delete(&self, id: &str) -> Result<(), LoomError> {
        validate_session_id(id)?;
        let path = self.session_path(id);
        let lock = self.session_lock(&path);
        let _guard = lock.lock().unwrap_or_else(|err| err.into_inner());
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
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
        let left = first.session_lock(&path);
        let right = second.session_lock(&path);
        assert!(Arc::ptr_eq(&left, &right));
        drop(left);
        drop(right);

        for index in 0..64 {
            let other = first.session_path(&format!("session-{index}"));
            let lock = first.session_lock(&other);
            drop(lock);
        }
        let lock = first.session_lock(&first.session_path("final"));
        let live = FileSessionStore::session_locks()
            .lock()
            .unwrap()
            .values()
            .filter(|entry| entry.strong_count() > 0)
            .count();
        assert_eq!(live, 1, "only the held lock should remain live");
        drop(lock);
        let lock = first.session_lock(&first.session_path("final-2"));
        let registry_len = FileSessionStore::session_locks().lock().unwrap().len();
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
        let error = write_file_atomically(&path, &temp, b"data", |temp, bytes| {
            fs::write(temp, &bytes[..1])?;
            Err(std::io::Error::other("disk full"))
        })
        .unwrap_err();
        assert!(error.to_string().contains("disk full"));
        assert!(!temp.exists(), "partial temp file must be removed");
        assert!(!path.exists());
        let _ = fs::remove_dir_all(&dir);
    }
}
