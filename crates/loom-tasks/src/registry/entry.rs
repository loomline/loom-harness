//! Internal task entry state, registry inner storage, finalization, lookup,
//! authority checks, and the exactly-once RAII finalization guard.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use loom_artifacts::BlobStore;
use loom_core::{CancellationToken, ErrorKind, HookEvent, LoomError};
use tokio::sync::Notify;

use crate::backend::{RunningTask, TaskBackend, TaskSpawner};
use crate::buffer::TaskOutputBuffer;
use crate::notifications::TaskNotifications;
use crate::observers::TaskObservers;
use crate::supervisor::terminal_summary;
use crate::types::{
    TaskCancelReason, TaskClocks, TaskControlAction, TaskControlAuthorizer, TaskError, TaskId,
    TaskLimits, TaskRecord, TaskState,
};

pub(super) fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

pub(super) type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

pub(crate) struct LiveTaskEntry {
    pub(super) record: Mutex<TaskRecord>,
    pub(super) buffer: Mutex<TaskOutputBuffer>,
    pub(super) notify: Arc<Notify>,
    pub(super) cancel: CancellationToken,
    cancel_reason: Mutex<Option<TaskCancelReason>>,
    running: Mutex<Option<Arc<dyn RunningTask>>>,
    finalized: AtomicBool,
    finalization_complete: AtomicBool,
    origin_instant: Instant,
    pub(crate) last_output_ms: AtomicU64,
    pub(super) last_progress_emit_ms: AtomicU64,
    pub(super) completed_notify: Arc<Notify>,
}

impl LiveTaskEntry {
    pub(super) fn new(
        record: TaskRecord,
        buffer_cap: usize,
        cancel: CancellationToken,
        now_ms: u64,
    ) -> Self {
        Self {
            record: Mutex::new(record),
            buffer: Mutex::new(TaskOutputBuffer::new(buffer_cap)),
            notify: Arc::new(Notify::new()),
            cancel,
            cancel_reason: Mutex::new(None),
            running: Mutex::new(None),
            finalized: AtomicBool::new(false),
            finalization_complete: AtomicBool::new(false),
            origin_instant: Instant::now(),
            last_output_ms: AtomicU64::new(0),
            last_progress_emit_ms: AtomicU64::new(now_ms),
            completed_notify: Arc::new(Notify::new()),
        }
    }

    /// Record the cancellation reason if none has been claimed yet, returning
    /// `true` when this caller claimed the reason.
    pub(crate) fn claim_cancel_reason(&self, reason: TaskCancelReason) -> bool {
        let mut slot = self.cancel_reason.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_none() {
            *slot = Some(reason);
            true
        } else {
            false
        }
    }

