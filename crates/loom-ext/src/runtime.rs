//! Runtime contracts for goal-capable extensions: execution scope, host
//! mediated input requests, auxiliary model jobs, and durable extension state
//! reads.

use std::collections::BTreeMap;

use loom_core::{AgentInput, ErrorKind, LoomError, Message};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::capability::MODEL_CALL;
use crate::context::ExtensionContext;
use crate::event::Generation;

/// Whether an execution scope belongs to the root agent or a child subagent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    #[default]
    Main,
    Subagent,
}

/// Summary of in-flight background work relevant to settled-idle decisions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct BackgroundWorkSummary {
    #[serde(default)]
    pub active: usize,
    #[serde(default)]
    pub queued: usize,
}

/// Identity and runtime context for an extension callback or event. Hosts
/// build one per session/agent and attach it to extension contexts.
///
/// Generic identity fields live here; host- or application-specific state
/// belongs in [`ExecutionScope::host`] under host-chosen keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecutionScope {
    pub session_id: String,
    pub agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub agent_kind: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    #[serde(default)]
    pub background_work: BackgroundWorkSummary,
    /// Host-defined metadata exposed to extensions as generic key/value data.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host: BTreeMap<String, Value>,
}

impl ExecutionScope {
    /// Looks up one host metadata value.
    pub fn host_value(&self, key: &str) -> Option<&Value> {
        self.host.get(key)
    }

    /// Looks up one string-valued host metadata entry.
    pub fn host_str(&self, key: &str) -> Option<&str> {
        self.host_value(key).and_then(Value::as_str)
    }

    /// Looks up one boolean-valued host metadata entry.
    pub fn host_bool(&self, key: &str) -> Option<bool> {
        self.host_value(key).and_then(Value::as_bool)
    }

    /// Inserts one host metadata entry.
    pub fn insert_host(&mut self, key: impl Into<String>, value: impl Into<Value>) {
        self.host.insert(key.into(), value.into());
    }

    /// Builder variant of [`Self::insert_host`].
    pub fn with_host(mut self, key: impl Into<String>, value: impl Into<Value>) -> Self {
        self.insert_host(key, value);
        self
    }
}

/// Scope carried by extension lifecycle events.
pub type EventScope = ExecutionScope;

/// How the host should admit a runtime input request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputDelivery {
    StartIfIdle,
    Steer,
    Queue,
}

/// Whether an input is visible to clients and transcripts or only the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputVisibility {
    #[default]
    User,
    ModelOnly,
}

/// Extension-initiated runtime input. The host owns admission, source
/// stamping, idempotency, and turn submission.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RuntimeInputRequest {
    pub source: String,
    pub trigger: String,
    pub delivery: InputDelivery,
    #[serde(default)]
    pub visibility: InputVisibility,
    pub idempotency_key: String,
    pub input: AgentInput,
}

impl RuntimeInputRequest {
    pub fn new(
        trigger: impl Into<String>,
        delivery: InputDelivery,
        idempotency_key: impl Into<String>,
        input: AgentInput,
    ) -> Self {
        Self {
            source: String::new(),
            trigger: trigger.into(),
            delivery,
            visibility: InputVisibility::User,
            idempotency_key: idempotency_key.into(),
            input,
        }
    }

    pub fn with_visibility(mut self, visibility: InputVisibility) -> Self {
        self.visibility = visibility;
        self
    }
}

/// Admission result emitted as an extension input result event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputOutcome {
    Started,
    Queued,
    Refused,
}

/// Stable structured refusal codes for runtime input admission.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputRefusal {
    Busy,
    NoActiveTurn,
    TurnNotSteerable,
    PendingUserInput,
    BackgroundWork,
    Interrupted,
    Disabled,
    ConfigLimit,
    AdmissionLimit,
    Duplicate,
    Cancelled,
    CapabilityDenied,
    InvalidInput,
    /// Host-defined refusal carrying a stable code and human-readable message.
    Host {
        code: String,
        message: String,
    },
}

