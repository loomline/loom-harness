//! Auxiliary model job executor plugged into [`ScopedJobService`].

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex, RwLock, Weak};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ErrorKind, LoomError, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest, Usage,
};
use loom_ext::abi::{AbiExecutionScope, LifecycleEvent, ServiceError};
use loom_ext_host::{
    CompositeExtensionHost, ExtensionRuntimeSettings, JobCompletionSink, JobExecutor, JobRecord,
    JobStatus,
};
use loom_session::{EntryKind, SessionStore};
use serde_json::{Value, json};

/// Discriminator stored on durable job records.
pub const JOB_RECORD_KIND: &str = "job";

/// Observer notified after an auxiliary model job records usage.
pub type UsageObserver = Arc<dyn Fn(&Usage) + Send + Sync>;

/// Model selection and provider context captured for auxiliary model jobs.
#[derive(Clone)]
pub struct ModelRuntimeContext {
    pub provider: Arc<dyn ModelProvider>,
    pub model: String,
    pub params: ModelParams,
    pub max_output_tokens: Option<u32>,
    pub execution: Option<loom_core::ExecutionRef>,
}

/// Host [`JobExecutor`] executing tool-less model completion jobs under the
/// caller's configured namespace and timeout.
pub struct RuntimeJobExecutor {
    store: Arc<dyn SessionStore>,
    settings: ExtensionRuntimeSettings,
    log_namespace: String,
    model_context: RwLock<Option<ModelRuntimeContext>>,
    usage_observer: RwLock<Option<UsageObserver>>,
    started_written: Mutex<HashSet<(String, String)>>,
    terminal_written: Mutex<HashSet<(String, String)>>,
}

impl RuntimeJobExecutor {
    pub fn new(store: Arc<dyn SessionStore>, settings: ExtensionRuntimeSettings) -> Self {
        Self::with_log_namespace(store, settings, loom_ext_host::DEFAULT_JOB_LOG_NAMESPACE)
    }

    pub fn with_log_namespace(
        store: Arc<dyn SessionStore>,
        settings: ExtensionRuntimeSettings,
        log_namespace: impl Into<String>,
    ) -> Self {
        Self {
            store,
            settings,
            log_namespace: log_namespace.into(),
            model_context: RwLock::new(None),
            usage_observer: RwLock::new(None),
            started_written: Mutex::new(HashSet::new()),
            terminal_written: Mutex::new(HashSet::new()),
        }
    }

    pub fn set_model_context(&self, context: Option<ModelRuntimeContext>) {
        *self
            .model_context
            .write()
            .unwrap_or_else(|e| e.into_inner()) = context;
    }

    pub fn set_usage_observer(&self, observer: Option<UsageObserver>) {
        *self
            .usage_observer
            .write()
            .unwrap_or_else(|e| e.into_inner()) = observer;
    }

