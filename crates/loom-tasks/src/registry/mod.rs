//! Session-scoped detached task registry with independent cancellation, five
//! clocks, bounded output buffers, exactly-once RAII finalization, authority
//! checks, optional lifecycle hooks, and optional notification delivery.

mod control;
mod entry;
mod spawn;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use loom_artifacts::BlobStore;
use loom_core::HookRegistry;

use crate::backend::{TaskBackend, TaskSpawner, TokioTaskSpawner};
use crate::notifications::{TaskNotifications, TaskWakeInput};
use crate::observers::{TaskObserverGuard, TaskObservers};
use crate::types::{TaskClocks, TaskControlAuthorizer, TaskLimits};

pub(crate) use self::entry::LiveTaskEntry;
use self::entry::{TaskRegistryInner, system_now_ms};

/// Upper bound on `wait_ms` accepted by [`TaskRegistry::read_output`] so
/// extreme caller values cannot overflow clock arithmetic.
pub const MAX_TASK_READ_WAIT_MS: u64 = 30_000;

/// Process-scoped registry managing detached background tasks across sessions.
#[derive(Clone)]
pub struct TaskRegistry {
    inner: Arc<TaskRegistryInner>,
}

impl TaskRegistry {
    pub fn new(backend: Arc<dyn TaskBackend>) -> Self {
        Self {
            inner: Arc::new(TaskRegistryInner {
                backend,
                spawner: Arc::new(TokioTaskSpawner::new()),
                clocks: TaskClocks::default(),
                limits: TaskLimits::default(),
                observers: TaskObservers::new(),
                notifications: None,
                blob_store: None,
                authorizer: Mutex::new(None),
                clock: Arc::new(system_now_ms),
                tasks: Mutex::new(HashMap::new()),
                pending_notifications: Mutex::new(HashMap::new()),
            }),
        }
    }

    pub fn with_spawner(mut self, spawner: Arc<dyn TaskSpawner>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.spawner = spawner;
        }
        self
    }

    pub fn with_clocks(mut self, clocks: TaskClocks) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.clocks = clocks;
        }
        self
    }

    pub fn with_limits(mut self, limits: TaskLimits) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.limits = limits;
        }
        self
    }

    pub fn with_hooks(self, hooks: HookRegistry) -> Self {
        self.inner.observers.set_hooks(hooks);
        self
    }

    /// Replace the hook registry notified on task lifecycle events.
    pub fn set_hooks(&self, hooks: HookRegistry) {
        self.inner.observers.set_hooks(hooks);
    }

    /// Append one hook notified on task lifecycle events.
    pub fn add_hook(&self, hook: Arc<dyn loom_core::Hook>) {
        self.inner.observers.add_hook(hook);
    }

    /// Register a lifecycle observer independent of [`Self::set_hooks`].
    pub fn register_observer(&self, hook: Arc<dyn loom_core::Hook>) -> TaskObserverGuard {
        self.inner.observers.register_observer(hook)
    }

    /// Remove a previously registered lifecycle observer by id.
    pub fn unregister_observer(&self, id: u64) {
        self.inner.observers.unregister_observer(id);
    }

    /// Number of currently registered lifecycle observers.
    pub fn observer_count(&self) -> usize {
        self.inner.observers.observer_count()
    }

    pub fn with_notifications(mut self, notifications: TaskNotifications) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.notifications = Some(notifications);
        }
        self
    }

    pub fn with_blob_store(mut self, blob_store: Arc<dyn BlobStore>) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.blob_store = Some(blob_store);
        }
        self
    }

    pub fn with_authorizer(self, authorizer: Arc<dyn TaskControlAuthorizer>) -> Self {
        self.set_authorizer(Some(authorizer));
        self
    }

    /// Replace or clear the post-spawn [`TaskControlAuthorizer`].
    pub fn set_authorizer(&self, authorizer: Option<Arc<dyn TaskControlAuthorizer>>) {
        *self
            .inner
            .authorizer
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = authorizer;
    }

    pub fn with_clock(mut self, clock: impl Fn() -> u64 + Send + Sync + 'static) -> Self {
        if let Some(inner) = Arc::get_mut(&mut self.inner) {
            inner.clock = Arc::new(clock);
        }
        self
    }

    pub fn clocks(&self) -> TaskClocks {
        self.inner.clocks
    }

    pub fn limits(&self) -> TaskLimits {
        self.inner.limits
    }

    pub fn notifications(&self) -> Option<&TaskNotifications> {
        self.inner.notifications.as_ref()
    }

    pub fn take_wake_inputs(&self, session_id: &str) -> Vec<TaskWakeInput> {
        self.inner
            .notifications
            .as_ref()
            .map(|n| n.take_wake_inputs(session_id))
            .unwrap_or_default()
    }

    pub fn pending_wake_count(&self, session_id: &str) -> usize {
        self.inner
            .notifications
            .as_ref()
            .map_or(0, |n| n.pending_wake_count(session_id))
    }
}
