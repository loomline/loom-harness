//! Durable `TaskNotification` persistence and session wake delivery.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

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

type WakerFn = Arc<dyn Fn() + Send + Sync>;

/// RAII handle that unregisters one per-session waker callback on drop.
///
/// Matches by monotonic registration id so dropping an older guard never
/// removes a newer registration for the same session.
pub struct TaskWakerGuard {
    inner: Weak<TaskNotificationsInner>,
    session_id: String,
    id: u64,
}

impl TaskWakerGuard {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn unregister(self) {
        drop(self);
    }
}

impl Drop for TaskWakerGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            let mut wakers = inner
                .session_wakers
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(entries) = wakers.get_mut(&self.session_id) {
                entries.retain(|(id, _)| *id != self.id);
                if entries.is_empty() {
                    wakers.remove(&self.session_id);
                }
            }
        }
    }
}

/// Shared handle that persists Schema v2 `EntryKind::TaskNotification` entries
/// to a [`SessionStore`] BEFORE queuing per-session wake inputs and invoking
/// matching waker callbacks without holding locks.
#[derive(Clone)]
pub struct TaskNotifications {
    inner: Arc<TaskNotificationsInner>,
}

struct TaskNotificationsInner {
    store: Mutex<Arc<dyn SessionStore>>,
    blob_store: Mutex<Option<Arc<dyn BlobStore>>>,
    owner_session_id: Mutex<Option<String>>,
    wake_queues: Mutex<HashMap<String, VecDeque<TaskWakeInput>>>,
    waker: Mutex<Option<WakerFn>>,
    session_wakers: Mutex<HashMap<String, Vec<(u64, WakerFn)>>>,
    next_waker_id: AtomicU64,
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
                session_wakers: Mutex::new(HashMap::new()),
                next_waker_id: AtomicU64::new(1),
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

    /// Register a waker callback routed strictly to `session_id`.
    ///
    /// Dropping the returned [`TaskWakerGuard`] removes only this registration.
    pub fn register_session_waker(
        &self,
        session_id: impl Into<String>,
        waker: Arc<dyn Fn() + Send + Sync>,
    ) -> TaskWakerGuard {
        let session_id = session_id.into();
        let id = self.inner.next_waker_id.fetch_add(1, Ordering::Relaxed);
        self.inner
            .session_wakers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(session_id.clone())
            .or_default()
            .push((id, waker));
        TaskWakerGuard {
            inner: Arc::downgrade(&self.inner),
            session_id,
            id,
        }
    }

    /// Persist a bounded `EntryKind::TaskNotification` entry to `session_id`
    /// (spilling oversized output to `blob_store` when configured), then queue
    /// a wake input and invoke matching waker(s) when a per-session waker is
    /// registered for `session_id` or `session_id` matches the default owner.
    ///
    /// Persistence strictly precedes wake queuing and callback invocation, and
    /// no internal mutexes are held while invoking waker callbacks.
    pub async fn deliver(
        &self,
        session_id: &str,
        task_id: &str,
        kind: &str,
        state: &TaskState,
        summary: Option<String>,
        raw_output: &str,
    ) -> Result<Option<ArtifactRef>, LoomError> {
        self.deliver_with_before_wake(session_id, task_id, kind, state, summary, raw_output, || {})
            .await
    }

    /// Same as [`Self::deliver`], invoking `before_wake` after wake queuing and
    /// waker snapshotting (with all mutexes released) and before invoking waker
    /// callbacks.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn deliver_with_before_wake(
        &self,
        session_id: &str,
        task_id: &str,
        kind: &str,
        state: &TaskState,
        summary: Option<String>,
        raw_output: &str,
        before_wake: impl FnOnce(),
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

        let owner_matches = {
            let owner = self
                .inner
                .owner_session_id
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            owner.is_none() || owner.as_deref() == Some(session_id)
        };
        let session_wakers: Vec<WakerFn> = self
            .inner
            .session_wakers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|entries| entries.iter().map(|(_, w)| Arc::clone(w)).collect())
            .unwrap_or_default();
        if !session_wakers.is_empty() || owner_matches {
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
            let default_waker = if owner_matches {
                self.inner
                    .waker
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone()
            } else {
                None
            };
            // All mutexes are released before releasing the in-flight marker
            // and calling back into host wakers.
            before_wake();
            for waker in session_wakers {
                waker();
            }
            if let Some(waker) = default_waker {
                waker();
            }
        } else {
            before_wake();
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