    fn model_context(&self) -> Option<ModelRuntimeContext> {
        self.model_context
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn notify_usage(&self, usage: &Usage) {
        let observer = self
            .usage_observer
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(observer) = observer {
            observer(usage);
        }
    }

    fn append_job_entry(
        &self,
        record: &JobRecord,
        status: &str,
        result: Option<&Value>,
        error: Option<&Value>,
    ) -> Result<(), ServiceError> {
        let key = (record.session_id.clone(), record.job_id.clone());
        let is_started = status == "started";
        let is_terminal = matches!(status, "completed" | "failed" | "cancelled");
        let purpose = record
            .request
            .get("purpose")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut data = json!({
            "record": JOB_RECORD_KIND,
            "job_id": record.job_id,
            "extension_id": record.extension_id,
            "generation": record.generation,
            "session_id": record.session_id,
            "purpose": purpose,
            "status": status,
        });
        if let Some(branch) = record.branch.as_deref() {
            data["branch"] = Value::String(branch.to_string());
        }
        if let Some(branch_id) = record.branch_id.as_deref() {
            data["branch_id"] = Value::String(branch_id.to_string());
        }
        if let Some(idem_key) = record.idempotency_key.as_deref() {
            data["idempotency_key"] = Value::String(idem_key.to_string());
        }
        if let Some(result) = result {
            data["result"] = result.clone();
        }
        if let Some(error) = error {
            data["error"] = error.clone();
        }
        let append = || {
            self.store
                .append(
                    &record.session_id,
                    EntryKind::Custom {
                        namespace: Some(record.namespace.clone()),
                        data,
                    },
                )
                .map_err(|err| {
                    tracing::warn!(
                        job_id = %record.job_id,
                        namespace = %record.namespace,
                        error = %err,
                        "failed to append durable extension job record"
                    );
                    ServiceError::Internal(format!(
                        "failed to append durable extension job record `{}`: {err}",
                        record.job_id
                    ))
                })
        };
        // Hold the written-set lock across check + durable append + insert so
        // concurrent `on_started`/`on_cancelled` and task-body paths neither
        // emit duplicate records nor poison retries on append failure.
        let written_set = if is_started {
            Some(&self.started_written)
        } else if is_terminal {
            Some(&self.terminal_written)
        } else {
            None
        };
        if let Some(set) = written_set {
            let mut guard = set.lock().unwrap_or_else(|e| e.into_inner());
            if guard.contains(&key) {
                return Ok(());
            }
            append()?;
            guard.insert(key);
        } else {
            append()?;
        }
        Ok(())
    }

    fn load_branch_jobs(
        &self,
        session_id: &str,
        extension_id: Option<&str>,
    ) -> BTreeMap<String, Value> {
        let mut jobs = BTreeMap::new();
        let Ok(session) = self.store.load(session_id) else {
            return jobs;
        };
        let Ok(path) = session.current_path() else {
            return jobs;
        };
        for entry in &path {
            if let EntryKind::Custom {
                namespace: Some(ns),
                data,
            } = &entry.kind
                && ns == &self.log_namespace
                && let Some(job_id) = data.get("job_id").and_then(Value::as_str)
                && data
                    .get("extension_id")
                    .and_then(Value::as_str)
                    .is_some_and(|ext| extension_id.is_none_or(|wanted| wanted == ext))
            {
                let mut view = data.clone();
                if let Some(obj) = view.as_object_mut() {
                    obj.remove("record");
                }
                jobs.insert(job_id.to_string(), view);
            }
        }
        jobs
    }
}

fn active_branch_head(
    store: &dyn SessionStore,
    session_id: &str,
    namespace: &str,
) -> Option<String> {
    let session = store.load(session_id).ok()?;
    let path = session.current_path().ok()?;
    path.iter()
        .rev()
        .find(|entry| {
            !matches!(
                &entry.kind,
                EntryKind::Custom {
                    namespace: Some(ns),
                    ..
                } if ns == namespace
            )
        })
        .map(|entry| entry.id.clone())
}

fn active_branch_id(store: &dyn SessionStore, session_id: &str) -> Option<String> {
    store.load(session_id).ok().map(|s| s.branch_id)
}

fn branch_contains_entry(store: &dyn SessionStore, session_id: &str, entry_id: &str) -> bool {
    let Ok(session) = store.load(session_id) else {
        return false;
    };
    let Ok(path) = session.current_path() else {
        return false;
    };
    path.iter().any(|entry| entry.id == entry_id)
}

#[async_trait]
impl JobExecutor for RuntimeJobExecutor {
    fn prepare(&self, record: &mut JobRecord) {
        record.branch =
            active_branch_head(self.store.as_ref(), &record.session_id, &record.namespace);
        record.branch_id = active_branch_id(self.store.as_ref(), &record.session_id);
    }

    fn validate(&self, record: &JobRecord) -> Result<(), ServiceError> {
        let context = self.model_context().ok_or_else(|| {
            ServiceError::Internal(
                "no model context configured for extension model jobs".to_string(),
            )
        })?;
        parse_model_job_request(&record.request, context.max_output_tokens)
            .map(|_| ())
            .map_err(ServiceError::InvalidParams)
    }

    fn on_started(&self, record: &JobRecord) -> Result<(), ServiceError> {
        self.append_job_entry(record, "started", None, None)
    }

    fn on_cancelled(&self, record: &JobRecord) -> Result<(), ServiceError> {
        self.append_job_entry(record, "cancelled", None, None)
    }

