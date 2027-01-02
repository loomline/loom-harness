//! Session- and extension-scoped auxiliary job service keyed by
//! `(session_id, extension_id, job_id)`.
//!
//! Prevents cross-session leakage, supports generation- and session-scoped
//! cancellation (including subagent exit cleanup), verifies `(session_id,
//! generation)` is still active before delivering completions, and uses a
//! configurable log namespace defaulting to `"ext:jobs"`.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::CancellationToken;
use loom_ext::abi::{
    AbiExecutionScope, JOBS_CANCEL, JOBS_READ, JOBS_SUBMIT, JobService, ServiceCall, ServiceError,
    ServiceHandler,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::Notify;

use crate::participant::{GenerationParticipant, ParticipantState};

/// Default neutral log namespace for extension jobs.
pub const DEFAULT_JOB_LOG_NAMESPACE: &str = "ext:jobs";

/// Lifecycle status of a tracked job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl JobStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Pending | Self::Running)
    }
}

/// Snapshot of one job record keyed by `(session_id, extension_id, job_id)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobRecord {
    pub job_id: String,
    pub session_id: String,
    pub extension_id: String,
    pub generation: u64,
    pub namespace: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Stable logical branch identifier from the session store (`session.branch_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    pub request: Value,
    pub status: JobStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Optional async executor backing submitted jobs.
#[async_trait]
pub trait JobExecutor: Send + Sync {
    /// Optional synchronous preflight validation run before a job is accepted,
    /// persisted, or spawned. Errors reject submission immediately.
    fn validate(&self, _record: &JobRecord) -> Result<(), ServiceError> {
        Ok(())
    }

    /// Optional synchronous hook to enrich a newly accepted `JobRecord`
    /// (for example, binding the active session branch) before idempotency
    /// lookup, persistence, and spawning.
    fn prepare(&self, _record: &mut JobRecord) {}

    /// Optional hook invoked synchronously immediately after a new job is
    /// accepted into memory and before its background task starts.
    ///
    /// Returning an error fails submission and removes the unstarted entry so
    /// durable write failures are never silently swallowed.
    fn on_started(&self, _record: &JobRecord) -> Result<(), ServiceError> {
        Ok(())
    }

    /// Optional hook invoked synchronously when an active job transitions to
    /// `Cancelled` via `cancel_job`, `cancel_session`, or `cancel_generation`.
    ///
    /// Returning an error surfaces the durable write failure to callers of
    /// `cancel_job`.
    fn on_cancelled(&self, _record: &JobRecord) -> Result<(), ServiceError> {
        Ok(())
    }

    /// Optional idempotency lookup returning an existing `job_id` from durable
    /// history for `(scope.session_id, extension_id, branch, idempotency_key)`.
    fn find_idempotent(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: &str,
        _branch: Option<&str>,
        _idempotency_key: &str,
    ) -> Option<String> {
        None
    }

    /// Optional lookup returning a hydrated job JSON view from durable history
    /// scoped to `(scope.session_id, extension_id, job_id)`.
    fn lookup_durable(
        &self,
        _scope: &AbiExecutionScope,
        _extension_id: Option<&str>,
        _job_id: &str,
    ) -> Option<Value> {
        None
    }

    /// Optional lookup returning all hydrated job JSON views from durable
    /// history visible on `scope.session_id`'s active branch.
    fn list_durable(&self, _scope: &AbiExecutionScope, _extension_id: Option<&str>) -> Vec<Value> {
        Vec::new()
    }

    /// Formats an in-memory `JobRecord` as the JSON view returned by
    /// `get_job` / `list_jobs`.
    fn format_record(&self, record: &JobRecord) -> Option<Value> {
        serde_json::to_value(record).ok()
    }

    /// Returns whether an in-memory `JobRecord` is visible on the active
    /// branch of `scope.session_id`.
    fn is_visible_on_active_branch(&self, _scope: &AbiExecutionScope, _record: &JobRecord) -> bool {
        true
    }

    async fn run(&self, record: JobRecord, cancel: CancellationToken) -> Result<Value, String>;
}

/// Callback fired when a job completes while its `(session_id, generation)` is still active.
pub type JobCompletionSink = Arc<dyn Fn(JobRecord) -> BoxFuture<'static, ()> + Send + Sync>;

/// Predicate checking whether `(session_id, generation)` is still active.
pub type ActiveGenerationCheck = Arc<dyn Fn(&str, u64) -> bool + Send + Sync>;

struct JobEntry {
    record: JobRecord,
    cancel: CancellationToken,
    cancel_persisted: bool,
}

type JobKey = (String, String, String);

struct FallbackWorker {
    handle: tokio::runtime::Handle,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
}

impl Drop for FallbackWorker {
    fn drop(&mut self) {
        // Dropping/sending wakes the dedicated current_thread worker so it exits
        // cleanly without blocking or panicking inside a Tokio runtime.
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
    }
}

/// Session-, extension-, and generation-isolated [`JobService`].
pub struct ScopedJobService {
    log_namespace: String,
    submit_capability: String,
    cancel_capability: String,
    read_capability: String,
    next_id: AtomicU64,
    entries: Arc<RwLock<HashMap<JobKey, JobEntry>>>,
    executor: RwLock<Option<Arc<dyn JobExecutor>>>,
    completion_sink: Arc<RwLock<Option<JobCompletionSink>>>,
    generation_check: Arc<RwLock<Option<ActiveGenerationCheck>>>,
    idle_notify: Arc<RwLock<Option<Arc<Notify>>>>,
    runtime_handle: RwLock<Option<tokio::runtime::Handle>>,
    fallback_worker: std::sync::Mutex<Option<FallbackWorker>>,
}

impl ScopedJobService {
    pub fn new() -> Self {
        Self {
            log_namespace: DEFAULT_JOB_LOG_NAMESPACE.to_string(),
            submit_capability: JOBS_SUBMIT.to_string(),
            cancel_capability: JOBS_CANCEL.to_string(),
            read_capability: JOBS_READ.to_string(),
            next_id: AtomicU64::new(1),
            entries: Arc::new(RwLock::new(HashMap::new())),
            executor: RwLock::new(None),
            completion_sink: Arc::new(RwLock::new(None)),
            generation_check: Arc::new(RwLock::new(None)),
            idle_notify: Arc::new(RwLock::new(None)),
            runtime_handle: RwLock::new(None),
            fallback_worker: std::sync::Mutex::new(None),
        }
    }

    fn fallback_handle(&self) -> Result<tokio::runtime::Handle, ServiceError> {
        let mut guard = self
            .fallback_worker
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(worker) = guard.as_ref() {
            return Ok(worker.handle.clone());
        }
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel::<()>();
        let (ready_tx, ready_rx) =
            std::sync::mpsc::sync_channel::<Result<tokio::runtime::Handle, String>>(1);
        std::thread::Builder::new()
            .name("loom-ext-job".to_string())
            .spawn(move || {
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err.to_string()));
                        return;
                    }
                };
                let handle = rt.handle().clone();
                if ready_tx.send(Ok(handle)).is_err() {
                    return;
                }
                rt.block_on(async {
                    let _ = shutdown_rx.await;
                });
            })
            .map_err(|err| ServiceError::Internal(format!("failed to spawn job worker: {err}")))?;
        let handle = ready_rx
            .recv()
            .map_err(|err| ServiceError::Internal(format!("job worker init failed: {err}")))?
            .map_err(|err| ServiceError::Internal(format!("failed to start job runtime: {err}")))?;
        *guard = Some(FallbackWorker {
            handle: handle.clone(),
            shutdown: Some(shutdown_tx),
        });
        Ok(handle)
    }

    pub fn with_runtime_handle(self, handle: tokio::runtime::Handle) -> Self {
        self.set_runtime_handle(Some(handle));
        self
    }

    pub fn set_runtime_handle(&self, handle: Option<tokio::runtime::Handle>) {
        *self
            .runtime_handle
            .write()
            .expect("job runtime handle lock poisoned") = handle;
    }

    pub fn with_log_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.log_namespace = namespace.into();
        self
    }

    pub fn with_capabilities(
        mut self,
        submit: impl Into<String>,
        cancel: impl Into<String>,
        read: impl Into<String>,
    ) -> Self {
        self.submit_capability = submit.into();
        self.cancel_capability = cancel.into();
        self.read_capability = read.into();
        self
    }

    pub fn log_namespace(&self) -> &str {
        &self.log_namespace
    }

    pub fn set_executor(&self, executor: Arc<dyn JobExecutor>) {
        *self.executor.write().expect("job executor lock poisoned") = Some(executor);
    }

    pub fn set_completion_sink(&self, sink: JobCompletionSink) {
        *self
            .completion_sink
            .write()
            .expect("job completion sink lock poisoned") = Some(sink);
    }

    pub fn set_active_generation_check(&self, check: ActiveGenerationCheck) {
        *self
            .generation_check
            .write()
            .expect("job generation check lock poisoned") = Some(check);
    }

    /// Registers a notifier woken whenever any job leaves the active state.
    pub fn set_idle_notify(&self, notify: Arc<Notify>) {
        *self
            .idle_notify
            .write()
            .expect("job idle notify lock poisoned") = Some(notify);
    }

    fn notify_idle(&self) {
        notify_idle_waiters(&self.idle_notify);
    }

    /// Cancels all active jobs belonging to `generation` without firing the
    /// completion sink, returning the cancelled job records so a reload
    /// coordinator can deliver cancellation notices after the new generation
    /// has committed and run `session_start`.
    pub async fn cancel_generation_records(&self, generation: u64) -> Vec<JobRecord> {
        let mut cancelled = Vec::new();
        {
            let mut entries = self.entries.write().expect("job entries lock poisoned");
            for entry in entries.values_mut() {
                if entry.record.generation == generation && entry.record.status.is_active() {
                    entry.cancel.cancel();
                    entry.record.status = JobStatus::Cancelled;
                    cancelled.push(entry.record.clone());
                }
            }
        }
        if !cancelled.is_empty() {
            if let Some(executor) = self
                .executor
                .read()
                .expect("job executor lock poisoned")
                .clone()
            {
                for record in &cancelled {
                    if let Err(err) = executor.on_cancelled(record) {
                        tracing::warn!(
                            job_id = %record.job_id,
                            session_id = %record.session_id,
                            error = %err,
                            "failed to persist cancelled job record"
                        );
                    }
                }
            }
            self.notify_idle();
        }
        cancelled
    }

    /// Delivers previously cancelled job records to the installed completion
    /// sink.
    pub async fn notify_cancelled_records(&self, records: Vec<JobRecord>) {
        if records.is_empty() {
            return;
        }
        let sink = self
            .completion_sink
            .read()
            .expect("job completion sink lock poisoned")
            .clone();
        if let Some(sink) = sink {
            for record in records {
                sink(record).await;
            }
        }
    }

    /// Cancels all active jobs belonging to `generation`.
    pub async fn cancel_generation(&self, generation: u64) -> usize {
        self.cancel_generation_records(generation).await.len()
    }

    /// Cancels all active jobs belonging to `session_id`.
    pub async fn cancel_session(&self, session_id: &str) -> usize {
        let mut cancelled = Vec::new();
        {
            let mut entries = self.entries.write().expect("job entries lock poisoned");
            for ((entry_session, _, _), entry) in entries.iter_mut() {
                if entry_session == session_id && entry.record.status.is_active() {
                    entry.cancel.cancel();
                    entry.record.status = JobStatus::Cancelled;
                    cancelled.push(entry.record.clone());
                }
            }
        }
        if !cancelled.is_empty() {
            if let Some(executor) = self
                .executor
                .read()
                .expect("job executor lock poisoned")
                .clone()
            {
                for record in &cancelled {
                    if let Err(err) = executor.on_cancelled(record) {
                        tracing::warn!(
                            job_id = %record.job_id,
                            session_id = %record.session_id,
                            error = %err,
                            "failed to persist cancelled job record"
                        );
                    }
                }
            }
            self.notify_idle();
        }
        cancelled.len()
    }

    /// Counts currently active (`Pending` or `Running`) jobs for `session_id`.
    pub fn active_job_count(&self, session_id: &str) -> usize {
        self.entries
            .read()
            .expect("job entries lock poisoned")
            .iter()
            .filter(|((entry_session, _, _), entry)| {
                entry_session == session_id && entry.record.status.is_active()
            })
            .count()
    }

    /// Completes a pending/running job manually (useful for host-driven jobs and tests).
    ///
    /// Returns `Ok(true)` if the completion was accepted and delivered, or
    /// `Ok(false)` if the job was already cancelled or its `(session_id,
    /// generation)` is no longer active.
    pub async fn complete_job(
        &self,
        session_id: &str,
        job_id: &str,
        outcome: Result<Value, String>,
    ) -> Result<bool, ServiceError> {
        let ext_id = self
            .entries
            .read()
            .expect("job entries lock poisoned")
            .iter()
            .find(|((s, _, j), _)| s == session_id && j == job_id)
            .map(|((_, e, _), _)| e.clone());
        let Some(ext_id) = ext_id else {
            self.notify_idle();
            return Ok(false);
        };
        self.complete_job_for(session_id, &ext_id, job_id, outcome)
            .await
    }

    /// Completes a pending/running job scoped to `(session_id, extension_id, job_id)`.
    pub async fn complete_job_for(
        &self,
        session_id: &str,
        extension_id: &str,
        job_id: &str,
        outcome: Result<Value, String>,
    ) -> Result<bool, ServiceError> {
        let record = finalize_job(
            &self.entries,
            &self.generation_check,
            session_id,
            extension_id,
            job_id,
            outcome,
        );
        let Some(record) = record else {
            self.notify_idle();
            return Ok(false);
        };
        self.notify_idle();
        let sink = self
            .completion_sink
            .read()
            .expect("job completion sink lock poisoned")
            .clone();
        if let Some(sink) = sink {
            sink(record).await;
        }
        Ok(true)
    }

    /// Fetches a typed [`JobRecord`] scoped strictly to `session_id`.
    pub fn get_record(&self, session_id: &str, job_id: &str) -> Option<JobRecord> {
        self.entries
            .read()
            .expect("job entries lock poisoned")
            .iter()
            .find(|((s, _, j), _)| s == session_id && j == job_id)
            .map(|(_, entry)| entry.record.clone())
    }

    /// Fetches a typed [`JobRecord`] scoped to `(session_id, extension_id, job_id)`.
    pub fn get_record_for(
        &self,
        session_id: &str,
        extension_id: &str,
        job_id: &str,
    ) -> Option<JobRecord> {
        self.entries
            .read()
            .expect("job entries lock poisoned")
            .get(&(
                session_id.to_string(),
                extension_id.to_string(),
                job_id.to_string(),
            ))
            .map(|entry| entry.record.clone())
    }
}

impl Default for ScopedJobService {
    fn default() -> Self {
        Self::new()
    }
}

fn notify_idle_waiters(idle_notify: &RwLock<Option<Arc<Notify>>>) {
    if let Some(notify) = idle_notify
        .read()
        .expect("job idle notify lock poisoned")
        .as_ref()
        .cloned()
    {
        notify.notify_waiters();
    }
}

fn finalize_job(
    entries: &RwLock<HashMap<JobKey, JobEntry>>,
    generation_check: &RwLock<Option<ActiveGenerationCheck>>,
    session_id: &str,
    extension_id: &str,
    job_id: &str,
    outcome: Result<Value, String>,
) -> Option<JobRecord> {
    let key = (
        session_id.to_string(),
        extension_id.to_string(),
        job_id.to_string(),
    );
    let generation = {
        let guard = entries.read().expect("job entries lock poisoned");
        let entry = guard.get(&key)?;
        if entry.cancel.is_cancelled() || !entry.record.status.is_active() {
            return None;
        }
        entry.record.generation
    };

    let still_active = generation_check
        .read()
        .expect("job generation check lock poisoned")
        .as_ref()
        .is_none_or(|check| check(session_id, generation));

    let mut guard = entries.write().expect("job entries lock poisoned");
    let entry = guard.get_mut(&key)?;
    if entry.cancel.is_cancelled() || !entry.record.status.is_active() {
        return None;
    }
    if !still_active {
        entry.cancel.cancel();
        entry.record.status = JobStatus::Cancelled;
        return None;
    }
    match outcome {
        Ok(result) => {
            entry.record.status = JobStatus::Completed;
            entry.record.result = Some(result);
        }
        Err(error) => {
            entry.record.status = JobStatus::Failed;
            entry.record.error = Some(error);
        }
    }
    Some(entry.record.clone())
}

#[async_trait]
impl JobService for ScopedJobService {
    async fn submit_model_job(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        generation: u64,
        request: Value,
    ) -> Result<String, ServiceError> {
        let idempotency_key = match request.get("idempotency_key") {
            None | Some(Value::Null) => None,
            Some(Value::String(raw)) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    return Err(ServiceError::InvalidParams(
                        "job `idempotency_key` must be a non-empty string".to_string(),
                    ));
                }
                Some(trimmed.to_string())
            }
            Some(_) => {
                return Err(ServiceError::InvalidParams(
                    "job `idempotency_key` must be a string".to_string(),
                ));
            }
        };
        let requested_id = request
            .get("job_id")
            .and_then(Value::as_str)
            .filter(|id| !id.trim().is_empty())
            .map(ToOwned::to_owned);
        let executor = self
            .executor
            .read()
            .expect("job executor lock poisoned")
            .clone();

        let mut probe_record = JobRecord {
            job_id: String::new(),
            session_id: scope.session_id.clone(),
            extension_id: extension_id.to_string(),
            generation,
            namespace: self.log_namespace.clone(),
            branch: None,
            branch_id: None,
            idempotency_key: idempotency_key.clone(),
            request,
            status: JobStatus::Pending,
            result: None,
            error: None,
        };
        if let Some(executor) = executor.as_ref() {
            executor.prepare(&mut probe_record);
            executor.validate(&probe_record)?;
        }

        if let Some(idem_key) = idempotency_key.as_deref() {
            let in_memory_match = self
                .entries
                .read()
                .expect("job entries lock poisoned")
                .values()
                .find(|entry| {
                    let branch_matches = match (&entry.record.branch_id, &probe_record.branch_id) {
                        (Some(existing), Some(wanted)) => existing == wanted,
                        _ => entry.record.branch == probe_record.branch,
                    };
                    let visible = executor
                        .as_ref()
                        .is_none_or(|exec| exec.is_visible_on_active_branch(scope, &entry.record));
                    entry.record.session_id == scope.session_id
                        && entry.record.extension_id == extension_id
                        && entry.record.idempotency_key.as_deref() == Some(idem_key)
                        && branch_matches
                        && visible
                })
                .map(|entry| entry.record.job_id.clone());
            if let Some(existing_id) = in_memory_match {
                return Ok(existing_id);
            }
            if let Some(executor) = executor.as_ref()
                && let Some(existing_id) = executor.find_idempotent(
                    scope,
                    extension_id,
                    probe_record.branch.as_deref(),
                    idem_key,
                )
            {
                return Ok(existing_id);
            }
        }

        let job_id = requested_id
            .unwrap_or_else(|| format!("job-{}", self.next_id.fetch_add(1, Ordering::Relaxed)));
        probe_record.job_id = job_id.clone();
        let key = (
            scope.session_id.clone(),
            extension_id.to_string(),
            job_id.clone(),
        );
        let cancel = CancellationToken::new();
        let record = probe_record;

        {
            let mut entries = self.entries.write().expect("job entries lock poisoned");
            if let Some(idem_key) = idempotency_key.as_deref() {
                let in_memory_match = entries
                    .values()
                    .find(|entry| {
                        let branch_matches = match (&entry.record.branch_id, &record.branch_id) {
                            (Some(existing), Some(wanted)) => existing == wanted,
                            _ => entry.record.branch == record.branch,
                        };
                        let visible = executor.as_ref().is_none_or(|exec| {
                            exec.is_visible_on_active_branch(scope, &entry.record)
                        });
                        entry.record.session_id == scope.session_id
                            && entry.record.extension_id == extension_id
                            && entry.record.idempotency_key.as_deref() == Some(idem_key)
                            && branch_matches
                            && visible
                    })
                    .map(|entry| entry.record.job_id.clone());
                if let Some(existing_id) = in_memory_match {
                    return Ok(existing_id);
                }
            }
            if entries.contains_key(&key) {
                return Err(ServiceError::InvalidParams(format!(
                    "job `{job_id}` already exists for extension `{extension_id}` in session `{}`",
                    scope.session_id
                )));
            }
            entries.insert(
                key.clone(),
                JobEntry {
                    record: record.clone(),
                    cancel: cancel.clone(),
                    cancel_persisted: false,
                },
            );
        }

        if let Some(executor) = executor {
            if let Err(err) = executor.on_started(&record) {
                self.entries
                    .write()
                    .expect("job entries lock poisoned")
                    .remove(&key);
                self.notify_idle();
                return Err(err);
            }
            {
                let mut entries = self.entries.write().expect("job entries lock poisoned");
                if let Some(entry) = entries.get_mut(&key)
                    && !entry.cancel.is_cancelled()
                {
                    entry.record.status = JobStatus::Running;
                }
            }
            let entries = self.entries.clone();
            let generation_check = self.generation_check.clone();
            let completion_sink = self.completion_sink.clone();
            let idle_notify = self.idle_notify.clone();
            let session_id = scope.session_id.clone();
            let owner_extension_id = extension_id.to_string();
            let spawned_job_id = job_id.clone();
            let runtime_handle = self
                .runtime_handle
                .read()
                .expect("job runtime handle lock poisoned")
                .clone();
            let job_future = async move {
                let outcome = executor.run(record, cancel).await;
                let completed = finalize_job(
                    &entries,
                    &generation_check,
                    &session_id,
                    &owner_extension_id,
                    &spawned_job_id,
                    outcome,
                );
                notify_idle_waiters(&idle_notify);
                if let Some(completed) = completed {
                    let sink = completion_sink
                        .read()
                        .expect("job completion sink lock poisoned")
                        .clone();
                    if let Some(sink) = sink {
                        sink(completed).await;
                    }
                }
            };
            // Always spawn onto the host's captured runtime handle when set;
            // otherwise reuse this service's single lazy worker runtime instead
            // of spawning an unbounded OS thread per job.
            let target_handle = match runtime_handle {
                Some(handle) => Ok(handle),
                None => self.fallback_handle(),
            };
            match target_handle {
                Ok(handle) => {
                    handle.spawn(job_future);
                }
                Err(err) => {
                    self.entries
                        .write()
                        .expect("job entries lock poisoned")
                        .remove(&key);
                    self.notify_idle();
                    return Err(err);
                }
            }
        }

        Ok(job_id)
    }

    async fn cancel_job(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        job_id: &str,
    ) -> Result<(), ServiceError> {
        let _ = self.cancel_job_checked(scope, extension_id, job_id)?;
        Ok(())
    }

    async fn get_job(
        &self,
        scope: &AbiExecutionScope,
        job_id: &str,
    ) -> Result<Option<Value>, ServiceError> {
        self.get_job_for(scope, None, job_id).await
    }

    async fn list_jobs(&self, scope: &AbiExecutionScope) -> Result<Vec<Value>, ServiceError> {
        self.list_jobs_for(scope, None).await
    }
}

