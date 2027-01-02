//! Detached task spawning, output-sink progress throttling, and supervisor
//! lifecycle launch.

use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use futures::FutureExt;
use loom_core::{CancellationToken, ErrorKind, HookEvent, LoomError};
use serde_json::json;

use crate::backend::{RunningTask, TaskOutputSink};
use crate::supervisor::supervise_task;
use crate::types::{
    TaskCancelReason, TaskError, TaskId, TaskOutputState, TaskRecord, TaskSnapshot, TaskSpec,
    TaskState,
};

use super::TaskRegistry;
use super::entry::{LiveTaskEntry, TaskFinalizeGuard, TaskRegistryInner};

impl TaskRegistry {
    /// Spawn a detached task with its own independent [`CancellationToken`].
    ///
    /// Waits up to `clocks.spawn_yield_ms` for early completion; if the task
    /// finishes within the window, the returned [`TaskSnapshot`] carries the
    /// terminal state immediately. Otherwise it returns a `Running` snapshot.
    pub async fn spawn(&self, spec: TaskSpec) -> Result<TaskSnapshot, LoomError> {
        let session_id = spec.session_id.clone();
        if spec.authority.session_id != session_id {
            return Err(LoomError::new(
                ErrorKind::Permission,
                "task launch authority session_id must match task session_id",
            )
            .with_retryable(false));
        }

        let task_id = spec.id.clone().unwrap_or_else(TaskId::generate);
        let clocks = spec.clocks.unwrap_or(self.inner.clocks);
        let now_ms = self.inner.now_ms();
        let record = TaskRecord {
            id: task_id.clone(),
            session_id: session_id.clone(),
            branch_id: spec.branch_id.clone(),
            execution: spec.execution.clone(),
            origin_call_id: spec.origin_call_id.clone(),
            kind: spec.kind.clone(),
            label: spec.label.clone(),
            metadata: spec.metadata.clone(),
            state: TaskState::Queued,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            finished_at_ms: None,
            clocks,
            output: TaskOutputState::default(),
            authority: spec.authority.clone(),
            interactive: spec.interactive,
            notified: false,
        };

        // Independent cancellation token — never derived from any turn cancel.
        let cancel = CancellationToken::new();
        let entry = Arc::new(LiveTaskEntry::new(
            record,
            self.inner.limits.output_buffer_bytes,
            cancel.clone(),
            now_ms,
        ));
        {
            let mut tasks = self.inner.tasks.lock().unwrap_or_else(|e| e.into_inner());
            let live_count = tasks
                .values()
                .filter(|existing| {
                    let record = existing.record.lock().unwrap_or_else(|e| e.into_inner());
                    record.session_id == session_id && !record.state.is_terminal()
                })
                .count();
            if live_count >= self.inner.limits.max_live_per_session {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "live task cap ({}) reached for session `{session_id}`",
                        self.inner.limits.max_live_per_session
                    ),
                )
                .with_retryable(false));
            }
            if tasks.contains_key(&task_id) {
                return Err(LoomError::new(
                    ErrorKind::Conflict,
                    format!("task id already exists: {task_id}"),
                )
                .with_retryable(false));
            }
            tasks.insert(task_id.clone(), Arc::clone(&entry));
        }

        let mut spawn_guard = SpawnGuard::new(Arc::clone(&self.inner), Arc::clone(&entry));

        let output_sink = make_output_sink(
            Arc::clone(&entry),
            Arc::clone(&self.inner),
            session_id.clone(),
            task_id.clone(),
        );

        let spawned = self
            .inner
            .backend
            .spawn(spec, cancel.clone(), output_sink)
            .await;
        let running: Arc<dyn RunningTask> = match spawned {
            Ok(task) => Arc::from(task),
            Err(err) => {
                self.inner
                    .finalize_and_notify(
                        &entry,
                        TaskState::Failed(
                            TaskError::new(err.to_string()).with_code("spawn_failed"),
                        ),
                    )
                    .await;
                spawn_guard.disarm();
                return Err(err);
            }
        };
        spawn_guard.set_running(Arc::clone(&running));

        let cancelled_during_spawn = {
            let mut record = entry.record.lock().unwrap_or_else(|e| e.into_inner());
            if entry.is_finalized() || record.state.is_terminal() || entry.cancel.is_cancelled() {
                true
            } else {
                record.state = TaskState::Running;
                record.interactive = running.is_interactive();
                record.updated_at_ms = self.inner.now_ms();
                false
            }
        };
        if cancelled_during_spawn {
            let _ = AssertUnwindSafe(running.stop()).catch_unwind().await;
            let reason = entry.cancel_reason().unwrap_or(TaskCancelReason::Requested);
            self.inner
                .finalize_and_notify(&entry, TaskState::Cancelled { reason })
                .await;
            spawn_guard.disarm();
            return Err(LoomError::new(
                ErrorKind::Cancelled,
                format!("task cancelled during spawn: {task_id}"),
            )
            .with_retryable(false));
        }
        entry.attach_running(Arc::clone(&running));
        if entry.is_finalized() || entry.cancel.is_cancelled() {
            let _ = entry.take_running();
            let _ = AssertUnwindSafe(running.stop()).catch_unwind().await;
            let reason = entry.cancel_reason().unwrap_or(TaskCancelReason::Requested);
            self.inner
                .finalize_and_notify(&entry, TaskState::Cancelled { reason })
                .await;
            spawn_guard.disarm();
            return Err(LoomError::new(
                ErrorKind::Cancelled,
                format!("task cancelled during spawn: {task_id}"),
            )
            .with_retryable(false));
        }

        let (spawned_task_id, spawned_kind) = {
            let record = entry.record.lock().unwrap_or_else(|e| e.into_inner());
            (record.id.to_string(), format!("{:?}", record.kind))
        };
        self.inner
            .observers
            .emit_async(HookEvent::TaskSpawned {
                session_id: Some(session_id.clone()),
                task_id: spawned_task_id.clone(),
            })
            .await;

        let supervisor_inner = Arc::clone(&self.inner);
        let supervisor_entry = Arc::clone(&entry);
        // Construct the RAII guard outside the async block so dropping the
        // future before its first poll still finalizes the task exactly once.
        let mut guard =
            TaskFinalizeGuard::new(Arc::clone(&supervisor_inner), Arc::clone(&supervisor_entry));
        let task_span = tracing::info_span!(
            loom_core::observability::SPAN_TASK_RUN,
            session_id = %session_id,
            task_id = %spawned_task_id,
            kind = %spawned_kind,
        );
        self.inner.spawner.spawn(Box::pin(async move {
            let outcome = AssertUnwindSafe(tracing::Instrument::instrument(
                supervise_task(
                    Arc::clone(&running),
                    Arc::clone(&supervisor_entry),
                    cancel,
                    clocks,
                ),
                task_span,
            ))
            .catch_unwind()
            .await;

            let terminal = match outcome {
                Ok(state) => state,
                Err(_) => {
                    let _ = AssertUnwindSafe(running.stop()).catch_unwind().await;
                    TaskState::Failed(
                        TaskError::new("task panicked during execution").with_code("panic"),
                    )
                }
            };
            guard.finalize(terminal).await;
        }));
        spawn_guard.disarm();

        if clocks.spawn_yield_ms > 0 && !entry.is_finalization_complete() {
            let notified = entry.completed_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !entry.is_finalization_complete() {
                let _ =
                    tokio::time::timeout(Duration::from_millis(clocks.spawn_yield_ms), notified)
                        .await;
            }
        }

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
}

