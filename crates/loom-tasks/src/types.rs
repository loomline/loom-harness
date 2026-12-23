//! Domain-agnostic task identity, state machine, clocks, authority, and record types.

use std::collections::BTreeMap;
use std::fmt;

use loom_core::{ArtifactRef, ExecutionRef, LoomError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Opaque session-scoped task identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskId(pub String);

impl TaskId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn generate() -> Self {
        Self(format!("task-{}", uuid::Uuid::new_v4().simple()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TaskId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for TaskId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl From<String> for TaskId {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl From<&str> for TaskId {
    fn from(value: &str) -> Self {
        Self(value.to_string())
    }
}

/// Host-supplied opaque label classifying a task.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TaskKind(pub String);

impl TaskKind {
    pub fn new(kind: impl Into<String>) -> Self {
        Self(kind.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for TaskKind {
    fn default() -> Self {
        Self("generic".to_string())
    }
}

impl fmt::Display for TaskKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Completion details for a task that exited normally or with a status code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskExit {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

impl TaskExit {
    pub fn ok() -> Self {
        Self {
            code: Some(0),
            signal: None,
            summary: None,
        }
    }

    pub fn code(code: i32) -> Self {
        Self {
            code: Some(code),
            signal: None,
            summary: None,
        }
    }

    pub fn with_signal(mut self, signal: Option<i32>) -> Self {
        self.signal = signal;
        self
    }

    pub fn with_summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }
}

/// Structured failure information recorded when a task fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskError {
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl TaskError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            code: None,
        }
    }

    pub fn with_code(mut self, code: impl Into<String>) -> Self {
        self.code = Some(code.into());
        self
    }
}

/// Reason a task transitioned to [`TaskState::Cancelled`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskCancelReason {
    Requested,
    SessionShutdown,
    RegistryShutdown,
    BranchChanged,
    Evicted,
}

impl TaskCancelReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::SessionShutdown => "session_shutdown",
            Self::RegistryShutdown => "registry_shutdown",
            Self::BranchChanged => "branch_changed",
            Self::Evicted => "evicted",
        }
    }
}

/// Lifecycle state of a task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TaskState {
    Queued,
    Running,
    Exited(TaskExit),
    Failed(TaskError),
    Cancelled { reason: TaskCancelReason },
    TimedOut { kind: TaskTimeoutKind },
    Interrupted { reason: String },
}

/// Distinguishes idle timeout from wall-clock lifetime timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskTimeoutKind {
    Idle,
    Lifetime,
}

impl TaskState {
    /// True when the task can no longer transition or accept input.
    pub const fn is_terminal(&self) -> bool {
        !matches!(self, Self::Queued | Self::Running)
    }

    /// Short machine-readable status label used in hooks, summaries, and logs.
    pub const fn status_label(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Exited(_) => "exited",
            Self::Failed(_) => "failed",
            Self::Cancelled { .. } => "cancelled",
            Self::TimedOut { .. } => "timed_out",
            Self::Interrupted { .. } => "interrupted",
        }
    }
}

/// Non-secret authority descriptor captured at spawn time for later control
/// re-evaluation. Never stores credentials, live handles, or full policies.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LaunchAuthorityDescriptor {
    pub session_id: String,
    pub tool_name: String,
    pub argument_digest: String,
    pub policy_generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_root: Option<String>,
}

impl LaunchAuthorityDescriptor {
    pub fn new(
        session_id: impl Into<String>,
        tool_name: impl Into<String>,
        argument_digest: impl Into<String>,
        policy_generation: u64,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            tool_name: tool_name.into(),
            argument_digest: argument_digest.into(),
            policy_generation,
            grant_id: None,
            workspace_root: None,
        }
    }

    pub fn with_grant_id(mut self, grant_id: impl Into<String>) -> Self {
        self.grant_id = Some(grant_id.into());
        self
    }

    pub fn with_workspace_root(mut self, workspace_root: impl Into<String>) -> Self {
        self.workspace_root = Some(workspace_root.into());
        self
    }
}

/// Control operation evaluated against [`TaskControlAuthorizer`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskControlAction {
    SendInput { data_bytes: usize },
    Stop,
}

/// Optional host-supplied policy callback evaluated on every post-spawn
/// control operation (`send_input`, `stop`). Returning `Err` denies control
/// fail-closed.
pub trait TaskControlAuthorizer: Send + Sync {
    fn authorize(
        &self,
        caller_session_id: &str,
        record: &TaskRecord,
        action: &TaskControlAction,
    ) -> Result<(), LoomError>;
}

/// The five distinct clocks governing detached task execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskClocks {
    /// How long `spawn` waits for early completion before returning a running handle.
    pub spawn_yield_ms: u64,
    /// Default bounded wait window for `read_output` when `wait_ms` is omitted.
    pub default_wait_ms: u64,
    /// Optional idle timeout when no output bytes arrive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_ms: Option<u64>,
    /// Optional wall-clock maximum lifetime from task start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lifetime_ms: Option<u64>,
    /// How long terminal records remain readable before `prune_expired` removes them.
    pub retention_ttl_ms: u64,
}

