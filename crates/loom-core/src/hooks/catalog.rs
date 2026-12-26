use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::AgentEndReason;
use crate::message::Message;

/// Default per-handler timeout budget for `Notify` dispatches (`docs/hooks.md` §7).
pub(crate) const NOTIFY_DEFAULT_TIMEOUT: Duration = Duration::from_secs(5);

/// Dispatch semantics declared by each closed [`HookPoint`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookDispatchKind {
    Notify,
    Transform,
    Gate,
    Claim,
    Around,
}

/// Failure policy declared by each closed [`HookPoint`].
///
/// Per C7: `Notify` is `FailOpen`; `Transform`, `Gate`, and `Claim` default to
/// `FailClosed`, except the explicit liveness/fallback boundary points
/// `TurnEnd`, `RunBeforeSettle`, and `CompactSummary`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HookFailurePolicy {
    FailClosed,
    FailOpen,
}

/// Closed catalog of hook points across the harness lifecycle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum HookPoint {
    #[serde(rename = "input.transform")]
    InputTransform,
    #[serde(rename = "input.claim")]
    InputClaim,
    #[serde(rename = "run.start")]
    RunStart,
    #[serde(rename = "run.before_settle")]
    RunBeforeSettle,
    #[serde(rename = "run.settled")]
    RunSettled,
    #[serde(rename = "run.end")]
    RunEnd,
    #[serde(rename = "turn.start")]
    TurnStart,
    #[serde(rename = "turn.end")]
    TurnEnd,
    #[serde(rename = "prompt.assemble")]
    PromptAssemble,
    #[serde(rename = "context.transform")]
    ContextTransform,
    #[serde(rename = "context.inject")]
    ContextInject,
    #[serde(rename = "model.convert")]
    ModelConvert,
    #[serde(rename = "model.select")]
    ModelSelect,
    #[serde(rename = "model.thinking")]
    ModelThinking,
    #[serde(rename = "model.headers")]
    ModelHeaders,
    #[serde(rename = "model.request")]
    ModelRequest,
    #[serde(rename = "model.response")]
    ModelResponse,
    #[serde(rename = "model.call_start")]
    ModelCallStart,
    #[serde(rename = "model.call_end")]
    ModelCallEnd,
    #[serde(rename = "model.attempt_start")]
    ModelAttemptStart,
    #[serde(rename = "model.attempt_end")]
    ModelAttemptEnd,
    #[serde(rename = "tool.loadout")]
    ToolLoadout,
    #[serde(rename = "tool.before")]
    ToolBefore,
    #[serde(rename = "tool.after")]
    ToolAfter,
    #[serde(rename = "tool.progress")]
    ToolProgress,
    #[serde(rename = "tool.start")]
    ToolStart,
    #[serde(rename = "tool.end")]
    ToolEnd,
    #[serde(rename = "compact.before")]
    CompactBefore,
    #[serde(rename = "compact.summary")]
    CompactSummary,
    #[serde(rename = "compact.after")]
    CompactAfter,
    #[serde(rename = "compact.failed")]
    CompactFailed,
    #[serde(rename = "session.before_switch")]
    SessionBeforeSwitch,
    #[serde(rename = "session.before_fork")]
    SessionBeforeFork,
    #[serde(rename = "session.before_tree")]
    SessionBeforeTree,
    #[serde(rename = "session.start")]
    SessionStart,
    #[serde(rename = "session.shutdown")]
    SessionShutdown,
    #[serde(rename = "subagent.spawned")]
    SubagentSpawned,
    #[serde(rename = "subagent.progress")]
    SubagentProgress,
    #[serde(rename = "subagent.ended")]
    SubagentEnded,
    #[serde(rename = "task.spawned")]
    TaskSpawned,
    #[serde(rename = "task.progress")]
    TaskProgress,
    #[serde(rename = "task.ended")]
    TaskEnded,
    #[serde(rename = "custom.emit")]
    CustomEmit,
}