/// Disarmable RAII guard covering the window between `tasks.insert` and
/// handoff to [`TaskFinalizeGuard`]. Dropping the `spawn` future early cancels
/// the entry, stops any already-spawned backend handle, and finalizes the
/// record as `Cancelled` so `active_count` cannot leak.
struct SpawnGuard {
    inner: Arc<TaskRegistryInner>,
    entry: Arc<LiveTaskEntry>,
    running: Option<Arc<dyn RunningTask>>,
    armed: bool,
}

impl SpawnGuard {
    fn new(inner: Arc<TaskRegistryInner>, entry: Arc<LiveTaskEntry>) -> Self {
        Self {
            inner,
            entry,
            running: None,
            armed: true,
        }
    }

    fn set_running(&mut self, running: Arc<dyn RunningTask>) {
        self.running = Some(running);
    }

    fn disarm(&mut self) {
        self.armed = false;
        self.running = None;
    }
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.armed = false;
        let reason = self
            .entry
            .cancel_reason()
            .unwrap_or(TaskCancelReason::Requested);
        self.entry.cancel.cancel();
        if let Some(running) = self.running.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let _ = AssertUnwindSafe(running.stop()).catch_unwind().await;
            });
        }
        if let Some(record) = self
            .inner
            .finalize_sync(&self.entry, TaskState::Cancelled { reason })
        {
            self.entry.mark_finalization_complete();
            self.inner.observers.emit_best_effort(HookEvent::TaskEnded {
                session_id: Some(record.session_id),
                task_id: record.id.to_string(),
                status: record.state.status_label().to_string(),
            });
        }
    }
}

fn make_output_sink(
    output_entry: Arc<LiveTaskEntry>,
    output_inner: Arc<TaskRegistryInner>,
    output_session_id: String,
    task_id: TaskId,
) -> TaskOutputSink {
    TaskOutputSink::new(move |bytes: &[u8]| {
        {
            let mut buffer = output_entry
                .buffer
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            buffer.push(bytes);
        }
        output_entry
            .last_output_ms
            .store(output_entry.elapsed_ms(), Ordering::Release);
        let now = output_inner.now_ms();
        {
            let mut record = output_entry
                .record
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            record.updated_at_ms = now;
        }
        output_entry.notify.notify_waiters();

        if output_inner.observers.has_listeners() {
            let last = output_entry.last_progress_emit_ms.load(Ordering::Acquire);
            let min_interval = output_inner.limits.progress_min_interval_ms;
            if now.saturating_sub(last) >= min_interval
                && output_entry
                    .last_progress_emit_ms
                    .compare_exchange(last, now, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            {
                let total_bytes = output_entry
                    .buffer
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .total_bytes();
                output_inner
                    .observers
                    .emit_best_effort(HookEvent::TaskProgress {
                        session_id: Some(output_session_id.clone()),
                        task_id: task_id.to_string(),
                        detail: json!({
                            "bytes_delta": bytes.len(),
                            "total_bytes": total_bytes,
                        }),
                    });
            }
        }
    })
}
