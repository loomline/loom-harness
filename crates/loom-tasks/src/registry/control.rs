//! Task output reads, interactive input, cancellation, queries, shutdown, and
//! retention pruning.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::time::Duration;

use futures::FutureExt;
use loom_core::{ErrorKind, HookEvent, LoomError};

use crate::buffer::TaskOutputRead;
use crate::types::{
    TaskCancelReason, TaskControlAction, TaskRecord, TaskSnapshot, TaskState, TaskSummary,
};

use super::entry::LiveTaskEntry;
use super::{MAX_TASK_READ_WAIT_MS, TaskRegistry};

impl TaskRegistry {
    /// Incrementally read task output from `cursor`, optionally waiting up to
    /// `wait_ms` (defaulting to `clocks.default_wait_ms`) for new bytes or
    /// terminal completion.
    pub async fn read_output(
        &self,
        session_id: &str,
        task_id: &str,
        cursor: Option<u64>,
        wait_ms: Option<u64>,
        max_bytes: Option<usize>,
    ) -> Result<TaskOutputRead, LoomError> {
        let entry = self.inner.lookup_owned(session_id, task_id)?;
        let start_cursor = cursor.unwrap_or(0);
        let effective_wait = wait_ms
            .unwrap_or(self.inner.clocks.default_wait_ms)
            .min(MAX_TASK_READ_WAIT_MS);

        let has_data = |entry: &LiveTaskEntry| {
            entry
                .buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .total_bytes()
                > start_cursor
        };

        if effective_wait > 0
            && !entry.is_terminal()
            && !has_data(&entry)
            && let Some(deadline) =
                tokio::time::Instant::now().checked_add(Duration::from_millis(effective_wait))
        {
            loop {
                let notified = entry.notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if entry.is_terminal() || has_data(&entry) {
                    break;
                }
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    break;
                }
                if tokio::time::timeout(remaining, notified).await.is_err() {
                    break;
                }
            }
        }

