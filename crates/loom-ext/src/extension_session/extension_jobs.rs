//! Auxiliary tool-less model completion jobs owned by the extension runtime.
//!
//! Jobs are host-owned: every job carries its extension, generation, bound
//! session id, submit-time branch leaf, purpose, and optional idempotency key.
//! Durable checkpoint/terminal records are appended to the job's session log
//! under [`JOB_RECORD_NAMESPACE`] so a resumed session can cancel work left
//! running by a previous process.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;

use crate::{ExtensionEvent, Generation, JobInfo, JobStatus, ModelCompleteRequest, ModelJobStatus};
use futures::StreamExt;
use loom_core::ModelEvent;
use loom_core::{
    CancellationToken, ErrorKind, LoomError, Message, ModelParams, ModelProvider, ModelRequest,
};
use loom_session::{EntryKind, SessionStore};
use serde_json::{Map, Value};

use super::{ExtensionRuntime, lock};

/// Session-log custom namespace holding durable extension job records.
pub const JOB_RECORD_NAMESPACE: &str = "loom:jobs";
/// Discriminator stored on durable job records alongside the `JobInfo` fields.
pub const JOB_RECORD_KIND: &str = "job";
/// Bound on retained terminal job records; active jobs are never evicted.
const MAX_TERMINAL_JOB_RECORDS: usize = 128;

/// Model selection and provider context copied into each job at submission.
#[derive(Clone)]
pub struct ModelRuntimeContext {
    pub provider: Arc<dyn ModelProvider>,
    pub model: String,
    pub params: ModelParams,
    pub max_output_tokens: Option<u32>,
}

pub(super) struct JobEntry {
    pub extension_id: String,
    pub generation: Generation,
    pub cancel: CancellationToken,
}

enum JobOutcome {
    Completed(Message),
    Failed(LoomError),
    Cancelled,
}

/// Bounded in-memory history of active and terminal job metadata.
#[derive(Default)]
pub(super) struct JobRecords {
    records: HashMap<String, JobInfo>,
    terminal_order: VecDeque<String>,
}

impl JobRecords {
    fn get(&self, job_id: &str) -> Option<&JobInfo> {
        self.records.get(job_id)
    }

    fn contains_key(&self, job_id: &str) -> bool {
        self.records.contains_key(job_id)
    }

    fn insert_started(&mut self, info: JobInfo) {
        self.records.insert(info.job_id.clone(), info);
    }

    fn mark_terminal(&mut self, info: JobInfo) {
        let job_id = info.job_id.clone();
        let was_terminal = self
            .records
            .get(&job_id)
            .is_some_and(|prior| prior.status != JobStatus::Started);
        self.records.insert(job_id.clone(), info);
        if !was_terminal {
            self.terminal_order.push_back(job_id);
        }
        self.trim();
    }

    fn trim(&mut self) {
        while self.terminal_order.len() > MAX_TERMINAL_JOB_RECORDS {
            let Some(oldest) = self.terminal_order.pop_front() else {
                break;
            };
            let terminal = self
                .records
                .get(&oldest)
                .is_some_and(|info| info.status != JobStatus::Started);
            if terminal {
                self.records.remove(&oldest);
            }
        }
    }

    fn values(&self) -> impl Iterator<Item = &JobInfo> {
        self.records.values()
    }
}

fn durable_record_value(info: &JobInfo, reason: Option<&str>) -> Result<Value, LoomError> {
    let mut value = serde_json::to_value(info).map_err(|error| {
        LoomError::new(
            ErrorKind::Internal,
            format!("failed to serialize job record: {error}"),
        )
    })?;
    let object = value.as_object_mut().ok_or_else(|| {
        LoomError::new(
            ErrorKind::Internal,
            "serialized job record is not an object",
        )
    })?;
    let object: &mut Map<String, Value> = object;
    object.insert(
        "record".to_string(),
        Value::String(JOB_RECORD_KIND.to_string()),
    );
    if let Some(reason) = reason {
        object.insert("reason".to_string(), Value::String(reason.to_string()));
    }
    Ok(value)
}

fn append_job_record(
    store: &dyn SessionStore,
    info: &JobInfo,
    reason: Option<&str>,
) -> Result<(), LoomError> {
    let data = durable_record_value(info, reason)?;
    store.append(
        &info.session_id,
        EntryKind::Custom {
            namespace: Some(JOB_RECORD_NAMESPACE.to_string()),
            data,
        },
    )?;
    Ok(())
}

