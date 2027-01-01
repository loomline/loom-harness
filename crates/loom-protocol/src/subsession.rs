//! Domain-agnostic subsession lifecycle descriptors shared across protocol
//! hosts, clients, and frontends.

use serde::{Deserialize, Serialize};

use crate::events::SessionUsageSummary;

/// Lifecycle state of a child/subsession managed by a host.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum SubsessionState {
    /// Actively executing a turn or background work.
    Running,
    /// Completed its last turn and retains context; wakeable by authorized input.
    Idle,
    /// Temporarily halted (for example quota exhaustion); see `pause_reason`.
    Paused,
    /// Ended with an error; resumable until killed.
    Failed,
    /// Ended due to timeout; resumable until killed.
    TimedOut,
    /// Interrupted mid-turn; resumable until killed.
    Interrupted,
    /// Permanently terminated and read-only.
    Killed,
}

impl SubsessionState {
    /// True when the subsession is permanently terminated and rejects mutations.
    pub fn is_killed(&self) -> bool {
        matches!(self, Self::Killed)
    }
}

/// Coarse execution phase of a subsession invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum SubsessionPhase {
    Starting,
    Running,
    Returning,
    Finished,
}

/// Host-published metadata describing one child session in snapshots, events,
/// and `session/list` entries.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubsessionDescriptor {
    pub child_session_id: String,
    pub parent_session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_session_id: Option<String>,
    pub label: String,
    #[serde(default)]
    pub description: String,
    pub state: SubsessionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    pub phase: SubsessionPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_use_id: Option<String>,
    #[serde(default)]
    pub pending_approvals: usize,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depth: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SessionUsageSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_activity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