    pub(crate) fn cancel_reason(&self) -> Option<TaskCancelReason> {
        *self.cancel_reason.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.origin_instant.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    pub(super) fn is_finalized(&self) -> bool {
        self.finalized.load(Ordering::Acquire)
    }

    pub(super) fn is_finalization_complete(&self) -> bool {
        self.finalization_complete.load(Ordering::Acquire)
    }

    pub(super) fn mark_finalization_complete(&self) {
        self.finalization_complete.store(true, Ordering::Release);
        self.notify.notify_waiters();
        self.completed_notify.notify_waiters();
    }

    pub(super) fn is_terminal(&self) -> bool {
        self.finalized.load(Ordering::Acquire)
            || self
                .record
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .state
                .is_terminal()
    }

    pub(super) fn snapshot_record(&self) -> TaskRecord {
        let mut record = self
            .record
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let buffer = self.buffer.lock().unwrap_or_else(|e| e.into_inner());
        record.output.total_bytes = buffer.total_bytes();
        record.output.omitted_bytes = buffer.omitted_bytes();
        record.output.truncated = buffer.is_truncated();
        record
    }

    pub(super) fn attach_running(&self, task: Arc<dyn RunningTask>) {
        *self.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
    }

    pub(super) fn take_running(&self) -> Option<Arc<dyn RunningTask>> {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub(super) fn get_running(&self) -> Option<Arc<dyn RunningTask>> {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

pub(super) struct TaskRegistryInner {
    pub(super) backend: Arc<dyn TaskBackend>,
    pub(super) spawner: Arc<dyn TaskSpawner>,
    pub(super) clocks: TaskClocks,
    pub(super) limits: TaskLimits,
    pub(super) observers: TaskObservers,
    pub(super) notifications: Option<TaskNotifications>,
    pub(super) blob_store: Option<Arc<dyn BlobStore>>,
    pub(super) authorizer: Mutex<Option<Arc<dyn TaskControlAuthorizer>>>,
    pub(super) clock: ClockFn,
    pub(super) tasks: Mutex<HashMap<TaskId, Arc<LiveTaskEntry>>>,
    pub(super) pending_notifications: Mutex<HashMap<String, usize>>,
}

pub(super) struct PendingNotificationGuard<'a> {
    pending: &'a Mutex<HashMap<String, usize>>,
    session_id: String,
    active: bool,
}

impl Drop for PendingNotificationGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        let mut map = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = map.get_mut(&self.session_id) {
            if *count <= 1 {
                map.remove(&self.session_id);
            } else {
                *count -= 1;
            }
        }
    }
}

impl TaskRegistryInner {
    pub(super) fn acquire_pending_notification(
        &self,
        session_id: &str,
    ) -> PendingNotificationGuard<'_> {
        let mut map = self
            .pending_notifications
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        *map.entry(session_id.to_string()).or_insert(0) += 1;
        PendingNotificationGuard {
            pending: &self.pending_notifications,
            session_id: session_id.to_string(),
            active: true,
        }
    }

    pub(super) fn now_ms(&self) -> u64 {
        (self.clock)()
    }

    pub(super) fn finalize_sync(
        &self,
        entry: &Arc<LiveTaskEntry>,
        state: TaskState,
    ) -> Option<TaskRecord> {
        if entry.finalized.swap(true, Ordering::AcqRel) {
            return None;
        }
        let now_ms = self.now_ms();
        let (total_bytes, omitted_bytes, truncated) = {
            let buffer = entry.buffer.lock().unwrap_or_else(|e| e.into_inner());
            (
                buffer.total_bytes(),
                buffer.omitted_bytes(),
                buffer.is_truncated(),
            )
        };
        let record_snapshot = {
            let mut record = entry.record.lock().unwrap_or_else(|e| e.into_inner());
            record.state = state;
            record.updated_at_ms = now_ms;
            record.finished_at_ms = Some(now_ms);
            record.output.total_bytes = total_bytes;
            record.output.omitted_bytes = omitted_bytes;
            record.output.truncated = truncated;
            record.clone()
        };
        entry.take_running();
        self.prune_retained_for_session(&record_snapshot.session_id);
        Some(record_snapshot)
    }

    pub(super) async fn finalize_and_notify(
        &self,
        entry: &Arc<LiveTaskEntry>,
        state: TaskState,
    ) -> bool {
        // Hold the in-flight notification count before finalize_sync drops
        // active_count to zero so callers polling has_pending_activity never
        // observe an idle gap before the wake input is queued.
        let mut pending_guard = if self.notifications.is_some() {
            let session_id = entry
                .record
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .session_id
                .clone();
            Some(self.acquire_pending_notification(&session_id))
        } else {
            None
        };
        let Some(record) = self.finalize_sync(entry, state) else {
            return false;
        };
        let status = record.state.status_label().to_string();
        self.observers
            .emit_async(HookEvent::TaskEnded {
                session_id: Some(record.session_id.clone()),
                task_id: record.id.to_string(),
                status,
            })
            .await;
        if let Some(notifications) = &self.notifications {
            let raw_output = entry
                .buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot_text();
            let summary = terminal_summary(&record.state);
            let result = notifications
                .deliver_with_before_wake(
                    &record.session_id,
                    record.id.as_str(),
                    record.kind.as_str(),
                    &record.state,
                    summary,
                    &raw_output,
                    || {
                        drop(pending_guard.take());
                    },
                )
                .await;
            drop(pending_guard);
            match result {
                Ok(artifact_ref) => {
                    let mut locked = entry.record.lock().unwrap_or_else(|e| e.into_inner());
                    locked.notified = true;
                    if artifact_ref.is_some() {
                        locked.output.artifact_ref = artifact_ref;
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        task_id = %record.id,
                        session_id = %record.session_id,
                        error = %err,
                        "failed to persist task notification"
                    );
                }
            }
        } else if let Some(blob_store) = &self.blob_store {
            let raw_output = entry
                .buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .snapshot_text();
            if raw_output.chars().count() > self.limits.notification_max_chars
                && let Ok(art) = blob_store.put(raw_output.into_bytes()).await
            {
                entry
                    .record
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .output
                    .artifact_ref = Some(art);
            }
        }
        entry.mark_finalization_complete();
        true
    }