fn parse_job_record(data: &Value) -> Option<JobInfo> {
    if let Some(record) = data.get("record")
        && record.as_str() != Some(JOB_RECORD_KIND)
    {
        return None;
    }
    serde_json::from_value::<JobInfo>(data.clone()).ok()
}

/// Marks a job terminal in memory and appends its durable terminal record.
/// The caller must already have removed the job from the active `jobs` map so
/// only one terminalization wins.
fn finish_job(
    runtime: &ExtensionRuntime,
    job_id: &str,
    status: JobStatus,
    result: Option<Message>,
    error: Option<LoomError>,
) -> Option<JobInfo> {
    let updated = {
        let mut records = lock(&runtime.inner.job_records);
        let mut info = records.get(job_id)?.clone();
        info.status = status;
        info.result = result;
        info.error = error;
        records.mark_terminal(info.clone());
        info
    };
    if let Err(error) = append_job_record(runtime.inner.store.as_ref(), &updated, None) {
        tracing::warn!(
            job_id = job_id,
            error = %error,
            "failed to append durable job terminal record"
        );
    }
    Some(updated)
}

fn is_job_record_entry(entry: &loom_session::SessionEntry) -> bool {
    matches!(
        &entry.kind,
        EntryKind::Custom {
            namespace: Some(namespace),
            ..
        } if namespace == JOB_RECORD_NAMESPACE
    )
}

fn active_branch_from_path(path: &[&loom_session::SessionEntry]) -> Option<String> {
    path.iter()
        .rev()
        .find(|entry| !is_job_record_entry(entry))
        .map(|entry| entry.id.clone())
}

fn active_branch(runtime: &ExtensionRuntime, session_id: &str) -> Option<String> {
    let session = runtime.inner.store.load(session_id).ok()?;
    let path = session.current_path().ok()?;
    active_branch_from_path(&path)
}

fn job_visible(runtime: &ExtensionRuntime, info: &JobInfo) -> bool {
    if info.session_id != runtime.session_id() {
        return false;
    }
    let Some(branch) = info.branch.as_deref() else {
        return true;
    };
    let Ok(session) = runtime.inner.store.load(&info.session_id) else {
        return false;
    };
    session
        .current_path()
        .map(|path| path.iter().any(|entry| entry.id == branch))
        .unwrap_or(false)
}

