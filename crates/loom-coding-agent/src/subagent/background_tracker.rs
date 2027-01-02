//! Tracks live background subagent runs for saturated settled-idle decisions.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex};

use super::SubagentHost;

#[derive(Clone, Default)]
pub(crate) struct BackgroundTracker {
    inner: Arc<TrackerInner>,
}

/// RAII guard holding one in-flight task wake execution count for a child
/// session so concurrent completion callbacks cannot prune its waker or clear
/// `wake_eligible` between `take_wake_inputs` and wake dispatch.
pub(crate) struct InFlightTaskWakeGuard {
    tracker: BackgroundTracker,
    child_session_id: String,
}

impl Drop for InFlightTaskWakeGuard {
    fn drop(&mut self) {
        let mut wakes = self
            .tracker
            .inner
            .in_flight_task_wakes
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(count) = wakes.get_mut(&self.child_session_id) {
            let next = count.saturating_sub(1);
            if next == 0 {
                wakes.remove(&self.child_session_id);
            } else {
                *count = next;
            }
        }
    }
}

#[derive(Default)]
struct TrackerInner {
    active: AtomicUsize,
    ids: StdMutex<HashSet<String>>,
    /// Children ever admitted as background runs whose task wakers remain
    /// active; distinguishes pruned background children (eligible for
    /// cold-resume on task completion) from foreground-only child runs.
    wake_eligible: StdMutex<HashSet<String>>,
    /// Active task waker callback executions per child session.
    in_flight_task_wakes: StdMutex<HashMap<String, usize>>,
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

    pub(super) fn begin_in_flight_task_wake(
        &self,
        child_session_id: &str,
    ) -> InFlightTaskWakeGuard {
        *self
            .inner
            .in_flight_task_wakes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .entry(child_session_id.to_string())
            .or_insert(0) += 1;
        InFlightTaskWakeGuard {
            tracker: self.clone(),
            child_session_id: child_session_id.to_string(),
        }
    }

    pub(super) fn has_in_flight_task_wakes(&self, child_session_id: &str) -> bool {
        self.inner
            .in_flight_task_wakes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(child_session_id)
            .copied()
            .unwrap_or(0)
            > 0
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

    pub(crate) fn begin_in_flight_task_wake(
        &self,
        child_session_id: &str,
    ) -> InFlightTaskWakeGuard {
        self.inner
            .background
            .begin_in_flight_task_wake(child_session_id)
    }

    pub(crate) fn has_in_flight_task_wakes(&self, child_session_id: &str) -> bool {
        self.inner
            .background
            .has_in_flight_task_wakes(child_session_id)
    }

    pub(crate) fn clear_background(&self) {
        self.inner.background.clear();
    }

    /// Number of live background child runs owned by this host.
    pub fn background_active_count(&self) -> usize {
        self.inner.background.active_count()
    }
}
