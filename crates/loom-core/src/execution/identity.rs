use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::event::AgentEvent;

/// Monotonic session-wide commit sequence number.
///
/// Used as the shared optimistic-concurrency revision across state deltas,
/// protocol snapshots, and canonical session log commits.
#[derive(
    Copy, Clone, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct CommitSeq(pub u64);

impl CommitSeq {
    pub const ZERO: Self = Self(0);

    pub const fn new(value: u64) -> Self {
        Self(value)
    }

    pub const fn as_u64(self) -> u64 {
        self.0
    }

    pub const fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }
}

impl From<u64> for CommitSeq {
    fn from(value: u64) -> Self {
        Self(value)
    }
}

impl fmt::Display for CommitSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

/// Describes why an invocation was started. Triggers are labels and policy
/// inputs, never client-supplied authorization claims.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionTrigger {
    UserInput,
    Steer,
    ExtensionCommand,
    ManualCompaction,
    ExtensionJob,
    BackgroundWake,
    Subagent,
    Custom(String),
}

/// Category of a logical operation within an invocation.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperationKind {
    Tool,
    NestedTool,
    Command,
    ExtensionCallback,
    Compaction,
    WebSearch,
    Custom(String),
}

/// Stable execution identity carried through loops, operations, events, and
/// wire envelopes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct ExecutionRef {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
    pub agent_id: String,
    pub invocation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_operation_id: Option<String>,
}

impl ExecutionRef {
    pub fn new(
        session_id: impl Into<String>,
        agent_id: impl Into<String>,
        invocation_id: impl Into<String>,
    ) -> Self {
        Self {
            session_id: session_id.into(),
            branch_id: None,
            agent_id: agent_id.into(),
            invocation_id: invocation_id.into(),
            operation_id: None,
            parent_operation_id: None,
        }
    }

    pub fn with_branch(mut self, branch_id: Option<impl Into<String>>) -> Self {
        self.branch_id = branch_id.map(Into::into);
        self
    }

    /// Derive a reference for a direct operation within this invocation.
    pub fn for_operation(&self, operation_id: impl Into<String>) -> Self {
        Self {
            session_id: self.session_id.clone(),
            branch_id: self.branch_id.clone(),
            agent_id: self.agent_id.clone(),
            invocation_id: self.invocation_id.clone(),
            operation_id: Some(operation_id.into()),
            parent_operation_id: None,
        }
    }

    /// Derive a reference for a nested operation parented to this reference's
    /// current `operation_id` (if any).
    pub fn for_nested_operation(&self, operation_id: impl Into<String>) -> Self {
        Self {
            session_id: self.session_id.clone(),
            branch_id: self.branch_id.clone(),
            agent_id: self.agent_id.clone(),
            invocation_id: self.invocation_id.clone(),
            operation_id: Some(operation_id.into()),
            parent_operation_id: self.operation_id.clone(),
        }
    }
}

/// Position within an invocation lifecycle. Distinguishes logical calls from
/// physical retry/resume attempts.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ExecutionFrame {
    #[default]
    Invocation,
    Step {
        index: u32,
    },
    ModelCall {
        model_call_id: String,
    },
    ModelAttempt {
        model_call_id: String,
        attempt: u32,
    },
    Operation {
        kind: OperationKind,
        attempt: u32,
    },
}

/// Full lineage identity for one input-to-response invocation cycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvocationIdentity {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
    pub agent_id: String,
    pub invocation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_invocation_id: Option<String>,
    pub root_invocation_id: String,
    pub trigger: ExecutionTrigger,
}

impl InvocationIdentity {
    pub fn root(
        session_id: impl Into<String>,
        agent_id: impl Into<String>,
        invocation_id: impl Into<String>,
        trigger: ExecutionTrigger,
    ) -> Self {
        let inv = invocation_id.into();
        Self {
            session_id: session_id.into(),
            branch_id: None,
            agent_id: agent_id.into(),
            root_invocation_id: inv.clone(),
            invocation_id: inv,
            parent_invocation_id: None,
            trigger,
        }
    }

    pub fn with_branch(mut self, branch_id: Option<impl Into<String>>) -> Self {
        self.branch_id = branch_id.map(Into::into);
        self
    }

    pub fn with_parent(
        mut self,
        parent_invocation_id: impl Into<String>,
        root_invocation_id: impl Into<String>,
    ) -> Self {
        self.parent_invocation_id = Some(parent_invocation_id.into());
        self.root_invocation_id = root_invocation_id.into();
        self
    }

    pub fn to_execution_ref(&self) -> ExecutionRef {
        ExecutionRef {
            session_id: self.session_id.clone(),
            branch_id: self.branch_id.clone(),
            agent_id: self.agent_id.clone(),
            invocation_id: self.invocation_id.clone(),
            operation_id: None,
            parent_operation_id: None,
        }
    }
}

/// Minimal propagation envelope permitted to cross process boundaries.
/// Never carries live services, cancellation tokens, state snapshots, or secrets.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ExecutionEnvelope {
    pub execution: ExecutionRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub traceparent: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub baggage: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<String>,
}

/// Host-internal envelope pairing an immutable [`AgentEvent`] with the exact
/// execution lineage and frame that emitted it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentEventEnvelope {
    pub execution: ExecutionRef,
    pub frame: ExecutionFrame,
    pub event: AgentEvent,
}
