//! Tracks live background subagent runs for saturated settled-idle decisions.

use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use super::SubagentHost;

#[derive(Clone, Default)]
pub(crate) struct BackgroundTracker {
    inner: Arc<TrackerInner>,
}

#[derive(Default)]
struct TrackerInner {
    active: AtomicUsize,
    ids: StdMutex<HashSet<String>>,
    /// Children ever admitted as background runs whose task wakers remain
    /// active; distinguishes pruned background children (eligible for
    /// cold-resume on task completion) from foreground-only child runs.
    wake_eligible: StdMutex<HashSet<String>>,
}

impl BackgroundTracker {
    pub(super) fn track(&self, child_session_id: &str) {
        let mut ids = self
            .inner
            .ids
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if ids.insert(child_session_id.to_string()) {
            self.inner.active.fetch_add(1, Ordering::SeqCst);
        }
        drop(ids);
        self.inner
            .wake_eligible
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .insert(child_session_id.to_string());
    }

    pub(super) fn untrack(&self, child_session_id: &str) {
        let mut ids = self
            .inner
            .ids
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if ids.remove(child_session_id) {
            let _ = self
                .inner
                .active
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                    Some(current.saturating_sub(1))
                });
        }
    }

    pub(super) fn is_wake_eligible(&self, child_session_id: &str) -> bool {
        self.inner
            .wake_eligible
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .contains(child_session_id)
    }

    pub(super) fn clear_wake_eligible(&self, child_session_id: &str) {
        self.inner
            .wake_eligible
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(child_session_id);
    }

    pub(super) fn active_count(&self) -> usize {
        self.inner.active.load(Ordering::SeqCst)
    }

    pub(super) fn clear(&self) {
        let mut ids = self
            .inner
            .ids
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        ids.clear();
        drop(ids);
        self.inner
            .wake_eligible
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.inner.active.store(0, Ordering::SeqCst);
    }
}

impl SubagentHost {
    pub(crate) fn track_background(&self, child_session_id: &str) {
        self.inner.background.track(child_session_id);
    }

    pub(crate) fn untrack_background(&self, child_session_id: &str) {
        self.inner.background.untrack(child_session_id);
    }

    pub(crate) fn is_background_wake_eligible(&self, child_session_id: &str) -> bool {
        self.inner.background.is_wake_eligible(child_session_id)
    }

    pub(crate) fn clear_background_wake_eligible(&self, child_session_id: &str) {
        self.inner.background.clear_wake_eligible(child_session_id);
    }

    pub(crate) fn clear_background(&self) {
        self.inner.background.clear();
    }

    /// Number of live background child runs owned by this host.
    pub fn background_active_count(&self) -> usize {
        self.inner.background.active_count()
    }
}
