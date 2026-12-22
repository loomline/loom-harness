//! Auxiliary model job executor plugged into [`ScopedJobService`].

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock, Weak};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ErrorKind, LoomError, Message, ModelEvent, ModelParams, ModelProvider,
    ModelRequest, Usage,
};
use loom_ext::abi::{AbiExecutionScope, LifecycleEvent};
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
}

/// Host [`JobExecutor`] executing tool-less model completion jobs under the
/// caller's configured namespace and timeout.
pub struct RuntimeJobExecutor {
    store: Arc<dyn SessionStore>,
    settings: ExtensionRuntimeSettings,
    model_context: RwLock<Option<ModelRuntimeContext>>,
    usage_observer: RwLock<Option<UsageObserver>>,
}

impl RuntimeJobExecutor {
    pub fn new(store: Arc<dyn SessionStore>, settings: ExtensionRuntimeSettings) -> Self {
        Self {
            store,
            settings,
            model_context: RwLock::new(None),
            usage_observer: RwLock::new(None),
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
        error: Option<&str>,
    ) {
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
        if let Some(result) = result {
            data["result"] = result.clone();
        }
        if let Some(error) = error {
            data["error"] = Value::String(error.to_string());
        }
        if let Err(err) = self.store.append(
            &record.session_id,
            EntryKind::Custom {
                namespace: Some(record.namespace.clone()),
                data,
            },
        ) {
            tracing::warn!(
                job_id = %record.job_id,
                namespace = %record.namespace,
                error = %err,
                "failed to append durable extension job record"
            );
        }
    }
}

#[async_trait]
impl JobExecutor for RuntimeJobExecutor {
    async fn run(&self, record: JobRecord, cancel: CancellationToken) -> Result<Value, String> {
        let context = self
            .model_context()
            .ok_or_else(|| "no model context configured for extension model jobs".to_string())?;
        let parsed = parse_model_job_request(&record.request, context.max_output_tokens)?;
        self.append_job_entry(&record, "started", None, None);

        let mut params = context.params.clone();
        if let Some(max_tokens) = parsed.max_tokens {
            params.max_tokens = Some(max_tokens);
        }
        let model_request = ModelRequest {
            model: context.model.clone(),
            system: parsed.system,
            messages: parsed.messages,
            tools: Vec::new(),
            params,
            cancel: cancel.clone(),
        };
        let timeout = self.settings.model_job_timeout();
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
                    let _ = loom_session::record_usage(
                        self.store.as_ref(),
                        &record.session_id,
                        usage,
                        Some(&context.model),
                    );
                    self.notify_usage(usage);
                }
                let value = serde_json::to_value(&message)
                    .map_err(|err| format!("failed to serialize job message: {err}"))?;
                self.append_job_entry(&record, "completed", Some(&value), None);
                Ok(value)
            }
            JobOutcome::Failed(error) => {
                self.append_job_entry(&record, "failed", None, Some(&error));
                Err(error)
            }
            JobOutcome::Cancelled => {
                self.append_job_entry(&record, "cancelled", None, None);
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
    let mut recovered = 0usize;
    for (_job_id, mut data) in latest {
        let status = data.get("status").and_then(Value::as_str).unwrap_or("");
        if matches!(status, "started" | "pending" | "running") {
            data["status"] = Value::String("cancelled".to_string());
            data["reason"] = Value::String("resumed".to_string());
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
    Completed(Message),
    Failed(String),
    Cancelled,
}

async fn collect_completion(provider: Arc<dyn ModelProvider>, request: ModelRequest) -> JobOutcome {
    let mut stream = provider.stream(request);
    while let Some(event) = stream.next().await {
        match event {
            ModelEvent::Message(message) => return JobOutcome::Completed(message),
            ModelEvent::Error(error) => return JobOutcome::Failed(error.message),
            _ => {}
        }
    }
    JobOutcome::Failed("model job stream ended without a terminal message".to_string())
}