impl Default for TaskClocks {
    fn default() -> Self {
        Self {
            spawn_yield_ms: 10_000,
            default_wait_ms: 5_000,
            idle_timeout_ms: None,
            max_lifetime_ms: None,
            retention_ttl_ms: 300_000,
        }
    }
}

/// Resource limits enforced by [`crate::TaskRegistry`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLimits {
    /// Per-task head + tail output buffer cap in bytes.
    pub output_buffer_bytes: usize,
    /// Maximum live (non-terminal) tasks per session.
    pub max_live_per_session: usize,
    /// Maximum retained terminal records per session.
    pub max_retained_per_session: usize,
    /// Minimum interval between `task.progress` hook emissions per task.
    pub progress_min_interval_ms: u64,
    /// Maximum characters allowed inline in a persisted `TaskNotification`.
    pub notification_max_chars: usize,
}

impl Default for TaskLimits {
    fn default() -> Self {
        Self {
            output_buffer_bytes: 64 * 1024,
            max_live_per_session: 64,
            max_retained_per_session: 64,
            progress_min_interval_ms: 250,
            notification_max_chars: 6_000,
        }
    }
}

/// Summary of output accounting stored in [`TaskRecord`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TaskOutputState {
    pub total_bytes: u64,
    pub omitted_bytes: u64,
    pub truncated: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_ref: Option<ArtifactRef>,
}

/// Session-scoped task record. Never holds live handles, cancellation tokens,
/// or secrets.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: TaskId,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_call_id: Option<String>,
    pub kind: TaskKind,
    pub label: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
    pub state: TaskState,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    pub clocks: TaskClocks,
    pub output: TaskOutputState,
    pub authority: LaunchAuthorityDescriptor,
    pub interactive: bool,
    pub notified: bool,
}

impl TaskRecord {
    pub fn summary(&self) -> TaskSummary {
        TaskSummary {
            id: self.id.clone(),
            session_id: self.session_id.clone(),
            kind: self.kind.clone(),
            label: self.label.clone(),
            state: self.state.clone(),
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
            finished_at_ms: self.finished_at_ms,
            total_bytes: self.output.total_bytes,
            interactive: self.interactive,
        }
    }
}

/// Compact view returned by [`crate::TaskRegistry::list`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskSummary {
    pub id: TaskId,
    pub session_id: String,
    pub kind: TaskKind,
    pub label: String,
    pub state: TaskState,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    pub total_bytes: u64,
    pub interactive: bool,
}

/// Result returned by [`crate::TaskRegistry::spawn`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskSnapshot {
    pub record: TaskRecord,
    pub output: String,
    pub next_cursor: u64,
    pub omitted_bytes: u64,
    pub truncated: bool,
}

/// Domain-agnostic launch specification handed to [`crate::TaskBackend::spawn`].
#[derive(Debug, Clone)]
pub struct TaskSpec {
    pub id: Option<TaskId>,
    pub session_id: String,
    pub branch_id: Option<String>,
    pub execution: Option<ExecutionRef>,
    pub origin_call_id: Option<String>,
    pub kind: TaskKind,
    pub label: String,
    pub payload: Value,
    pub metadata: BTreeMap<String, Value>,
    pub authority: LaunchAuthorityDescriptor,
    pub interactive: bool,
    pub clocks: Option<TaskClocks>,
}

impl TaskSpec {
    pub fn new(
        session_id: impl Into<String>,
        kind: impl Into<String>,
        label: impl Into<String>,
        payload: Value,
        authority: LaunchAuthorityDescriptor,
    ) -> Self {
        Self {
            id: None,
            session_id: session_id.into(),
            branch_id: None,
            execution: None,
            origin_call_id: None,
            kind: TaskKind::new(kind),
            label: label.into(),
            payload,
            metadata: BTreeMap::new(),
            authority,
            interactive: false,
            clocks: None,
        }
    }

    pub fn with_id(mut self, id: TaskId) -> Self {
        self.id = Some(id);
        self
    }

    pub fn with_branch_id(mut self, branch_id: impl Into<String>) -> Self {
        self.branch_id = Some(branch_id.into());
        self
    }

    pub fn with_execution(mut self, execution: ExecutionRef) -> Self {
        self.execution = Some(execution);
        self
    }

    pub fn with_origin_call_id(mut self, call_id: impl Into<String>) -> Self {
        self.origin_call_id = Some(call_id.into());
        self
    }

    pub fn with_metadata(mut self, key: impl Into<String>, value: Value) -> Self {
        self.metadata.insert(key.into(), value);
        self
    }

    pub fn with_interactive(mut self, interactive: bool) -> Self {
        self.interactive = interactive;
        self
    }

    pub fn with_clocks(mut self, clocks: TaskClocks) -> Self {
        self.clocks = Some(clocks);
        self
    }
}