impl HookPoint {
    pub const ALL: &[Self] = &[
        Self::InputTransform,
        Self::InputClaim,
        Self::RunStart,
        Self::RunBeforeSettle,
        Self::RunSettled,
        Self::RunEnd,
        Self::TurnStart,
        Self::TurnEnd,
        Self::PromptAssemble,
        Self::ContextTransform,
        Self::ContextInject,
        Self::ModelConvert,
        Self::ModelSelect,
        Self::ModelThinking,
        Self::ModelHeaders,
        Self::ModelRequest,
        Self::ModelResponse,
        Self::ModelCallStart,
        Self::ModelCallEnd,
        Self::ModelAttemptStart,
        Self::ModelAttemptEnd,
        Self::ToolLoadout,
        Self::ToolBefore,
        Self::ToolAfter,
        Self::ToolProgress,
        Self::ToolStart,
        Self::ToolEnd,
        Self::CompactBefore,
        Self::CompactSummary,
        Self::CompactAfter,
        Self::CompactFailed,
        Self::SessionBeforeSwitch,
        Self::SessionBeforeFork,
        Self::SessionBeforeTree,
        Self::SessionStart,
        Self::SessionShutdown,
        Self::SubagentSpawned,
        Self::SubagentProgress,
        Self::SubagentEnded,
        Self::TaskSpawned,
        Self::TaskProgress,
        Self::TaskEnded,
        Self::CustomEmit,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InputTransform => "input.transform",
            Self::InputClaim => "input.claim",
            Self::RunStart => "run.start",
            Self::RunBeforeSettle => "run.before_settle",
            Self::RunSettled => "run.settled",
            Self::RunEnd => "run.end",
            Self::TurnStart => "turn.start",
            Self::TurnEnd => "turn.end",
            Self::PromptAssemble => "prompt.assemble",
            Self::ContextTransform => "context.transform",
            Self::ContextInject => "context.inject",
            Self::ModelConvert => "model.convert",
            Self::ModelSelect => "model.select",
            Self::ModelThinking => "model.thinking",
            Self::ModelHeaders => "model.headers",
            Self::ModelRequest => "model.request",
            Self::ModelResponse => "model.response",
            Self::ModelCallStart => "model.call_start",
            Self::ModelCallEnd => "model.call_end",
            Self::ModelAttemptStart => "model.attempt_start",
            Self::ModelAttemptEnd => "model.attempt_end",
            Self::ToolLoadout => "tool.loadout",
            Self::ToolBefore => "tool.before",
            Self::ToolAfter => "tool.after",
            Self::ToolProgress => "tool.progress",
            Self::ToolStart => "tool.start",
            Self::ToolEnd => "tool.end",
            Self::CompactBefore => "compact.before",
            Self::CompactSummary => "compact.summary",
            Self::CompactAfter => "compact.after",
            Self::CompactFailed => "compact.failed",
            Self::SessionBeforeSwitch => "session.before_switch",
            Self::SessionBeforeFork => "session.before_fork",
            Self::SessionBeforeTree => "session.before_tree",
            Self::SessionStart => "session.start",
            Self::SessionShutdown => "session.shutdown",
            Self::SubagentSpawned => "subagent.spawned",
            Self::SubagentProgress => "subagent.progress",
            Self::SubagentEnded => "subagent.ended",
            Self::TaskSpawned => "task.spawned",
            Self::TaskProgress => "task.progress",
            Self::TaskEnded => "task.ended",
            Self::CustomEmit => "custom.emit",
        }
    }

    pub const fn dispatch_kind(self) -> HookDispatchKind {
        match self {
            Self::RunStart
            | Self::RunSettled
            | Self::RunEnd
            | Self::TurnStart
            | Self::ModelCallStart
            | Self::ModelCallEnd
            | Self::ModelAttemptStart
            | Self::ModelAttemptEnd
            | Self::ToolProgress
            | Self::ToolStart
            | Self::ToolEnd
            | Self::CompactAfter
            | Self::CompactFailed
            | Self::SessionStart
            | Self::SessionShutdown
            | Self::SubagentSpawned
            | Self::SubagentProgress
            | Self::SubagentEnded
            | Self::TaskSpawned
            | Self::TaskProgress
            | Self::TaskEnded
            | Self::CustomEmit => HookDispatchKind::Notify,

            Self::InputTransform
            | Self::TurnEnd
            | Self::PromptAssemble
            | Self::ContextTransform
            | Self::ContextInject
            | Self::ModelConvert
            | Self::ModelHeaders
            | Self::ModelResponse
            | Self::ToolLoadout
            | Self::ToolAfter => HookDispatchKind::Transform,

            Self::ModelSelect
            | Self::ModelThinking
            | Self::ModelRequest
            | Self::ToolBefore
            | Self::CompactBefore
            | Self::SessionBeforeSwitch
            | Self::SessionBeforeFork
            | Self::SessionBeforeTree => HookDispatchKind::Gate,

            Self::InputClaim | Self::RunBeforeSettle | Self::CompactSummary => {
                HookDispatchKind::Claim
            }
        }
    }

    /// Declared failure policy for this hook point.
    ///
    /// `Notify` is always `FailOpen`. `TurnEnd`, `RunBeforeSettle`, and
    /// `CompactSummary` are explicit point-contract `FailOpen` exceptions for
    /// liveness and summarizer fallback. All `Gate` and remaining
    /// `Transform`/`Claim` points fail closed.
    pub const fn failure_policy(self) -> HookFailurePolicy {
        match self.dispatch_kind() {
            HookDispatchKind::Notify => HookFailurePolicy::FailOpen,
            HookDispatchKind::Transform | HookDispatchKind::Claim => match self {
                Self::TurnEnd | Self::RunBeforeSettle | Self::CompactSummary => {
                    HookFailurePolicy::FailOpen
                }
                _ => HookFailurePolicy::FailClosed,
            },
            HookDispatchKind::Gate | HookDispatchKind::Around => HookFailurePolicy::FailClosed,
        }
    }

    /// Whether consecutive failures/timeouts on this point may quarantine a
    /// registration. Security gates and fail-closed points never quarantine.
    pub const fn is_quarantine_eligible(self) -> bool {
        matches!(self.failure_policy(), HookFailurePolicy::FailOpen)
    }

    /// Domain default per-handler timeout budget.
    pub const fn default_timeout(self) -> Duration {
        match self {
            Self::SessionShutdown => Duration::from_secs(2),
            Self::ToolBefore | Self::ToolAfter => Duration::from_secs(15),
            Self::ModelSelect
            | Self::ModelThinking
            | Self::ModelHeaders
            | Self::ModelRequest
            | Self::ModelResponse
            | Self::ModelConvert => Duration::from_secs(30),
            _ if matches!(self.dispatch_kind(), HookDispatchKind::Notify) => NOTIFY_DEFAULT_TIMEOUT,
            _ => Duration::from_secs(15),
        }
    }
}

