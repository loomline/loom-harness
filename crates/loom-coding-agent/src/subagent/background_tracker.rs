//! Tracks live background subagent runs for saturated settled-idle decisions.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex as StdMutex, Weak};

use loom_core::ErrorKind;

use super::{HostInner, SubagentHost, host_from_inner};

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
        // Hold `ids` while inserting into `wake_eligible` so tracking and
        // wake eligibility become visible atomically to pruners.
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

    /// Clear `wake_eligible` only when `child_session_id` is not actively
    /// tracked in `ids`. Holds `ids` across the check and removal so it
    /// cannot race with `track` (`ids` -> `wake_eligible` lock order).
    pub(super) fn clear_wake_eligible_if_untracked(&self, child_session_id: &str) -> bool {
        let ids = self
            .inner
            .ids
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if ids.contains(child_session_id) {
            return false;
        }
        self.inner
            .wake_eligible
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(child_session_id);
        true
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

    pub(crate) fn clear_background_wake_eligible_if_untracked(
        &self,
        child_session_id: &str,
    ) -> bool {
        self.inner
            .background
            .clear_wake_eligible_if_untracked(child_session_id)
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

    /// Ensure a single per-session task completion waker is registered for
    /// `child_session_id` so background task completions wake or queue onto
    /// the child through [`loom_subagent::SubagentRuntime`] even while the
    /// child is `Idle`.
    pub(crate) fn ensure_child_task_waker(&self, child_session_id: &str) {
        let Some(registry) = self.task_registry() else {
            return;
        };
        let Some(notifications) = registry.notifications().cloned() else {
            return;
        };
        let mut wakers = self
            .inner
            .child_task_wakers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if wakers.contains_key(child_session_id) {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let child_id = child_session_id.to_string();
        let waker = Self::build_child_task_waker(weak, child_id, notifications.clone());
        let guard = notifications.register_session_waker(child_session_id, waker);
        wakers.insert(child_session_id.to_string(), guard);
    }

    fn build_child_task_waker(
        weak: Weak<HostInner>,
        child_id: String,
        notif: loom_tasks::TaskNotifications,
    ) -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let host = host_from_inner(inner);
            let is_killed = |h: &SubagentHost| {
                matches!(
                    h.runtime().child_status(&child_id).map(|s| s.state),
                    Some(loom_subagent::ChildState::Killed)
                )
            };
            if is_killed(&host) {
                notif.clear_wake_inputs(&child_id);
                host.remove_child_task_waker(&child_id);
                return;
            }
            // Keep the waker alive while inputs are drained and dispatched so a
            // concurrent Completed callback cannot clear wake_eligible mid-wake.
            let wake_guard = host.begin_in_flight_task_wake(&child_id);
            let inputs = notif.take_wake_inputs(&child_id);
            for wake in inputs {
                let err = match host
                    .runtime()
                    .queue_agent_input_with_outcome(&child_id, wake.input.clone())
                {
                    Ok(_) => continue,
                    Err(err) => err,
                };
                if is_killed(&host) {
                    notif.clear_wake_inputs(&child_id);
                    host.remove_child_task_waker(&child_id);
                    return;
                }
                if err.kind == ErrorKind::InvalidRequest
                    && host.is_background_wake_eligible(&child_id)
                    && (host.runtime().child_status(&child_id).is_none()
                        || !host.runtime().has_resume_setup(&child_id))
                {
                    match host.cold_resume_child_for_wake(&child_id) {
                        Ok(()) => {
                            let _ = host
                                .runtime()
                                .queue_agent_input_with_outcome(&child_id, wake.input);
                        }
                        Err(resume_err) => {
                            tracing::warn!(
                                child_session_id = %child_id,
                                error = %resume_err,
                                "failed to cold-resume child for task wake"
                            );
                        }
                    }
                }
            }
            drop(wake_guard);
            host.prune_idle_child_task_waker(&child_id);
        })
    }

    pub(crate) fn remove_child_task_waker(&self, child_session_id: &str) {
        let guard = self
            .inner
            .child_task_wakers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(child_session_id);
        drop(guard);
        self.clear_background_wake_eligible(child_session_id);
    }

    /// Prune a child's task waker and wake eligibility only when it has no
    /// pending activity, no in-flight wake dispatches, is not running (when
    /// required), and is not tracked as an active background run. Holding
    /// `child_task_wakers` across the checks in forward causal order prevents
    /// dual-waker and send_message resume races from stripping a live waker.
    fn prune_child_task_waker(&self, child_session_id: &str, require_not_running: bool) {
        let Some(registry) = self.task_registry() else {
            return;
        };
        let mut wakers = self
            .inner
            .child_task_wakers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if registry.has_pending_activity(child_session_id)
            || self.has_in_flight_task_wakes(child_session_id)
        {
            return;
        }
        if require_not_running
            && matches!(
                self.runtime()
                    .child_status(child_session_id)
                    .map(|s| s.state),
                Some(loom_subagent::ChildState::Running)
            )
        {
            return;
        }
        if !self.clear_background_wake_eligible_if_untracked(child_session_id) {
            return;
        }
        let guard = wakers.remove(child_session_id);
        // Drop TaskWakerGuard outside `child_task_wakers` so `session_wakers`
        // is never locked under `child_task_wakers` on removal.
        drop(wakers);
        drop(guard);
    }

    pub(crate) fn remove_child_task_waker_if_no_active_tasks(&self, child_session_id: &str) {
        self.prune_child_task_waker(child_session_id, false);
    }

    pub(crate) fn prune_idle_child_task_waker(&self, child_session_id: &str) {
        self.prune_child_task_waker(child_session_id, true);
    }
}
