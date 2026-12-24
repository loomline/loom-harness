use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use loom_core::error::LoomError;

use crate::definition::SubagentDefinition;
use crate::manifest::ChildContextManifest;

fn default_child_depth() -> usize {
    1
}

/// How a child session's transcript begins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildSessionMode {
    /// Empty transcript, only the child's own prompt.
    Fresh,
}

/// Request to create a child session from a parent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildSessionSpec {
    pub parent_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_entry_id: Option<String>,
    pub mode: ChildSessionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Resolved definition pinned at spawn time.
    pub definition: SubagentDefinition,
    /// Depth of the child being spawned (root agent is 0, direct child is 1).
    #[serde(default = "default_child_depth")]
    pub depth: usize,
    /// Optional structured context manifest authorizing specific parent
    /// context handles and narrowing child return budgets.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_manifest: Option<ChildContextManifest>,
}

impl ChildSessionSpec {
    pub fn new(parent_session_id: impl Into<String>, mode: ChildSessionMode) -> Self {
        Self {
            parent_session_id: parent_session_id.into(),
            parent_entry_id: None,
            mode,
            name: None,
            definition: SubagentDefinition::named("subagent"),
            depth: default_child_depth(),
            context_manifest: None,
        }
    }

    pub fn with_parent_entry(mut self, entry_id: impl Into<String>) -> Self {
        self.parent_entry_id = Some(entry_id.into());
        self
    }

    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    pub fn with_definition(mut self, definition: SubagentDefinition) -> Self {
        self.definition = definition;
        self
    }

    pub fn with_depth(mut self, depth: usize) -> Self {
        self.depth = depth;
        self
    }

    pub fn with_context_manifest(mut self, manifest: ChildContextManifest) -> Self {
        self.context_manifest = Some(manifest);
        self
    }
}

/// Result of spawning a child session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChildSessionHandle {
    pub child_session_id: String,
    pub mode: ChildSessionMode,
}

/// Durable parent-child link persisted alongside sessions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParentChildRecord {
    pub parent_session_id: String,
    pub child_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_entry_id: Option<String>,
    pub mode: ChildSessionMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
}

impl ParentChildRecord {
    pub fn from_spec(spec: &ChildSessionSpec, child_session_id: impl Into<String>) -> Self {
        let definition = {
            let name = spec.definition.name.trim();
            (!name.is_empty()).then(|| spec.definition.name.clone())
        };
        Self {
            parent_session_id: spec.parent_session_id.clone(),
            child_session_id: child_session_id.into(),
            parent_entry_id: spec.parent_entry_id.clone(),
            mode: spec.mode,
            name: spec.name.clone(),
            definition,
        }
    }
}

/// Lifecycle notifications emitted for a sub-agent run. `Completed` and
/// `Failed` are terminal; a launcher emits exactly one of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SubAgentEvent {
    Started {
        child_session_id: String,
        mode: ChildSessionMode,
    },
    Message {
        from: String,
        to: String,
        #[serde(default)]
        content: Value,
    },
    Completed {
        child_session_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    Failed {
        child_session_id: String,
        error: String,
    },
}

impl SubAgentEvent {
    pub fn started(child_session_id: impl Into<String>, mode: ChildSessionMode) -> Self {
        Self::Started {
            child_session_id: child_session_id.into(),
            mode,
        }
    }

    pub fn message(from: impl Into<String>, to: impl Into<String>, content: Value) -> Self {
        Self::Message {
            from: from.into(),
            to: to.into(),
            content,
        }
    }

    pub fn completed(child_session_id: impl Into<String>, summary: Option<String>) -> Self {
        Self::Completed {
            child_session_id: child_session_id.into(),
            summary,
        }
    }

    pub fn failed(child_session_id: impl Into<String>, error: impl Into<String>) -> Self {
        Self::Failed {
            child_session_id: child_session_id.into(),
            error: error.into(),
        }
    }
}

/// Spawns child sessions; apps implement against persistent session storage.
#[async_trait]
pub trait ChildSessionLauncher: Send + Sync {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError>;

    /// Clean up a child session that was launched but could not be admitted,
    /// such as one whose launch raced shutdown or collided with an existing
    /// child id. Hosts that create resources on spawn should remove them here.
    async fn abort_child(&self, _child_session_id: &str) -> Result<(), LoomError> {
        Ok(())
    }
}

/// Category of a background child notification delivered to a parent host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildNotificationKind {
    Completed,
    Failed,
    Stopped,
    Message,
}

/// Parent-facing summary of a background child run's terminal state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ChildNotification {
    pub child_session_id: String,
    pub kind: ChildNotificationKind,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_summary: Option<String>,
}

/// Sink the host installs to receive background child notifications.
pub type ChildNotificationSink = Arc<dyn Fn(ChildNotification) + Send + Sync>;

/// Reason a child session entered [`ChildState::Paused`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PauseReason {
    QuotaExhausted,
}

/// Lifecycle state of a child session tracked by the runtime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildState {
    Running,
    Idle,
    Paused { reason: PauseReason },
    Failed,
    TimedOut,
    Interrupted,
    Killed,
}

impl ChildState {
    pub fn is_running(self) -> bool {
        matches!(self, Self::Running)
    }

    pub fn is_killed(self) -> bool {
        matches!(self, Self::Killed)
    }

    pub fn is_wakeable(self) -> bool {
        !matches!(self, Self::Killed)
    }

    pub fn is_paused_quota(self) -> bool {
        matches!(
            self,
            Self::Paused {
                reason: PauseReason::QuotaExhausted
            }
        )
    }

    pub fn pause_reason(self) -> Option<PauseReason> {
        match self {
            Self::Paused { reason } => Some(reason),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Idle => "idle",
            Self::Paused { .. } => "paused",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::Interrupted => "interrupted",
            Self::Killed => "killed",
        }
    }
}

/// Fine-grained execution phase exposed alongside [`ChildState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChildPhase {
    Starting,
    Running,
    Returning,
    Finished,
}

/// How `stop_subagent` terminates a child session and its subtree.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopMode {
    #[default]
    Kill,
    Interrupt,
}

/// Status snapshot for a tracked child session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ChildStatus {
    pub child_session_id: String,
    pub state: ChildState,
    pub phase: ChildPhase,
}

/// Summary of a tracked child session returned by listing tools and runtime
/// inspection helpers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ChildSummary {
    pub child_session_id: String,
    pub parent_session_id: String,
    pub state: ChildState,
    pub phase: ChildPhase,
    pub depth: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// Host-provided detached task execution.
///
/// The framework stays executor-agnostic; hosts hand over a spawner (for
/// example a tokio runtime spawner) that drives the supplied `Send + 'static`
/// future independently of the caller.
pub trait TaskSpawner: Send + Sync {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>);
}
