use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use loom_core::LoomError;
use loom_session::entry::{EntryId, EntryKind, SessionEntry};
use loom_session::session::Session;
use loom_session::store::{SessionStore, SessionSummary, validate_session_id};

#[derive(Default)]
struct StoredSession {
    entries: Vec<SessionEntry>,
    leaf: Option<EntryId>,
    updated_at: u64,
    next_entry: u64,
}

impl StoredSession {
    fn snapshot(&self, id: &str) -> Session {
        Session {
            id: id.to_string(),
            entries: self.entries.clone(),
            leaf: self.leaf.clone(),
        }
    }

    fn generate_entry_id(&mut self) -> EntryId {
        loop {
            self.next_entry += 1;
            let id = format!("entry-{}", self.next_entry);
            if self.entries.iter().all(|entry| entry.id != id) {
                return id;
            }
        }
    }

    fn append(&mut self, parent_id: Option<EntryId>, kind: EntryKind) -> SessionEntry {
        let id = self.generate_entry_id();
        let entry = SessionEntry::new(id.clone(), parent_id, kind);
        self.entries.push(entry.clone());
        self.leaf = Some(id);
        self.updated_at = now_millis();
        entry
    }
}

#[derive(Default)]
struct State {
    sessions: BTreeMap<String, StoredSession>,
    next_session: u64,
}

/// In-memory [`SessionStore`] with deterministic ids (`session-1`, `session-2`,
/// per-session `entry-1`, `entry-2`, ...) and the same branch, fork, and error
/// semantics as `FileSessionStore`.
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

    fn append_locked(
        state: &mut State,
        id: &str,
        parent_id: Option<EntryId>,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        let session = Self::session_mut(state, id)?;
        Ok(session.append(parent_id, kind))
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
        Ok(Session {
            id,
            entries: Vec::new(),
            leaf: None,
        })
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

    fn append(&self, id: &str, kind: EntryKind) -> Result<SessionEntry, LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let parent_id = {
            let session = Self::session_mut(&mut state, id)?;
            if let Some(leaf) = session.leaf.as_deref()
                && session.entries.iter().all(|entry| entry.id != leaf)
            {
                return Err(LoomError::session(format!(
                    "leaf references unknown entry: {leaf}"
                )));
            }
            session.leaf.clone()
        };
        Self::append_locked(&mut state, id, parent_id, kind)
    }

    fn append_transaction(
        &self,
        id: &str,
        decide: &mut dyn FnMut(&Session) -> Result<Option<EntryKind>, LoomError>,
    ) -> Result<Option<SessionEntry>, LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let snapshot = {
            let session = Self::session_mut(&mut state, id)?;
            if let Some(leaf) = session.leaf.as_deref()
                && session.entries.iter().all(|entry| entry.id != leaf)
            {
                return Err(LoomError::session(format!(
                    "leaf references unknown entry: {leaf}"
                )));
            }
            session.snapshot(id)
        };
        let Some(kind) = decide(&snapshot)? else {
            return Ok(None);
        };
        let parent_id = snapshot.leaf;
        Self::append_locked(&mut state, id, parent_id, kind).map(Some)
    }

    fn append_from(
        &self,
        id: &str,
        parent_id: &EntryId,
        kind: EntryKind,
    ) -> Result<SessionEntry, LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        {
            let session = Self::session_mut(&mut state, id)?;
            if session.entries.iter().all(|entry| &entry.id != parent_id) {
                return Err(LoomError::session(format!(
                    "unknown parent entry: {parent_id}"
                )));
            }
        }
        Self::append_locked(&mut state, id, Some(parent_id.clone()), kind)
    }

    fn set_leaf(&self, id: &str, leaf: &EntryId) -> Result<(), LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        if session.entries.iter().all(|entry| &entry.id != leaf) {
            return Err(LoomError::session(format!("unknown leaf entry: {leaf}")));
        }
        session.leaf = Some(leaf.clone());
        session.updated_at = now_millis();
        Ok(())
    }

    fn fork(&self, id: &str, entry_id: &EntryId) -> Result<Session, LoomError> {
        validate_session_id(id)?;
        let mut state = self.lock();
        let session = Self::session_mut(&mut state, id)?;
        if session.entries.iter().all(|entry| &entry.id != entry_id) {
            return Err(LoomError::session(format!(
                "unknown fork entry: {entry_id}"
            )));
        }
        session.leaf = Some(entry_id.clone());
        session.updated_at = now_millis();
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
        {
            let session = Self::session_mut(&mut state, id)?;
            if session.entries.iter().all(|entry| &entry.id != entry_id) {
                return Err(LoomError::session(format!(
                    "unknown fork entry: {entry_id}"
                )));
            }
        }
        Self::append_locked(&mut state, id, Some(entry_id.clone()), kind)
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
        {
            let session = Self::session_mut(&mut state, id)?;
            if session.leaf.as_ref() != expected_leaf {
                return Err(LoomError::session("session branch changed concurrently"));
            }
            if session.entries.iter().all(|entry| &entry.id != entry_id) {
                return Err(LoomError::session(format!(
                    "unknown fork entry: {entry_id}"
                )));
            }
        }
        match kind {
            Some(kind) => {
                Self::append_locked(&mut state, id, Some(entry_id.clone()), kind).map(Some)
            }
            None => {
                let session = Self::session_mut(&mut state, id)?;
                session.leaf = Some(entry_id.clone());
                session.updated_at = now_millis();
                Ok(None)
            }
        }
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
