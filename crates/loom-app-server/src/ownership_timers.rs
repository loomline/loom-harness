//! Disconnect detach policy, idle cold-load reclamation timers, and shared
//! runtime teardown helpers for [`SessionOwnershipRegistry`](crate::SessionOwnershipRegistry).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use crate::runtime::SessionRuntime;

/// Default idle TTL for runtimes cold-loaded via `load_or_get` that never
/// acquire a subscriber (for example from `task/list`, `model/list`, or `ext/*`).
pub const DEFAULT_IDLE_RUNTIME_TTL: Duration = Duration::from_secs(30);

/// Policy governing how an owning [`SessionRuntime`] is handled when its last
/// subscriber disconnects.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum SessionDetachPolicy {
    /// Immediately cancel active turns, close pending prompts/UI, and tear
    /// down the runtime when the last subscriber disconnects (default).
    #[default]
    Immediate,
    /// Keep the runtime, active turn, pending approvals, and pending extension
    /// UI alive for the given duration after the last subscriber disconnects.
    /// Re-subscribing within the window cancels the teardown timer; timing out
    /// with no subscribers runs the standard teardown.
    GracePeriod(Duration),
    /// Keep the runtime alive indefinitely after subscribers disconnect so an
    /// external daemon/worker can manage its lifecycle explicitly.
    KeepAlive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimerKind {
    Grace,
    Idle,
}

struct TimerEntry {
    token: u64,
    kind: TimerKind,
    handle: tokio::task::JoinHandle<()>,
}

#[derive(Default)]
pub(crate) struct SessionTimers {
    next_token: AtomicU64,
    entries: StdMutex<HashMap<String, TimerEntry>>,
}

impl SessionTimers {
    pub(crate) fn allocate_token(&self) -> u64 {
        self.next_token
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1)
    }

    pub(crate) fn replace(
        &self,
        session_id: String,
        token: u64,
        kind: TimerKind,
        handle: tokio::task::JoinHandle<()>,
    ) {
        let previous = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                session_id,
                TimerEntry {
                    token,
                    kind,
                    handle,
                },
            );
        if let Some(prev) = previous {
            prev.handle.abort();
        }
    }

    pub(crate) fn replace_if_idle(
        &self,
        session_id: String,
        token: u64,
        handle: tokio::task::JoinHandle<()>,
    ) -> bool {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let is_idle = entries
            .get(&session_id)
            .is_some_and(|entry| entry.kind == TimerKind::Idle);
        if !is_idle {
            handle.abort();
            return false;
        }
        if let Some(prev) = entries.insert(
            session_id,
            TimerEntry {
                token,
                kind: TimerKind::Idle,
                handle,
            },
        ) {
            prev.handle.abort();
        }
        true
    }

    pub(crate) fn cancel(&self, session_id: &str) {
        let previous = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(session_id);
        if let Some(prev) = previous {
            prev.handle.abort();
        }
    }

    pub(crate) fn has_idle_timer(&self, session_id: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .is_some_and(|entry| entry.kind == TimerKind::Idle)
    }

    #[cfg(test)]
    pub(crate) fn timer_kind(&self, session_id: &str) -> Option<TimerKind> {
        self.entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(session_id)
            .map(|entry| entry.kind)
    }

    pub(crate) fn take_if_matching(&self, session_id: &str, token: u64) -> bool {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if entries
            .get(session_id)
            .is_some_and(|entry| entry.token == token)
        {
            entries.remove(session_id);
            true
        } else {
            false
        }
    }
}

/// Cancels active work, closes pending approvals and extension UI, closes the
/// durable journal, and aborts background listener tasks for `runtimes`.
pub(crate) async fn teardown_runtimes(runtimes: Vec<Arc<SessionRuntime>>) {
    let mut tasks = Vec::new();
    for runtime in &runtimes {
        {
            let mut runtime_state = runtime.shared.state.lock().await;
            runtime_state.follow_ups.clear();
            runtime_state.clear_tracked_follow_ups();
            if let Some(compact_cancel) = runtime_state.compact_cancel.as_ref() {
                compact_cancel.cancel();
            }
            if let Some(command_cancel) = runtime_state.command_cancel.as_ref() {
                command_cancel.cancel();
            }
            if let Some(branch_op_cancel) = runtime_state.branch_op_cancel.as_ref() {
                branch_op_cancel.cancel();
            }
            if let Some(active) = runtime_state.active.as_mut() {
                active.cancel.cancel();
                active.accepting_steer = false;
                if let Some(task) = active.task.take() {
                    tasks.push(task);
                }
            }
            runtime.shared.sync_user_input_pending(&runtime_state);
        }
        if let Some(ui) = &runtime.extension_ui {
            ui.close_session(&runtime.shared.session_id, "connection_closed")
                .await;
        }
        let _ = crate::broker::resolve_all_pending(&runtime.shared, "cancelled").await;
    }
    for mut task in tasks {
        if tokio::time::timeout(Duration::from_secs(1), &mut task)
            .await
            .is_err()
        {
            task.abort();
            let _ = task.await;
        }
    }
    let mut background = Vec::new();
    for runtime in &runtimes {
        runtime.shared.mark_deleted();
        runtime.shared.close_journal();
        if let Ok(mut bg) = runtime.background_tasks.lock() {
            background.append(&mut bg);
        }
    }
    for task in background {
        task.abort();
        let _ = task.await;
    }
    for runtime in runtimes {
        let mut backend = runtime.backend.lock().await;
        backend.shutdown().await;
    }
}