/// Request for a host-owned, tool-less auxiliary model completion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelCompleteRequest {
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

/// Lifecycle status of a host-owned extension job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Started,
    Completed,
    Failed,
    Cancelled,
}

/// Host-tracked metadata for one extension job.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JobInfo {
    pub job_id: String,
    pub extension_id: String,
    pub generation: Generation,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub purpose: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    pub status: JobStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<LoomError>,
}

/// Terminal status of an auxiliary model job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelJobStatus {
    Completed,
    Failed,
    Cancelled,
}

/// Severity of a replayable extension state status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionStateLevel {
    Info,
    Warning,
    Error,
    Success,
}

/// Optional status attached to an extension state entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionStateStatus {
    pub text: String,
    pub level: ExtensionStateLevel,
}

/// Which session projections an extension content entry is visible to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtensionContentVisibility {
    ModelOnly,
    UserOnly,
    #[default]
    Both,
}

/// One bookmark on the session's active branch path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionBookmarkInfo {
    pub entry_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// Entry returned by extension-scoped session reads.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExtensionReadEntry {
    Custom {
        entry_id: String,
        namespace: String,
        data: Value,
    },
    State {
        entry_id: String,
        key: String,
        revision: u64,
        value: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ExtensionStateStatus>,
    },
    Content {
        entry_id: String,
        custom_type: String,
        visibility: ExtensionContentVisibility,
        provenance: loom_core::MessageProvenance,
        content: Vec<loom_core::ContentBlock>,
    },
}

/// Host sink for extension runtime input requests.
pub trait RuntimeInputSink: Send + Sync {
    fn request_input(
        &self,
        extension_id: &str,
        generation: Generation,
        request: RuntimeInputRequest,
    ) -> Result<String, LoomError>;
    fn flush(&self) {}
}

/// Host sink for asynchronous auxiliary model completion jobs.
pub trait ModelJobSink: Send + Sync {
    fn submit_model_complete(
        &self,
        extension_id: &str,
        generation: Generation,
        request: ModelCompleteRequest,
    ) -> Result<String, LoomError>;
    fn cancel_job(
        &self,
        extension_id: &str,
        generation: Generation,
        job_id: &str,
    ) -> Result<bool, LoomError>;

    fn job_status(
        &self,
        _extension_id: &str,
        _generation: Generation,
        _job_id: &str,
    ) -> Result<Option<JobInfo>, LoomError> {
        Ok(None)
    }

    fn list_jobs(
        &self,
        _extension_id: &str,
        _generation: Generation,
    ) -> Result<Vec<JobInfo>, LoomError> {
        Ok(Vec::new())
    }
}

impl ExtensionContext {
    fn require_model_job_sink(&self) -> Result<std::sync::Arc<dyn ModelJobSink>, LoomError> {
        self.model_job_sink().ok_or_else(|| {
            LoomError::new(
                ErrorKind::Config,
                format!("extension `{}` has no model job sink", self.extension_id()),
            )
        })
    }

    /// Looks up host-tracked metadata for one job submitted by this extension.
    pub fn job_status(&self, job_id: &str) -> Result<Option<JobInfo>, LoomError> {
        self.capabilities().require(MODEL_CALL)?;
        self.ensure_current()?;
        if job_id.is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "job id must not be empty",
            ));
        }
        let sink = self.require_model_job_sink()?;
        sink.job_status(self.extension_id().as_str(), self.generation(), job_id)
    }

    /// Lists host-tracked jobs submitted by this extension.
    pub fn list_jobs(&self) -> Result<Vec<JobInfo>, LoomError> {
        self.capabilities().require(MODEL_CALL)?;
        self.ensure_current()?;
        let sink = self.require_model_job_sink()?;
        sink.list_jobs(self.extension_id().as_str(), self.generation())
    }
}