pub(super) fn submit(
    runtime: &ExtensionRuntime,
    extension_id: &str,
    generation: Generation,
    mut request: ModelCompleteRequest,
) -> Result<String, LoomError> {
    runtime.validate_loaded_for_job(extension_id, generation)?;
    if request.purpose.trim().is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "model completion purpose must not be empty",
        ));
    }
    if request.messages.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "model completion messages must not be empty",
        ));
    }
    let idempotency_key = match request.idempotency_key.take() {
        Some(key) => {
            let trimmed = key.trim();
            if trimmed.is_empty() {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "model completion idempotency_key must not be empty",
                ));
            }
            Some(trimmed.to_string())
        }
        None => None,
    };
    request.idempotency_key = idempotency_key.clone();
    if let Some(max_tokens) = request.max_tokens {
        if max_tokens == 0 {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "model completion max_tokens must be greater than zero",
            ));
        }
        if let Some(limit) = runtime
            .model_context()
            .and_then(|ctx| ctx.max_output_tokens)
            && max_tokens > limit
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "model completion max_tokens {max_tokens} exceeds effective max_output_tokens {limit}"
                ),
            ));
        }
    }
    let session_id = runtime.session_id();
    let branch = active_branch(runtime, &session_id);
    let (job_id, cancel, context) = {
        let mut jobs = lock(&runtime.inner.jobs);
        let mut records = lock(&runtime.inner.job_records);
        if let Some(key) = idempotency_key.as_deref()
            && let Some(existing) = records
                .values()
                .filter(|info| {
                    info.extension_id == extension_id
                        && info.session_id == session_id
                        && info.branch == branch
                        && info.idempotency_key.as_deref() == Some(key)
                })
                .map(|info| info.job_id.clone())
                .min()
        {
            return Ok(existing);
        }
        let context = runtime.model_context().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                "no model context is configured for extension model jobs",
            )
        })?;
        let job_id = loop {
            let candidate = format!(
                "job-{}",
                runtime
                    .inner
                    .next_job_id
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1
            );
            if !records.contains_key(&candidate) && !jobs.contains_key(&candidate) {
                break candidate;
            }
        };
        let info = JobInfo {
            job_id: job_id.clone(),
            extension_id: extension_id.to_string(),
            generation,
            session_id: session_id.clone(),
            branch: branch.clone(),
            purpose: request.purpose.clone(),
            idempotency_key: idempotency_key.clone(),
            status: JobStatus::Started,
            result: None,
            error: None,
        };
        append_job_record(runtime.inner.store.as_ref(), &info, None)?;
        records.insert_started(info);
        let cancel = CancellationToken::new();
        jobs.insert(
            job_id.clone(),
            JobEntry {
                extension_id: extension_id.to_string(),
                generation,
                cancel: cancel.clone(),
            },
        );
        (job_id.clone(), cancel, context)
    };
    let timeout = runtime.inner.settings.model_job_timeout();
    let runtime_clone = runtime.clone();
    let job_owned = job_id.clone();
    let purpose = request.purpose.clone();
    let bound_session = session_id;
    runtime.spawn(async move {
        let mut params = context.params.clone();
        if let Some(max_tokens) = request.max_tokens {
            params.max_tokens = Some(max_tokens);
        }
        let model_request = ModelRequest {
            model: context.model.clone(),
            system: request.system.clone(),
            messages: request.messages.clone(),
            tools: Vec::new(),
            params,
            cancel: cancel.clone(),
        };
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => JobOutcome::Cancelled,
            result = tokio::time::timeout(timeout, collect_completion(context.provider.clone(), model_request)) => {
                match result {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        cancel.cancel();
                        JobOutcome::Failed(LoomError::new(
                            ErrorKind::Timeout,
                            format!("model job timed out after {}ms", timeout.as_millis()),
                        ))
                    }
                }
            }
        };
        let removed = lock(&runtime_clone.inner.jobs)
            .remove(&job_owned)
            .is_some();
        if !removed {
            runtime_clone.emit(ExtensionEvent::ModelComplete {
                job_id: job_owned,
                purpose,
                status: ModelJobStatus::Cancelled,
                result: None,
                error: None,
            });
            return;
        }
        let (job_status, status, result, error) = match outcome {
            JobOutcome::Completed(message) => {
                if let Some(usage) = message.usage.as_ref() {
                    let _ = loom_session::record_usage(
                        runtime_clone.store_handle().as_ref(),
                        &bound_session,
                        usage,
                        Some(&context.model),
                    );
                    runtime_clone.record_usage_observer(usage);
                }
                (
                    JobStatus::Completed,
                    ModelJobStatus::Completed,
                    Some(message),
                    None,
                )
            }
            JobOutcome::Failed(error) => {
                (JobStatus::Failed, ModelJobStatus::Failed, None, Some(error))
            }
            JobOutcome::Cancelled => {
                (JobStatus::Cancelled, ModelJobStatus::Cancelled, None, None)
            }
        };
        finish_job(
            &runtime_clone,
            &job_owned,
            job_status,
            result.clone(),
            error.clone(),
        );
        runtime_clone.emit(ExtensionEvent::ModelComplete {
            job_id: job_owned,
            purpose,
            status,
            result,
            error,
        });
    });
    Ok(job_id)
}

async fn collect_completion(provider: Arc<dyn ModelProvider>, request: ModelRequest) -> JobOutcome {
    let mut stream = provider.stream(request);
    while let Some(event) = stream.next().await {
        match event {
            ModelEvent::Message(message) => return JobOutcome::Completed(message),
            ModelEvent::Error(error) => return JobOutcome::Failed(error),
            _ => {}
        }
    }
    JobOutcome::Failed(LoomError::new(
        ErrorKind::Upstream,
        "model job stream ended without a terminal message",
    ))
}