    fn prune_retained_for_session(&self, session_id: &str) {
        let max_retained = self.limits.max_retained_per_session;
        let mut tasks = self.tasks.lock().unwrap_or_else(|e| e.into_inner());
        let mut terminal: Vec<(TaskId, u64)> = tasks
            .iter()
            .filter_map(|(id, entry)| {
                let record = entry.record.lock().unwrap_or_else(|e| e.into_inner());
                if record.session_id == session_id && record.state.is_terminal() {
                    Some((
                        id.clone(),
                        record.finished_at_ms.unwrap_or(record.updated_at_ms),
                    ))
                } else {
                    None
                }
            })
            .collect();
        if terminal.len() <= max_retained {
            return;
        }
        terminal.sort_by_key(|(_, ts)| *ts);
        let remove_count = terminal.len() - max_retained;
        for (id, _) in terminal.into_iter().take(remove_count) {
            tasks.remove(&id);
        }
    }

    pub(super) fn lookup_owned(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Result<Arc<LiveTaskEntry>, LoomError> {
        let id = TaskId::new(task_id);
        let entry = self
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
            .cloned()
            .ok_or_else(|| {
                LoomError::new(ErrorKind::NotFound, format!("unknown task: {task_id}"))
                    .with_retryable(false)
            })?;
        let owner = entry
            .record
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .session_id
            .clone();
        if owner != session_id {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!("task `{task_id}` does not belong to session `{session_id}`"),
            )
            .with_retryable(false));
        }
        Ok(entry)
    }

    pub(super) fn check_control_authority(
        &self,
        caller_session_id: &str,
        entry: &Arc<LiveTaskEntry>,
        action: &TaskControlAction,
    ) -> Result<(), LoomError> {
        let record = entry.snapshot_record();
        if record.session_id != caller_session_id
            || record.authority.session_id != caller_session_id
        {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!("control denied for task `{}`: session mismatch", record.id),
            )
            .with_retryable(false));
        }
        let authorizer = self
            .authorizer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(authorizer) = authorizer {
            authorizer.authorize(caller_session_id, &record, action)?;
        }
        Ok(())
    }
}

/// RAII guard guaranteeing exactly-once finalization even if the supervision
/// future is dropped mid-flight.
pub(super) struct TaskFinalizeGuard {
    inner: Arc<TaskRegistryInner>,
    entry: Arc<LiveTaskEntry>,
    armed: bool,
}

impl TaskFinalizeGuard {
    pub(super) fn new(inner: Arc<TaskRegistryInner>, entry: Arc<LiveTaskEntry>) -> Self {
        Self {
            inner,
            entry,
            armed: true,
        }
    }

    pub(super) async fn finalize(&mut self, state: TaskState) {
        if !self.armed {
            return;
        }
        self.armed = false;
        self.inner.finalize_and_notify(&self.entry, state).await;
    }
}

impl Drop for TaskFinalizeGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        self.entry.cancel.cancel();
        let state =
            TaskState::Failed(TaskError::new("task supervisor dropped").with_code("dropped"));
        if let Some(record) = self.inner.finalize_sync(&self.entry, state) {
            self.entry.mark_finalization_complete();
            self.inner.observers.emit_best_effort(HookEvent::TaskEnded {
                session_id: Some(record.session_id),
                task_id: record.id.to_string(),
                status: record.state.status_label().to_string(),
            });
        }
    }
}