/// Lifecycle notification delivered to hooks via [`HookRegistry::emit`].
/// Notifications are `Notify` / `FailOpen` and never intercept control flow.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HookEvent {
    AgentStart,
    TurnStart {
        turn: usize,
    },
    TurnEnd {
        turn: usize,
    },
    AgentEnd {
        reason: AgentEndReason,
    },
    RunSettled {
        reason: AgentEndReason,
    },
    ModelCallStart {
        model: String,
    },
    ModelCallEnd {
        message: Message,
    },
    ModelAttemptStart {
        model: String,
        model_call_id: String,
        attempt: u32,
    },
    ModelAttemptEnd {
        model: String,
        model_call_id: String,
        attempt: u32,
        adopted: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    ToolCallStart {
        tool_call_id: String,
        tool_name: String,
        arguments: Value,
    },
    ToolProgress {
        tool_call_id: String,
        tool_name: String,
        update: Value,
    },
    ToolCallEnd {
        tool_call_id: String,
        tool_name: String,
        is_error: bool,
    },
    SystemPromptAssembled {
        prompt: String,
    },
    CompactAfter {
        summary_len: usize,
    },
    CompactFailed {
        error: String,
    },
    SubagentSpawned {
        child_session_id: String,
    },
    SubagentProgress {
        child_session_id: String,
        detail: Value,
    },
    SubagentEnded {
        child_session_id: String,
        status: String,
    },
    TaskSpawned {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        task_id: String,
    },
    TaskProgress {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        task_id: String,
        detail: Value,
    },
    TaskEnded {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        task_id: String,
        status: String,
    },
    Custom {
        name: String,
        payload: Value,
    },
}