pub(super) fn cancel(
    runtime: &ExtensionRuntime,
    extension_id: &str,
    generation: Generation,
    job_id: &str,
) -> Result<bool, LoomError> {
    runtime.validate_loaded_for_job(extension_id, generation)?;
    let mut jobs = lock(&runtime.inner.jobs);
    let owns = jobs
        .get(job_id)
        .is_some_and(|entry| entry.extension_id == extension_id && entry.generation == generation);
    if !owns {
        return Ok(false);
    }
    let Some(entry) = jobs.remove(job_id) else {
        return Ok(false);
    };
    // Keep the active-jobs lock while terminalizing so the async task cannot
    // observe the removal and emit before the durable terminal record lands.
    finish_job(runtime, job_id, JobStatus::Cancelled, None, None);
    entry.cancel.cancel();
    drop(jobs);
    Ok(true)
}

pub(super) fn cancel_all(runtime: &ExtensionRuntime) {
    let mut jobs = lock(&runtime.inner.jobs);
    let mut entries: Vec<(String, JobEntry)> = jobs.drain().collect();
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    for (job_id, entry) in entries {
        finish_job(runtime, &job_id, JobStatus::Cancelled, None, None);
        entry.cancel.cancel();
    }
    drop(jobs);
}

pub(super) fn status(
    runtime: &ExtensionRuntime,
    extension_id: &str,
    generation: Generation,
    job_id: &str,
) -> Result<Option<JobInfo>, LoomError> {
    runtime.validate_loaded_for_job(extension_id, generation)?;
    let info = {
        let records = lock(&runtime.inner.job_records);
        records.get(job_id).cloned()
    };
    Ok(info.filter(|info| info.extension_id == extension_id && job_visible(runtime, info)))
}

pub(super) fn list(
    runtime: &ExtensionRuntime,
    extension_id: &str,
    generation: Generation,
) -> Result<Vec<JobInfo>, LoomError> {
    runtime.validate_loaded_for_job(extension_id, generation)?;
    let records: Vec<JobInfo> = {
        let records = lock(&runtime.inner.job_records);
        records.values().cloned().collect()
    };
    let mut visible: Vec<JobInfo> = records
        .into_iter()
        .filter(|info| info.extension_id == extension_id && job_visible(runtime, info))
        .collect();
    visible.sort_by(|left, right| left.job_id.cmp(&right.job_id));
    Ok(visible)
}

/// Hydrates durable job records from the current session's active path and
/// marks inherited `started` records cancelled on the active branch.
pub(super) fn recover_abandoned(runtime: &ExtensionRuntime) -> Result<(), LoomError> {
    let session_id = runtime.session_id();
    let session = runtime.inner.store.load(&session_id)?;
    let path = session.current_path()?;
    // Idempotency is scoped by the active branch head with job records
    // excluded. Using the raw last path entry would point at a job record,
    // so a post-resume submit would compute a different branch and duplicate.
    let active_branch = active_branch_from_path(&path);
    let mut folded: BTreeMap<String, JobInfo> = BTreeMap::new();
    for entry in &path {
        if let EntryKind::Custom {
            namespace: Some(namespace),
            data,
        } = &entry.kind
            && namespace == JOB_RECORD_NAMESPACE
        {
            match parse_job_record(data) {
                Some(info) => {
                    folded.insert(info.job_id.clone(), info);
                }
                None => {
                    tracing::debug!(
                        session_id = %session_id,
                        entry_id = %entry.id,
                        "ignoring malformed durable job record"
                    );
                }
            }
        }
    }
    let mut appends: Vec<JobInfo> = Vec::new();
    {
        let jobs = lock(&runtime.inner.jobs);
        let mut records = lock(&runtime.inner.job_records);
        for (job_id, info) in folded {
            if jobs.contains_key(&job_id) {
                continue;
            }
            let existing_terminal = records
                .get(&job_id)
                .is_some_and(|existing| existing.status != JobStatus::Started);
            if existing_terminal {
                continue;
            }
            if info.status == JobStatus::Started {
                let mut cancelled = info;
                cancelled.status = JobStatus::Cancelled;
                cancelled.result = None;
                cancelled.error = None;
                cancelled.branch = active_branch.clone();
                records.mark_terminal(cancelled.clone());
                appends.push(cancelled);
            } else {
                records.mark_terminal(info);
            }
        }
    }
    for info in appends {
        append_job_record(runtime.inner.store.as_ref(), &info, Some("resumed"))?;
    }
    Ok(())
}
