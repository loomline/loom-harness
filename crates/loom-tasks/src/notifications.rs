//! Durable `TaskNotification` persistence and session wake delivery.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use loom_artifacts::BlobStore;
use loom_core::{AgentInput, ArtifactRef, LoomError};
use loom_session::{EntryKind, SessionStore, task_notification_message};

use crate::buffer::{DEFAULT_NOTIFICATION_MAX_CHARS, spill_notification_output};
use crate::types::TaskState;

/// Entry-backed wake input queued when a background task reaches a terminal
/// state for the session owned by this notification handle.
#[derive(Debug, Clone)]
pub struct TaskWakeInput {
    pub input: AgentInput,
    pub entry_backed: bool,
    pub reserved_slot: bool,
    pub queue_only: bool,
}

/// Shared handle that persists Schema v2 `EntryKind::TaskNotification` entries
/// to a [`SessionStore`] BEFORE queuing wake inputs and invoking an optional
/// waker callback without holding locks.
#[derive(Clone)]
pub struct TaskNotifications {
    inner: Arc<TaskNotificationsInner>,
}

struct TaskNotificationsInner {
    store: Mutex<Arc<dyn SessionStore>>,
    blob_store: Mutex<Option<Arc<dyn BlobStore>>>,
    owner_session_id: Mutex<Option<String>>,
    wake_queues: Mutex<HashMap<String, VecDeque<TaskWakeInput>>>,
    waker: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
    max_chars: usize,
}

impl TaskNotifications {
    pub fn new(store: Arc<dyn SessionStore>) -> Self {
        Self::with_max_chars(store, DEFAULT_NOTIFICATION_MAX_CHARS)
    }

    pub fn with_max_chars(store: Arc<dyn SessionStore>, max_chars: usize) -> Self {
        Self {
            inner: Arc::new(TaskNotificationsInner {
                store: Mutex::new(store),
                blob_store: Mutex::new(None),
                owner_session_id: Mutex::new(None),
                wake_queues: Mutex::new(HashMap::new()),
                waker: Mutex::new(None),
                max_chars,
            }),
        }
    }

    pub fn with_blob_store(self, blob_store: Arc<dyn BlobStore>) -> Self {
        *self
            .inner
            .blob_store
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(blob_store);
        self
    }

    pub fn set_blob_store(&self, blob_store: Option<Arc<dyn BlobStore>>) {
        *self
            .inner
            .blob_store
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = blob_store;
    }

    pub fn set_store(&self, store: Arc<dyn SessionStore>) {
        *self.inner.store.lock().unwrap_or_else(|e| e.into_inner()) = store;
    }

    pub fn set_owner(&self, session_id: impl Into<String>) {
        *self
            .inner
            .owner_session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(session_id.into());
    }

    pub fn set_waker(&self, waker: Option<Arc<dyn Fn() + Send + Sync>>) {
        *self.inner.waker.lock().unwrap_or_else(|e| e.into_inner()) = waker;
    }

    /// Persist a bounded `EntryKind::TaskNotification` entry to `session_id`
    /// (spilling oversized output to `blob_store` when configured), then queue
    /// a wake input and invoke the waker if `session_id` matches the owner.
    ///
    /// Persistence strictly precedes wake queuing and callback invocation.
    #[allow(clippy::too_many_arguments)]
    pub async fn deliver(
        &self,
        session_id: &str,
        task_id: &str,
        kind: &str,
        state: &TaskState,
        summary: Option<String>,
        raw_output: &str,
    ) -> Result<Option<ArtifactRef>, LoomError> {
        let blob_store = self
            .inner
            .blob_store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let (bounded_text, artifact_ref) =
            spill_notification_output(raw_output, self.inner.max_chars, blob_store.as_deref())
                .await;
        let status_label = state.status_label();
        let notification_kind = if kind.is_empty() {
            status_label.to_string()
        } else {
            format!("{kind}:{status_label}")
        };
        let store = self
            .inner
            .store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        store.append(
            session_id,
            EntryKind::TaskNotification {
                task_id: task_id.to_string(),
                kind: notification_kind.clone(),
                text: bounded_text.clone(),
                summary,
                artifact_ref: artifact_ref.clone(),
            },
        )?;

        let should_queue = {
            let owner = self
                .inner
                .owner_session_id
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            owner.is_none() || owner.as_deref() == Some(session_id)
        };
        if should_queue {
            let framed = task_notification_message(&notification_kind, task_id, &bounded_text);
            let wake_input = TaskWakeInput {
                input: AgentInput::text(framed),
                entry_backed: true,
                reserved_slot: true,
                queue_only: false,
            };
            self.inner
                .wake_queues
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .entry(session_id.to_string())
                .or_default()
                .push_back(wake_input);
            let waker = self
                .inner
                .waker
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            if let Some(waker) = waker {
                waker();
            }
        }
        Ok(artifact_ref)
    }

    pub fn take_wake_inputs(&self, session_id: &str) -> Vec<TaskWakeInput> {
        let mut queues = self
            .inner
            .wake_queues
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        queues
            .remove(session_id)
            .map(|queue| queue.into_iter().collect())
            .unwrap_or_default()
    }

    pub fn clear_wake_inputs(&self, session_id: &str) {
        self.inner
            .wake_queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id);
    }

    pub fn pending_wake_count(&self, session_id: &str) -> usize {
        self.inner
            .wake_queues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map_or(0, VecDeque::len)
    }
}