impl ScopedJobService {
    fn cancel_job_checked(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        job_id: &str,
    ) -> Result<bool, ServiceError> {
        let key = (
            scope.session_id.clone(),
            extension_id.to_string(),
            job_id.to_string(),
        );
        let mut record_to_persist: Option<JobRecord> = None;
        {
            let mut entries = self.entries.write().expect("job entries lock poisoned");
            let Some(entry) = entries.get_mut(&key) else {
                if let Some((_, other)) = entries
                    .iter()
                    .find(|((s, _, j), _)| s == &scope.session_id && j == job_id)
                {
                    return Err(ServiceError::OwnershipViolation(format!(
                        "extension `{extension_id}` cannot cancel job `{job_id}` owned by `{}`",
                        other.record.extension_id
                    )));
                }
                return Err(ServiceError::NotFound(format!(
                    "job `{job_id}` not found in session `{}`",
                    scope.session_id
                )));
            };
            entry.cancel.cancel();
            if entry.record.status.is_active() {
                entry.record.status = JobStatus::Cancelled;
                record_to_persist = Some(entry.record.clone());
            } else if entry.record.status == JobStatus::Cancelled && !entry.cancel_persisted {
                record_to_persist = Some(entry.record.clone());
            }
        }
        if let Some(record) = record_to_persist {
            // Keep the job cancelled once `entry.cancel` has fired so the
            // record status never diverges from the cancellation token and
            // `active_job_count` / `is_idle()` cannot stall on persistence errors,
            // while tracking `cancel_persisted` so callers can retry durable
            // cancellation writes after transient store failures.
            let executor = self
                .executor
                .read()
                .expect("job executor lock poisoned")
                .clone();
            let callback_result = executor.map_or(Ok(()), |exec| exec.on_cancelled(&record));
            self.notify_idle();
            callback_result?;
            if let Some(entry) = self
                .entries
                .write()
                .expect("job entries lock poisoned")
                .get_mut(&key)
            {
                entry.cancel_persisted = true;
            }
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn get_job_for(
        &self,
        scope: &AbiExecutionScope,
        extension_id: Option<&str>,
        job_id: &str,
    ) -> Result<Option<Value>, ServiceError> {
        let executor = self
            .executor
            .read()
            .expect("job executor lock poisoned")
            .clone();
        let found = match extension_id {
            Some(ext) => self.get_record_for(&scope.session_id, ext, job_id),
            None => self.get_record(&scope.session_id, job_id),
        };
        if let Some(record) = found {
            if let Some(executor) = executor.as_ref() {
                if !executor.is_visible_on_active_branch(scope, &record) {
                    return Ok(None);
                }
                return Ok(executor.format_record(&record));
            }
            return serde_json::to_value(record)
                .map(Some)
                .map_err(|err| ServiceError::Internal(err.to_string()));
        }
        if let Some(executor) = executor.as_ref() {
            return Ok(executor.lookup_durable(scope, extension_id, job_id));
        }
        Ok(None)
    }

    async fn list_jobs_for(
        &self,
        scope: &AbiExecutionScope,
        extension_id: Option<&str>,
    ) -> Result<Vec<Value>, ServiceError> {
        let executor = self
            .executor
            .read()
            .expect("job executor lock poisoned")
            .clone();
        let mut by_id: std::collections::BTreeMap<String, Value> =
            std::collections::BTreeMap::new();
        if let Some(executor) = executor.as_ref() {
            for value in executor.list_durable(scope, extension_id) {
                if let Some(id) = value.get("job_id").and_then(Value::as_str) {
                    by_id.insert(id.to_string(), value);
                }
            }
        }
        let records: Vec<JobRecord> = self
            .entries
            .read()
            .expect("job entries lock poisoned")
            .iter()
            .filter(|((entry_session, entry_ext, _), _)| {
                entry_session == &scope.session_id
                    && extension_id.is_none_or(|ext| entry_ext == ext)
            })
            .map(|(_, entry)| entry.record.clone())
            .collect();
        for record in records {
            if let Some(executor) = executor.as_ref() {
                if !executor.is_visible_on_active_branch(scope, &record) {
                    continue;
                }
                if let Some(value) = executor.format_record(&record) {
                    by_id.insert(record.job_id.clone(), value);
                }
            } else {
                let value = serde_json::to_value(&record)
                    .map_err(|err| ServiceError::Internal(err.to_string()))?;
                by_id.insert(record.job_id.clone(), value);
            }
        }
        Ok(by_id.into_values().collect())
    }
}

#[async_trait]
impl ServiceHandler for ScopedJobService {
    fn service_name(&self) -> &str {
        "jobs"
    }

    fn required_capability(&self, method: &str) -> Option<&str> {
        match method {
            "submit_model_job" => Some(self.submit_capability.as_str()),
            "cancel_job" => Some(self.cancel_capability.as_str()),
            "get_job" | "list_jobs" => Some(self.read_capability.as_str()),
            _ => None,
        }
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        match call.method.as_str() {
            "submit_model_job" => {
                let request = call.params.get("request").cloned().unwrap_or(call.params);
                let job_id = self
                    .submit_model_job(&call.scope, &call.extension_id, call.generation, request)
                    .await?;
                Ok(json!({ "job_id": job_id, "namespace": self.log_namespace }))
            }
            "cancel_job" => {
                let job_id = call
                    .params
                    .get("job_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams("jobs.cancel_job requires `job_id`".into())
                    })?;
                let ok = self.cancel_job_checked(&call.scope, &call.extension_id, job_id)?;
                Ok(json!({ "ok": ok }))
            }
            "get_job" => {
                let job_id = call
                    .params
                    .get("job_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        ServiceError::InvalidParams("jobs.get_job requires `job_id`".into())
                    })?;
                let job = self
                    .get_job_for(&call.scope, Some(&call.extension_id), job_id)
                    .await?;
                Ok(json!({ "job": job }))
            }
            "list_jobs" => {
                let jobs = self
                    .list_jobs_for(&call.scope, Some(&call.extension_id))
                    .await?;
                Ok(json!({ "jobs": jobs }))
            }
            other => Err(ServiceError::NotFound(format!(
                "unknown jobs method `{other}`"
            ))),
        }
    }
}

#[async_trait]
impl GenerationParticipant for ScopedJobService {
    async fn on_rollback_async(&self, staged_generation: u64, _grace: Duration) {
        let _ = self.cancel_generation_records(staged_generation).await;
    }

    async fn on_quiesce(
        &self,
        outgoing_generation: u64,
        _grace: Duration,
    ) -> Option<ParticipantState> {
        let cancelled = self.cancel_generation_records(outgoing_generation).await;
        if cancelled.is_empty() {
            None
        } else {
            Some(Box::new(cancelled))
        }
    }

    async fn on_after_activate(&self, quiesce_state: ParticipantState) {
        if let Ok(records) = quiesce_state.downcast::<Vec<JobRecord>>() {
            self.notify_cancelled_records(*records).await;
        }
    }
}