impl HookEvent {
    /// Catalog point associated with this notification for capability filtering
    /// and audit attribution.
    ///
    /// Notifications such as [`Self::SystemPromptAssembled`] and
    /// [`Self::TurnEnd`] share a catalog point with a `Transform` hook for
    /// capability attribution, while notification dispatch itself always uses
    /// [`HookDispatchKind::Notify`] and [`HookFailurePolicy::FailOpen`].
    pub const fn point(&self) -> HookPoint {
        match self {
            Self::AgentStart => HookPoint::RunStart,
            Self::TurnStart { .. } => HookPoint::TurnStart,
            Self::TurnEnd { .. } => HookPoint::TurnEnd,
            Self::AgentEnd { .. } => HookPoint::RunEnd,
            Self::RunSettled { .. } => HookPoint::RunSettled,
            Self::ModelCallStart { .. } => HookPoint::ModelCallStart,
            Self::ModelCallEnd { .. } => HookPoint::ModelCallEnd,
            Self::ModelAttemptStart { .. } => HookPoint::ModelAttemptStart,
            Self::ModelAttemptEnd { .. } => HookPoint::ModelAttemptEnd,
            Self::ToolCallStart { .. } => HookPoint::ToolStart,
            Self::ToolProgress { .. } => HookPoint::ToolProgress,
            Self::ToolCallEnd { .. } => HookPoint::ToolEnd,
            Self::SystemPromptAssembled { .. } => HookPoint::PromptAssemble,
            Self::CompactAfter { .. } => HookPoint::CompactAfter,
            Self::CompactFailed { .. } => HookPoint::CompactFailed,
            Self::SubagentSpawned { .. } => HookPoint::SubagentSpawned,
            Self::SubagentProgress { .. } => HookPoint::SubagentProgress,
            Self::SubagentEnded { .. } => HookPoint::SubagentEnded,
            Self::TaskSpawned { .. } => HookPoint::TaskSpawned,
            Self::TaskProgress { .. } => HookPoint::TaskProgress,
            Self::TaskEnded { .. } => HookPoint::TaskEnded,
            Self::Custom { .. } => HookPoint::CustomEmit,
        }
    }

    /// Canonical snake_case wire name of this lifecycle notification event.
    pub const fn event_name(&self) -> &'static str {
        match self {
            Self::AgentStart => "agent_start",
            Self::TurnStart { .. } => "turn_start",
            Self::TurnEnd { .. } => "turn_end",
            Self::AgentEnd { .. } => "agent_end",
            Self::RunSettled { .. } => "run_settled",
            Self::ModelCallStart { .. } => "model_call_start",
            Self::ModelCallEnd { .. } => "model_call_end",
            Self::ModelAttemptStart { .. } => "model_attempt_start",
            Self::ModelAttemptEnd { .. } => "model_attempt_end",
            Self::ToolCallStart { .. } => "tool_call_start",
            Self::ToolProgress { .. } => "tool_progress",
            Self::ToolCallEnd { .. } => "tool_call_end",
            Self::SystemPromptAssembled { .. } => "system_prompt_assembled",
            Self::CompactAfter { .. } => "compact_after",
            Self::CompactFailed { .. } => "compact_failed",
            Self::SubagentSpawned { .. } => "subagent_spawned",
            Self::SubagentProgress { .. } => "subagent_progress",
            Self::SubagentEnded { .. } => "subagent_ended",
            Self::TaskSpawned { .. } => "task_spawned",
            Self::TaskProgress { .. } => "task_progress",
            Self::TaskEnded { .. } => "task_ended",
            Self::Custom { .. } => "custom",
        }
    }

    /// Dispatch semantics for lifecycle notifications (`Notify` unconditionally).
    pub const fn dispatch_kind(&self) -> HookDispatchKind {
        HookDispatchKind::Notify
    }

    /// Failure policy for lifecycle notifications (`FailOpen` unconditionally).
    pub const fn failure_policy(&self) -> HookFailurePolicy {
        HookFailurePolicy::FailOpen
    }

    /// Default per-handler timeout budget for lifecycle notifications.
    pub const fn default_timeout(&self) -> Duration {
        NOTIFY_DEFAULT_TIMEOUT
    }
}
