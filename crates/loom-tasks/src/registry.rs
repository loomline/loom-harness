//! Session-scoped detached task registry with independent cancellation, five
//! clocks, bounded output buffers, exactly-once RAII finalization, authority
//! checks, optional lifecycle hooks, and optional notification delivery.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::FutureExt;
use loom_artifacts::BlobStore;
use loom_core::{CancellationToken, ErrorKind, HookEvent, HookRegistry, LoomError};
use serde_json::json;
use tokio::sync::Notify;

use crate::backend::{RunningTask, TaskBackend, TaskOutputSink, TaskSpawner, TokioTaskSpawner};
use crate::buffer::{TaskOutputBuffer, TaskOutputRead};
use crate::notifications::{TaskNotifications, TaskWakeInput};
use crate::observers::{TaskObserverGuard, TaskObservers};
use crate::supervisor::{supervise_task, terminal_summary};
use crate::types::{
    TaskCancelReason, TaskClocks, TaskControlAction, TaskControlAuthorizer, TaskError, TaskId,
    TaskLimits, TaskOutputState, TaskRecord, TaskSnapshot, TaskSpec, TaskState, TaskSummary,
};

fn system_now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| u64::try_from(d.as_millis()).ok())
        .unwrap_or(0)
}

type ClockFn = Arc<dyn Fn() -> u64 + Send + Sync>;

pub(crate) struct LiveTaskEntry {
    record: Mutex<TaskRecord>,
    buffer: Mutex<TaskOutputBuffer>,
    notify: Arc<Notify>,
    cancel: CancellationToken,
    cancel_reason: Mutex<Option<TaskCancelReason>>,
    running: Mutex<Option<Arc<dyn RunningTask>>>,
    finalized: AtomicBool,
    finalization_complete: AtomicBool,
    origin_instant: Instant,
    pub(crate) last_output_ms: AtomicU64,
    last_progress_emit_ms: AtomicU64,
    completed_notify: Arc<Notify>,
}

impl LiveTaskEntry {
    fn new(record: TaskRecord, buffer_cap: usize, cancel: CancellationToken, now_ms: u64) -> Self {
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

    fn is_finalization_complete(&self) -> bool {
        self.finalization_complete.load(Ordering::Acquire)
    }

    fn mark_finalization_complete(&self) {
        self.finalization_complete.store(true, Ordering::Release);
        self.notify.notify_waiters();
        self.completed_notify.notify_waiters();
    }

    fn is_terminal(&self) -> bool {
        self.finalized.load(Ordering::Acquire)
            || self
                .record
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .state
                .is_terminal()
    }

    fn snapshot_record(&self) -> TaskRecord {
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

    fn attach_running(&self, task: Arc<dyn RunningTask>) {
        *self.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(task);
    }

    fn take_running(&self) -> Option<Arc<dyn RunningTask>> {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    fn get_running(&self) -> Option<Arc<dyn RunningTask>> {
        self.running
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

/// Upper bound on `wait_ms` accepted by [`TaskRegistry::read_output`] so
/// extreme caller values cannot overflow clock arithmetic.
pub const MAX_TASK_READ_WAIT_MS: u64 = 30_000;

struct TaskRegistryInner {
    backend: Arc<dyn TaskBackend>,
    spawner: Arc<dyn TaskSpawner>,
    clocks: TaskClocks,
    limits: TaskLimits,
    observers: TaskObservers,
    notifications: Option<TaskNotifications>,
    blob_store: Option<Arc<dyn BlobStore>>,
    authorizer: Mutex<Option<Arc<dyn TaskControlAuthorizer>>>,
    clock: ClockFn,
    tasks: Mutex<HashMap<TaskId, Arc<LiveTaskEntry>>>,
}

impl TaskRegistryInner {
    fn now_ms(&self) -> u64 {
        (self.clock)()
    }

    fn finalize_sync(&self, entry: &Arc<LiveTaskEntry>, state: TaskState) -> Option<TaskRecord> {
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

    async fn finalize_and_notify(&self, entry: &Arc<LiveTaskEntry>, state: TaskState) -> bool {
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
                .deliver(
                    &record.session_id,
                    record.id.as_str(),
                    record.kind.as_str(),
                    &record.state,
                    summary,
                    &raw_output,
                )
                .await;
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

    fn lookup_owned(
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

    fn check_control_authority(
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
struct TaskFinalizeGuard {
    inner: Arc<TaskRegistryInner>,
    entry: Arc<LiveTaskEntry>,
    armed: bool,
}

impl TaskFinalizeGuard {
    fn new(inner: Arc<TaskRegistryInner>, entry: Arc<LiveTaskEntry>) -> Self {
        Self {
            inner,
            entry,
            armed: true,
        }
    }

    async fn finalize(&mut self, state: TaskState) {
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

        let live_count = self.active_count(&session_id);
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
            if tasks.contains_key(&task_id) {
                return Err(LoomError::new(
                    ErrorKind::Conflict,
                    format!("task id already exists: {task_id}"),
                )
                .with_retryable(false));
            }
            tasks.insert(task_id.clone(), Arc::clone(&entry));
        }

        let output_entry = Arc::clone(&entry);
        let output_inner = Arc::clone(&self.inner);
        let output_session_id = session_id.clone();
        let output_sink = TaskOutputSink::new(move |bytes: &[u8]| {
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
        });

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
                return Err(err);
            }
        };

        {
            let mut record = entry.record.lock().unwrap_or_else(|e| e.into_inner());
            record.state = TaskState::Running;
            record.interactive = running.is_interactive();
            record.updated_at_ms = self.inner.now_ms();
        }
        entry.attach_running(Arc::clone(&running));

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