fn spawn_reclaim_task(
    handle_rt: &tokio::runtime::Handle,
    ownership: Arc<crate::ownership::SessionOwnershipRegistry>,
    session_id: String,
    token: u64,
    duration: Duration,
    only_idle: bool,
) -> tokio::task::JoinHandle<()> {
    handle_rt.spawn(async move {
        tokio::time::sleep(duration).await;
        let runtime = {
            let mut owners = ownership.lock_owners().await;
            if !ownership.take_timer_if_matching(&session_id, token) {
                return;
            }
            if ownership.subscriber_count(&session_id) > 0 {
                return;
            }
            let Some(candidate) = owners.get(&session_id).cloned() else {
                return;
            };
            if only_idle {
                let Ok(rt_state) = candidate.shared.state.try_lock() else {
                    ownership.schedule_idle_reclaim_if_unowned_and_not_grace(&session_id, duration);
                    return;
                };
                if rt_state.active.is_some()
                    || rt_state.compacting
                    || rt_state.command_cancel.is_some()
                    || rt_state.branch_op_cancel.is_some()
                {
                    drop(rt_state);
                    ownership.schedule_idle_reclaim_if_unowned_and_not_grace(&session_id, duration);
                    return;
                }
                if ownership.subscriber_count(&session_id) > 0 {
                    return;
                }
                candidate.shared.mark_unsubscribed();
                drop(rt_state);
            } else {
                let rt_state = candidate.shared.state.lock().await;
                if ownership.subscriber_count(&session_id) > 0 {
                    return;
                }
                candidate.shared.mark_unsubscribed();
                drop(rt_state);
            }
            owners.remove(&session_id)
        };
        if let Some(runtime) = runtime {
            teardown_runtimes(vec![runtime]).await;
        }
    })
}

pub(crate) fn spawn_idle_reclaim_if_absent(
    ownership: Arc<crate::ownership::SessionOwnershipRegistry>,
    session_id: String,
    duration: Duration,
    timers: &SessionTimers,
) -> bool {
    let Ok(handle_rt) = tokio::runtime::Handle::try_current() else {
        return false;
    };
    let mut entries = timers
        .entries
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if entries.contains_key(&session_id) {
        return false;
    }
    let token = timers.allocate_token();
    let join = spawn_reclaim_task(
        &handle_rt,
        ownership,
        session_id.clone(),
        token,
        duration,
        true,
    );
    entries.insert(
        session_id,
        TimerEntry {
            token,
            kind: TimerKind::Idle,
            handle: join,
        },
    );
    true
}

pub(crate) fn spawn_reclaim_timer(
    ownership: Arc<crate::ownership::SessionOwnershipRegistry>,
    session_id: String,
    duration: Duration,
    only_idle: bool,
    timers: &SessionTimers,
    replace_only_if_idle: bool,
) {
    let Ok(handle_rt) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let token = timers.allocate_token();
    let timer_sid = session_id.clone();
    let join = spawn_reclaim_task(
        &handle_rt, ownership, session_id, token, duration, only_idle,
    );
    if replace_only_if_idle {
        timers.replace_if_idle(timer_sid, token, join);
    } else {
        let kind = if only_idle {
            TimerKind::Idle
        } else {
            TimerKind::Grace
        };
        timers.replace(timer_sid, token, kind, join);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::SessionOwnershipRegistry;
    use loom_core::CancellationToken;

    #[tokio::test]
    async fn deferred_idle_reclaim_never_overwrites_grace_timer_or_active_subscriber() {
        let ownership = Arc::new(SessionOwnershipRegistry::new());
        let sid = "s-timer-guard";

        ownership.schedule_grace_teardown(sid, Duration::from_secs(60));
        assert_eq!(ownership.timers.timer_kind(sid), Some(TimerKind::Grace));
        assert!(
            !ownership.schedule_idle_reclaim_if_unowned_and_not_grace(sid, Duration::from_secs(1)),
            "deferred idle re-arm must not overwrite TimerKind::Grace"
        );
        assert_eq!(ownership.timers.timer_kind(sid), Some(TimerKind::Grace));

        ownership.cancel_detach_timer(sid);
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        let sub_id = ownership.add_subscriber(sid, tx, CancellationToken::new());
        assert!(
            !ownership.schedule_idle_reclaim_if_unowned_and_not_grace(sid, Duration::from_secs(1)),
            "deferred idle re-arm must not install timer when subscriber exists"
        );
        assert_eq!(ownership.timers.timer_kind(sid), None);

        ownership.remove_subscriber(sid, sub_id);
        assert!(
            ownership.schedule_idle_reclaim_if_unowned_and_not_grace(sid, Duration::from_secs(60)),
            "idle re-arm succeeds when unowned and no timer exists"
        );
        assert_eq!(ownership.timers.timer_kind(sid), Some(TimerKind::Idle));
        ownership.cancel_detach_timer(sid);
    }
}
