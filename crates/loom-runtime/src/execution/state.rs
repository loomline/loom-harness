//! Optional host-injected durable state backend and layered runtime state
//! snapshot combining `Session`, `App`/`User`, and memory-only `Invocation`
//! state.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, RwLock};

use loom_core::{
    CommitSeq, LoomError, StateAccessor, StateDelta, StateKey, StateOperation, StateScope,
};
use serde_json::Value;

/// Optional host-injected backend for durable `StateScope::App` and
/// `StateScope::User` state.
///
/// Disabled (`None`) by default; App/User writes fail closed unless the host
/// supplies an implementation.
pub trait HostStateBackend: Send + Sync {
    fn get(&self, key: &StateKey) -> Result<Option<Value>, LoomError>;

    fn revision(&self, scope: StateScope) -> Result<CommitSeq, LoomError>;

    /// Optimistically apply `deltas` to `scope` only when its current revision
    /// equals `expected_revision`. Returns the resulting monotonic revision.
    fn commit_deltas(
        &self,
        scope: StateScope,
        expected_revision: CommitSeq,
        deltas: &[StateDelta],
    ) -> Result<CommitSeq, LoomError>;
}

/// Memory-only state map for a single invocation. Never persisted to JSONL and
/// cleared unconditionally on invocation teardown.
#[derive(Debug, Clone, Default)]
pub struct InvocationStateStore {
    values: Arc<Mutex<BTreeMap<StateKey, Value>>>,
}

impl InvocationStateStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn get(&self, key: &StateKey) -> Option<Value> {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .cloned()
    }

    pub fn apply_deltas(&self, deltas: &[StateDelta]) -> Result<(), LoomError> {
        let mut guard = self.values.lock().unwrap_or_else(|e| e.into_inner());
        for delta in deltas {
            apply_state_operation(&mut guard, &delta.key, &delta.operation)?;
        }
        Ok(())
    }

    pub fn snapshot(&self) -> BTreeMap<StateKey, Value> {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn clear(&self) {
        self.values
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}

/// Layered [`StateAccessor`] exposing replayed branch `Session` state,
/// optional `HostStateBackend` (`App`/`User`), and in-memory `Invocation` state.
///
/// Batch effects update the cached `Session` and `Invocation` views only after
/// commit succeeds, so parallel siblings inside the same batch never observe
/// each other's uncommitted writes.
#[derive(Clone)]
pub struct RuntimeStateAccessor {
    session: Arc<RwLock<(BTreeMap<StateKey, Value>, CommitSeq)>>,
    host_backend: Option<Arc<dyn HostStateBackend>>,
    invocation: InvocationStateStore,
}

impl RuntimeStateAccessor {
    pub fn new(
        session_state: BTreeMap<StateKey, Value>,
        session_revision: CommitSeq,
        host_backend: Option<Arc<dyn HostStateBackend>>,
        invocation: InvocationStateStore,
    ) -> Self {
        Self {
            session: Arc::new(RwLock::new((session_state, session_revision))),
            host_backend,
            invocation,
        }
    }

    pub fn session_revision(&self) -> CommitSeq {
        self.session.read().unwrap_or_else(|e| e.into_inner()).1
    }

    pub fn host_backend(&self) -> Option<&Arc<dyn HostStateBackend>> {
        self.host_backend.as_ref()
    }

    pub fn invocation_store(&self) -> &InvocationStateStore {
        &self.invocation
    }

    pub fn clear_invocation_state(&self) {
        self.invocation.clear();
    }

    pub(crate) fn apply_committed_session_deltas(
        &self,
        deltas: &[StateDelta],
        resulting_revision: CommitSeq,
    ) -> Result<(), LoomError> {
        let mut guard = self.session.write().unwrap_or_else(|e| e.into_inner());
        for delta in deltas {
            apply_state_operation(&mut guard.0, &delta.key, &delta.operation)?;
        }
        if resulting_revision > guard.1 {
            guard.1 = resulting_revision;
        }
        Ok(())
    }

    pub(crate) fn apply_invocation_deltas(&self, deltas: &[StateDelta]) -> Result<(), LoomError> {
        self.invocation.apply_deltas(deltas)
    }
}

impl StateAccessor for RuntimeStateAccessor {
    fn get(&self, key: &StateKey) -> Option<Value> {
        match key.scope {
            StateScope::Session => self
                .session
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .0
                .get(key)
                .cloned(),
            StateScope::Invocation => self.invocation.get(key),
            StateScope::Operation => None,
            StateScope::App | StateScope::User => {
                let backend = self.host_backend.as_ref()?;
                match backend.get(key) {
                    Ok(value) => value,
                    Err(error) => {
                        tracing::warn!(%key, %error, "host state backend get failed");
                        None
                    }
                }
            }
        }
    }

    fn revision(&self, scope: StateScope) -> CommitSeq {
        match scope {
            StateScope::Session => self.session_revision(),
            StateScope::Invocation | StateScope::Operation => CommitSeq::ZERO,
            StateScope::App | StateScope::User => {
                let Some(backend) = self.host_backend.as_ref() else {
                    return CommitSeq::ZERO;
                };
                match backend.revision(scope) {
                    Ok(rev) => rev,
                    Err(error) => {
                        tracing::warn!(?scope, %error, "host state backend revision failed");
                        CommitSeq::ZERO
                    }
                }
            }
        }
    }
}

pub(crate) fn apply_state_operation(
    map: &mut BTreeMap<StateKey, Value>,
    key: &StateKey,
    op: &StateOperation,
) -> Result<(), LoomError> {
    match op {
        StateOperation::Set(value) => {
            map.insert(key.clone(), value.clone());
        }
        StateOperation::Delete => {
            map.remove(key);
        }
        StateOperation::Append(items) => match map.get_mut(key) {
            Some(Value::Array(existing)) => existing.extend(items.iter().cloned()),
            Some(_) => {
                return Err(LoomError::state_conflict(format!(
                    "cannot append to non-array state key `{key}`"
                )));
            }
            None => {
                map.insert(key.clone(), Value::Array(items.clone()));
            }
        },
        StateOperation::CounterAdd(delta) => match map.get(key) {
            Some(Value::Number(num)) => {
                let current = num.as_i64().ok_or_else(|| {
                    LoomError::state_conflict(format!(
                        "cannot add counter to non-i64 state key `{key}`"
                    ))
                })?;
                let next = current.checked_add(*delta).ok_or_else(|| {
                    LoomError::state_conflict(format!("counter overflow on state key `{key}`"))
                })?;
                map.insert(key.clone(), Value::from(next));
            }
            Some(_) => {
                return Err(LoomError::state_conflict(format!(
                    "cannot add counter to non-numeric state key `{key}`"
                )));
            }
            None => {
                map.insert(key.clone(), Value::from(*delta));
            }
        },
    }
    Ok(())
}
