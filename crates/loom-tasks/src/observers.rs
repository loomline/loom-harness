//! Lifecycle hook and observer dispatch for [`crate::TaskRegistry`].
//!
//! Observers are stored separately from host-supplied [`HookRegistry`] so
//! calling `TaskRegistry::set_hooks` never removes runtime-owned bridge hooks.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};

use futures::FutureExt;
use loom_core::{Hook, HookEvent, HookRegistry};

type ObserverEntry = (u64, Arc<dyn Hook>);

struct TaskObserversInner {
    hooks: Mutex<Option<HookRegistry>>,
    observers: Mutex<Vec<ObserverEntry>>,
    next_id: AtomicU64,
}

/// RAII handle that unregisters a task lifecycle observer when dropped.
pub struct TaskObserverGuard {
    inner: Weak<TaskObserversInner>,
    id: u64,
}

impl TaskObserverGuard {
    pub fn id(&self) -> u64 {
        self.id
    }

    pub fn unregister(self) {
        drop(self);
    }
}

impl Drop for TaskObserverGuard {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.upgrade() {
            inner
                .observers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(id, _)| *id != self.id);
        }
    }
}

#[derive(Clone)]
pub(crate) struct TaskObservers {
    inner: Arc<TaskObserversInner>,
}

impl Default for TaskObservers {
    fn default() -> Self {
        Self::new()
    }
}

impl TaskObservers {
    pub(crate) fn new() -> Self {
        Self {
            inner: Arc::new(TaskObserversInner {
                hooks: Mutex::new(None),
                observers: Mutex::new(Vec::new()),
                next_id: AtomicU64::new(1),
            }),
        }
    }

    pub(crate) fn set_hooks(&self, hooks: HookRegistry) {
        *self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner()) = Some(hooks);
    }

    pub(crate) fn add_hook(&self, hook: Arc<dyn Hook>) {
        let mut slot = self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner());
        slot.get_or_insert_with(HookRegistry::new).add(hook);
    }

    pub(crate) fn register_observer(&self, hook: Arc<dyn Hook>) -> TaskObserverGuard {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        self.inner
            .observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((id, hook));
        TaskObserverGuard {
            inner: Arc::downgrade(&self.inner),
            id,
        }
    }

    pub(crate) fn unregister_observer(&self, id: u64) {
        self.inner
            .observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(existing, _)| *existing != id);
    }

    pub(crate) fn observer_count(&self) -> usize {
        self.inner
            .observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    pub(crate) fn has_listeners(&self) -> bool {
        self.inner
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
            || !self
                .inner
                .observers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_empty()
    }

    pub(crate) async fn emit_async(&self, event: HookEvent) {
        let hooks = self
            .inner
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let observers: Vec<Arc<dyn Hook>> = self
            .inner
            .observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, hook)| Arc::clone(hook))
            .collect();
        dispatch_event(hooks.as_ref(), &observers, event).await;
    }

    pub(crate) fn emit_best_effort(&self, event: HookEvent) {
        let hooks = self
            .inner
            .hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let observers: Vec<Arc<dyn Hook>> = self
            .inner
            .observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(_, hook)| Arc::clone(hook))
            .collect();
        if hooks.is_none() && observers.is_empty() {
            return;
        }
        let _ = std::panic::catch_unwind(AssertUnwindSafe(|| {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                handle.spawn(async move {
                    dispatch_event(hooks.as_ref(), &observers, event).await;
                });
            }
        }));
    }
}

async fn dispatch_event(
    hooks: Option<&HookRegistry>,
    observers: &[Arc<dyn Hook>],
    event: HookEvent,
) {
    let ctx = loom_core::ReadonlyContext::default();
    if let Some(hooks) = hooks {
        let _ = AssertUnwindSafe(hooks.emit(&ctx, &event))
            .catch_unwind()
            .await;
    }
    for observer in observers {
        let _ = AssertUnwindSafe(observer.on_event(&ctx, &event))
            .catch_unwind()
            .await;
    }
}