        let record = entry.snapshot_record();
        let (output, next_cursor, omitted_bytes, truncated) = entry
            .buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read_from(start_cursor, max_bytes);
        let is_terminal = record.state.is_terminal();
        Ok(TaskOutputRead {
            task_id: record.id.to_string(),
            state: record.state,
            is_terminal,
            output,
            next_cursor,
            total_bytes: record.output.total_bytes,
            omitted_bytes,
            truncated,
            artifact_ref: record.output.artifact_ref,
        })
    }

    /// Write raw bytes to an interactive running task after enforcing session
    /// ownership and post-spawn [`TaskControlAuthorizer`] checks.
    pub fn send_input(
        &self,
        session_id: &str,
        task_id: &str,
        data: &[u8],
    ) -> Result<(), LoomError> {
        let entry = self.inner.lookup_owned(session_id, task_id)?;
        self.inner.check_control_authority(
            session_id,
            &entry,
            &TaskControlAction::SendInput {
                data_bytes: data.len(),
            },
        )?;
        if entry.is_terminal() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("task `{task_id}` is already terminal"),
            )
            .with_retryable(false));
        }
        let Some(running) = entry.get_running() else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("task `{task_id}` is not running"),
            )
            .with_retryable(false));
        };
        running.write_input(data)
    }

    /// Cancel and terminate a task after enforcing session ownership and
    /// post-spawn [`TaskControlAuthorizer`] checks.
    pub async fn stop(&self, session_id: &str, task_id: &str) -> Result<TaskSnapshot, LoomError> {
        let entry = self.inner.lookup_owned(session_id, task_id)?;
        self.inner
            .check_control_authority(session_id, &entry, &TaskControlAction::Stop)?;
        self.stop_entry(&entry, TaskCancelReason::Requested).await;
        let record = entry.snapshot_record();
        let (output, next_cursor, omitted_bytes, truncated) = entry
            .buffer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .read_from(0, None);
        Ok(TaskSnapshot {
            record,
            output,
            next_cursor,
            omitted_bytes,
            truncated,
        })
    }

    async fn stop_entry(&self, entry: &Arc<LiveTaskEntry>, reason: TaskCancelReason) -> bool {
        let claimed = entry.claim_cancel_reason(reason);
        entry.cancel.cancel();
        if let Some(running) = entry.get_running() {
            let _ = AssertUnwindSafe(running.stop()).catch_unwind().await;
        }
        let finalized = self
            .inner
            .finalize_and_notify(entry, TaskState::Cancelled { reason })
            .await;
        claimed || finalized
    }

    fn active_entries_for_session(&self, session_id: &str) -> Vec<Arc<LiveTaskEntry>> {
        self.inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|entry| {
                let record = entry.record.lock().unwrap_or_else(|e| e.into_inner());
                record.session_id == session_id && !record.state.is_terminal()
            })
            .cloned()
            .collect()
    }

    /// Cancel all active tasks belonging to `session_id` with
    /// [`TaskCancelReason::BranchChanged`], awaiting backend stop, `TaskEnded`
    /// hooks, and `TaskNotification` delivery. Returns the number of tasks
    /// cancelled.
    pub async fn cancel_branch(&self, session_id: &str) -> usize {
        let entries = self.active_entries_for_session(session_id);
        let mut cancelled = 0;
        for entry in entries {
            if self
                .stop_entry(&entry, TaskCancelReason::BranchChanged)
                .await
            {
                cancelled += 1;
            }
        }
        cancelled
    }

    /// Synchronous counterpart to [`Self::cancel_branch`] for synchronous
    /// session-switch hosts. Spawns async stop and notification delivery when a
    /// Tokio runtime is active, otherwise finalizes synchronously.
    pub fn cancel_branch_sync(&self, session_id: &str) -> usize {
        let entries = self.active_entries_for_session(session_id);
        let mut cancelled = 0;
        for entry in entries {
            let claimed = entry.claim_cancel_reason(TaskCancelReason::BranchChanged);
            entry.cancel.cancel();
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let inner = Arc::clone(&self.inner);
                let entry_clone = Arc::clone(&entry);
                handle.spawn(async move {
                    if let Some(running) = entry_clone.get_running() {
                        let _ = AssertUnwindSafe(running.stop()).catch_unwind().await;
                    }
                    inner
                        .finalize_and_notify(
                            &entry_clone,
                            TaskState::Cancelled {
                                reason: TaskCancelReason::BranchChanged,
                            },
                        )
                        .await;
                });
                if claimed {
                    cancelled += 1;
                }
            } else if let Some(record) = self.inner.finalize_sync(
                &entry,
                TaskState::Cancelled {
                    reason: TaskCancelReason::BranchChanged,
                },
            ) {
                entry.mark_finalization_complete();
                self.inner.observers.emit_best_effort(HookEvent::TaskEnded {
                    session_id: Some(record.session_id),
                    task_id: record.id.to_string(),
                    status: record.state.status_label().to_string(),
                });
                cancelled += 1;
            }
        }
        cancelled
    }

    pub fn get(&self, session_id: &str, task_id: &str) -> Result<TaskRecord, LoomError> {
        let entry = self.inner.lookup_owned(session_id, task_id)?;
        Ok(entry.snapshot_record())
    }

    pub fn list(&self, session_id: &str) -> Vec<TaskSummary> {
        let mut summaries: Vec<TaskSummary> = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter_map(|entry| {
                let record = entry.snapshot_record();
                (record.session_id == session_id).then(|| record.summary())
            })
            .collect();
        summaries.sort_by_key(|s| s.created_at_ms);
        summaries
    }

    pub fn active_count(&self, session_id: &str) -> usize {
        self.inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|entry| {
                let record = entry.record.lock().unwrap_or_else(|e| e.into_inner());
                record.session_id == session_id && !record.state.is_terminal()
            })
            .count()
    }

    /// Number of terminal task notifications currently in flight for
    /// `session_id` (between state transition to terminal and wake queuing).
    pub fn pending_notification_count(&self, session_id: &str) -> usize {
        self.inner
            .pending_notifications
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .copied()
            .unwrap_or(0)
    }

    /// Whether `session_id` still has any active task, in-flight terminal
    /// notification, or queued wake input. Checks in strict forward causal
    /// order so transitions between stages cannot transiently appear idle.
    pub fn has_pending_activity(&self, session_id: &str) -> bool {
        self.active_count(session_id) > 0
            || self.pending_notification_count(session_id) > 0
            || self.pending_wake_count(session_id) > 0
    }

    pub fn total_active_count(&self) -> usize {
        self.inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|entry| !entry.is_terminal())
            .count()
    }

    /// Cancel all active tasks owned by `session_id` (synchronous fast path
    /// safe to call from `Drop` or session shutdown).
    pub fn shutdown_session(&self, session_id: &str) {
        let entries = self.active_entries_for_session(session_id);
        for entry in entries {
            entry.claim_cancel_reason(TaskCancelReason::SessionShutdown);
            entry.cancel.cancel();
            if let Some(running) = entry.get_running()
                && let Ok(handle) = tokio::runtime::Handle::try_current()
            {
                handle.spawn(async move {
                    let _ = AssertUnwindSafe(running.stop()).catch_unwind().await;
                });
            }
            if let Some(record) = self.inner.finalize_sync(
                &entry,
                TaskState::Cancelled {
                    reason: TaskCancelReason::SessionShutdown,
                },
            ) {
                entry.mark_finalization_complete();
                self.inner.observers.emit_best_effort(HookEvent::TaskEnded {
                    session_id: Some(record.session_id),
                    task_id: record.id.to_string(),
                    status: record.state.status_label().to_string(),
                });
            }
        }
        if let Some(notifications) = &self.inner.notifications {
            notifications.clear_wake_inputs(session_id);
        }
    }

    /// Cancel all active tasks across every session and await backend stop.
    pub async fn shutdown(&self) {
        let entries: Vec<Arc<LiveTaskEntry>> = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|entry| !entry.is_terminal())
            .cloned()
            .collect();
        for entry in entries {
            self.stop_entry(&entry, TaskCancelReason::RegistryShutdown)
                .await;
        }
    }

    /// Remove terminal task records whose retention TTL has elapsed.
    pub fn prune_expired(&self) -> usize {
        let now_ms = self.inner.now_ms();
        let mut tasks = self.inner.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let before = tasks.len();
        tasks.retain(|_, entry| {
            let record = entry.record.lock().unwrap_or_else(|e| e.into_inner());
            if !record.state.is_terminal() {
                return true;
            }
            let finished = record.finished_at_ms.unwrap_or(record.updated_at_ms);
            now_ms < finished.saturating_add(record.clocks.retention_ttl_ms)
        });
        before - tasks.len()
    }
}