    fn find_idempotent(
        &self,
        scope: &AbiExecutionScope,
        extension_id: &str,
        branch: Option<&str>,
        idempotency_key: &str,
    ) -> Option<String> {
        let current_branch_id = active_branch_id(self.store.as_ref(), &scope.session_id);
        self.load_branch_jobs(&scope.session_id, Some(extension_id))
            .into_values()
            .find(|job| {
                if job.get("idempotency_key").and_then(Value::as_str) != Some(idempotency_key) {
                    return false;
                }
                match (
                    job.get("branch_id").and_then(Value::as_str),
                    current_branch_id.as_deref(),
                ) {
                    (Some(recorded), Some(active)) => recorded == active,
                    _ => job.get("branch").and_then(Value::as_str) == branch,
                }
            })
            .and_then(|job| {
                job.get("job_id")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
    }

    fn lookup_durable(
        &self,
        scope: &AbiExecutionScope,
        extension_id: Option<&str>,
        job_id: &str,
    ) -> Option<Value> {
        self.load_branch_jobs(&scope.session_id, extension_id)
            .remove(job_id)
    }

    fn list_durable(&self, scope: &AbiExecutionScope, extension_id: Option<&str>) -> Vec<Value> {
        self.load_branch_jobs(&scope.session_id, extension_id)
            .into_values()
            .collect()
    }

    fn is_visible_on_active_branch(&self, scope: &AbiExecutionScope, record: &JobRecord) -> bool {
        match record.branch.as_deref() {
            Some(branch) => branch_contains_entry(self.store.as_ref(), &scope.session_id, branch),
            None => true,
        }
    }

    fn format_record(&self, record: &JobRecord) -> Option<Value> {
        let purpose = record
            .request
            .get("purpose")
            .and_then(Value::as_str)
            .unwrap_or("");
        let status = match record.status {
            JobStatus::Pending | JobStatus::Running => "started",
            JobStatus::Completed => "completed",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        };
        let mut view = json!({
            "job_id": record.job_id,
            "extension_id": record.extension_id,
            "generation": record.generation,
            "session_id": record.session_id,
            "purpose": purpose,
            "status": status,
        });
        if let Some(branch) = record.branch.as_deref() {
            view["branch"] = Value::String(branch.to_string());
        }
        if let Some(branch_id) = record.branch_id.as_deref() {
            view["branch_id"] = Value::String(branch_id.to_string());
        }
        if let Some(idem_key) = record.idempotency_key.as_deref() {
            view["idempotency_key"] = Value::String(idem_key.to_string());
        }
        if let Some(result) = record.result.as_ref() {
            view["result"] = result.clone();
        }
        if record.status == JobStatus::Failed
            && let Some(err_msg) = record.error.as_deref()
        {
            let err_json = serde_json::to_value(LoomError::new(ErrorKind::Upstream, err_msg)).ok();
            if let Some(err_json) = err_json {
                view["error"] = err_json;
            }
        }
        Some(view)
    }

    async fn run(&self, record: JobRecord, cancel: CancellationToken) -> Result<Value, String> {
        let context = self
            .model_context()
            .ok_or_else(|| "no model context configured for extension model jobs".to_string())?;
        let parsed = parse_model_job_request(&record.request, context.max_output_tokens)?;
        self.append_job_entry(&record, "started", None, None)
            .map_err(|err| err.to_string())?;

        let mut params = context.params.clone();
        if let Some(max_tokens) = parsed.max_tokens {
            params.max_tokens = Some(max_tokens);
        }
        let mut job_exec = context
            .execution
            .clone()
            .unwrap_or_else(|| {
                loom_core::ExecutionRef::new(
                    record.session_id.clone(),
                    format!("ext:{}", record.extension_id),
                    record.job_id.clone(),
                )
                .with_branch(record.branch_id.clone())
            })
            .for_operation(record.job_id.clone());
        if job_exec.session_id.is_empty() {
            job_exec.session_id = record.session_id.clone();
        }
        let model_call_id = format!("job-{}", record.job_id);
        let timeout = self.settings.model_job_timeout();
        let deadline = loom_core::Deadline::from_duration(timeout);
        let model_request = ModelRequest {
            model: context.model.clone(),
            system: parsed.system,
            messages: parsed.messages,
            tools: Vec::new(),
            params,
            attempt: loom_core::ModelAttemptContext::new(
                job_exec,
                model_call_id,
                1,
                cancel.clone(),
            )
            .with_deadline(deadline),
            ..Default::default()
        };
        let outcome = tokio::select! {
            biased;
            _ = cancel.cancelled() => JobOutcome::Cancelled,
            res = tokio::time::timeout(timeout, collect_completion(context.provider, model_request)) => {
                match res {
                    Ok(outcome) => outcome,
                    Err(_) => {
                        cancel.cancel();
                        JobOutcome::Failed(format!("model job timed out after {}ms", timeout.as_millis()))
                    }
                }
            }
        };

        match outcome {
            JobOutcome::Completed(message) => {
                if let Some(usage) = message.usage.as_ref() {
                    let model = message
                        .model
                        .as_deref()
                        .filter(|m| !m.trim().is_empty())
                        .unwrap_or(context.model.as_str());
                    let _ = loom_session::record_usage_with_origin(
                        self.store.as_ref(),
                        &record.session_id,
                        usage,
                        Some(model),
                        loom_session::UsageOrigin::Auxiliary {
                            job_id: Some(record.job_id.clone()),
                        },
                    );
                    self.notify_usage(usage);
                }
                let value = serde_json::to_value(&message)
                    .map_err(|err| format!("failed to serialize job message: {err}"))?;
                self.append_job_entry(&record, "completed", Some(&value), None)
                    .map_err(|err| err.to_string())?;
                Ok(value)
            }
            JobOutcome::Failed(error) => {
                let err_json = serde_json::to_value(LoomError::new(ErrorKind::Upstream, &error))
                    .unwrap_or_else(|_| Value::String(error.clone()));
                if let Err(write_err) =
                    self.append_job_entry(&record, "failed", None, Some(&err_json))
                {
                    return Err(format!(
                        "{error} (failed to persist job record: {write_err})"
                    ));
                }
                Err(error)
            }
            JobOutcome::Cancelled => {
                self.append_job_entry(&record, "cancelled", None, None)
                    .map_err(|err| err.to_string())?;
                Err("model job cancelled".to_string())
            }
        }
    }
}

/// Builds a [`JobCompletionSink`] forwarding terminal job records as
/// [`LifecycleEvent::ModelComplete`] to `host`.
pub fn build_model_complete_sink(host: Weak<CompositeExtensionHost>) -> JobCompletionSink {
    Arc::new(move |record: JobRecord| {
        let host = host.clone();
        Box::pin(async move {
            let Some(host) = host.upgrade() else {
                return;
            };
            let purpose = record
                .request
                .get("purpose")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let status = match record.status {
                JobStatus::Pending => "pending",
                JobStatus::Running => "running",
                JobStatus::Completed => "completed",
                JobStatus::Failed => "failed",
                JobStatus::Cancelled => "cancelled",
            }
            .to_string();
            let result = record
                .result
                .and_then(|value| serde_json::from_value::<Message>(value).ok());
            let error = record.error.map(|message| {
                let kind = if status == "cancelled" {
                    ErrorKind::Cancelled
                } else {
                    ErrorKind::Upstream
                };
                LoomError::new(kind, message)
            });
            let event = LifecycleEvent::ModelComplete {
                job_id: record.job_id,
                purpose,
                status,
                result,
                error,
            };
            let scope = AbiExecutionScope::root(record.session_id);
            let _ = host.dispatch_lifecycle(event, scope).await;
        })
    })
}

/// Scans `session_id` for job entries persisted under `namespace` left in a
/// non-terminal state and appends durable `"cancelled"` recovery records.
/// Call this only when an extension host is active.
pub fn recover_abandoned_jobs(
    store: &dyn SessionStore,
    session_id: &str,
    namespace: &str,
) -> Result<usize, LoomError> {
    let session = store.load(session_id)?;
    let path = session.current_path()?;
    let mut latest: BTreeMap<String, Value> = BTreeMap::new();
    for entry in &path {
        if let EntryKind::Custom {
            namespace: Some(ns),
            data,
        } = &entry.kind
            && ns == namespace
            && let Some(job_id) = data.get("job_id").and_then(Value::as_str)
        {
            latest.insert(job_id.to_string(), data.clone());
        }
    }
    let branch_head = path
        .iter()
        .rev()
        .find(|entry| {
            !matches!(
                &entry.kind,
                EntryKind::Custom {
                    namespace: Some(ns),
                    ..
                } if ns == namespace
            )
        })
        .map(|entry| entry.id.clone());
    let mut terminal_ids: HashSet<String> = HashSet::new();
    for entry in &session.entries {
        if let EntryKind::Custom {
            namespace: Some(ns),
            data,
        } = &entry.kind
            && ns == namespace
            && let Some(job_id) = data.get("job_id").and_then(Value::as_str)
            && matches!(
                data.get("status").and_then(Value::as_str).unwrap_or(""),
                "completed" | "failed" | "cancelled"
            )
        {
            terminal_ids.insert(job_id.to_string());
        }
    }
    let mut recovered = 0usize;
    for (job_id, mut data) in latest {
        let status = data.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(status, "started" | "pending" | "running") && !terminal_ids.contains(&job_id) {
            data["status"] = Value::String("cancelled".to_string());
            data["reason"] = Value::String("resumed".to_string());
            if let Some(branch) = branch_head.as_deref() {
                data["branch"] = Value::String(branch.to_string());
            }
            data["branch_id"] = Value::String(session.branch_id.clone());
            if let Some(obj) = data.as_object_mut() {
                obj.remove("result");
                obj.remove("error");
            }
            store.append(
                session_id,
                EntryKind::Custom {
                    namespace: Some(namespace.to_string()),
                    data,
                },
            )?;
            recovered += 1;
        }
    }
    Ok(recovered)
}

struct ParsedModelJob {
    system: Option<String>,
    messages: Vec<Message>,
    max_tokens: Option<u32>,
}

fn parse_model_job_request(
    request: &Value,
    max_output_tokens: Option<u32>,
) -> Result<ParsedModelJob, String> {
    let purpose = request
        .get("purpose")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| "model job `purpose` must be a non-empty string".to_string())?;
    let _ = purpose;
    let raw_messages = request
        .get("messages")
        .cloned()
        .ok_or_else(|| "model job `messages` is required".to_string())?;
    let messages: Vec<Message> = serde_json::from_value(raw_messages)
        .map_err(|err| format!("invalid model job `messages`: {err}"))?;
    if messages.is_empty() {
        return Err("model job `messages` must not be empty".to_string());
    }
    let system = request
        .get("system")
        .and_then(Value::as_str)
        .map(str::to_string);
    let max_tokens = match request.get("max_tokens") {
        None | Some(Value::Null) => None,
        Some(val) => {
            let value = val
                .as_u64()
                .and_then(|v| u32::try_from(v).ok())
                .ok_or_else(|| "model job `max_tokens` must be a positive integer".to_string())?;
            if value == 0 {
                return Err("model job `max_tokens` must be greater than zero".to_string());
            }
            if let Some(limit) = max_output_tokens
                && value > limit
            {
                return Err(format!(
                    "model job `max_tokens` {value} exceeds limit {limit}"
                ));
            }
            Some(value)
        }
    };
    Ok(ParsedModelJob {
        system,
        messages,
        max_tokens,
    })
}

enum JobOutcome {
    Completed(Box<Message>),
    Failed(String),
    Cancelled,
}

async fn collect_completion(provider: Arc<dyn ModelProvider>, request: ModelRequest) -> JobOutcome {
    let mut stream = provider.stream(request);
    while let Some(event) = stream.next().await {
        match event {
            ModelEvent::Message(message) => return JobOutcome::Completed(Box::new(message)),
            ModelEvent::Error(error) => return JobOutcome::Failed(error.message),
            _ => {}
        }
    }
    JobOutcome::Failed("model job stream ended without a terminal message".to_string())
}
