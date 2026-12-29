use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use loom_core::event::MessageDelta as CoreMessageDelta;
use loom_core::{
    AgentEndReason, ArtifactRef, CompactionOutcome, CompactionTrigger, ExecutionFrame,
    ExecutionRef, FailureRecord, InteractionResolution, LoomError, Message, PendingInteraction,
    RetryOutcome, Role, StopReason, ToolResult, Usage,
};

use crate::board::BoardPostDto;
use crate::subsession::SubsessionDescriptor;

/// Envelope of the single `session/event` notification. `seq` is the durable
/// per-session log sequence within `log_epoch`; transient events (see
/// [`SessionEvent::is_transient`]) carry the current durable sequence and do
/// not advance it. `timestamp` is Unix milliseconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionEventParams {
    pub session_id: String,
    /// Log epoch of the session event stream; changes when the session log is
    /// reset or recreated.
    #[serde(default)]
    pub log_epoch: u64,
    pub seq: u64,
    pub event_id: String,
    pub timestamp: u64,
    /// Stable execution correlation identity stamped by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<ExecutionRef>,
    /// Position within the invocation lifecycle stamped by the server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub frame: Option<ExecutionFrame>,
    pub event: SessionEvent,
}

/// Content-block-indexed streaming delta for `message_delta` events. Protocol
/// wire names differ from the core enum (`signature_delta` is exposed as
/// `thinking_signature_delta`), so the protocol owns its own copy.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum MessageDelta {
    TextDelta {
        index: usize,
        delta: String,
    },
    ThinkingDelta {
        index: usize,
        delta: String,
    },
    ThinkingSignatureDelta {
        index: usize,
        delta: String,
    },
    ToolCallStart {
        index: usize,
        id: String,
        name: String,
    },
    ToolCallArgsDelta {
        index: usize,
        delta: String,
    },
    BlockEnd {
        index: usize,
    },
}

impl From<CoreMessageDelta> for MessageDelta {
    fn from(delta: CoreMessageDelta) -> Self {
        match delta {
            CoreMessageDelta::TextDelta { index, delta } => {
                MessageDelta::TextDelta { index, delta }
            }
            CoreMessageDelta::ThinkingDelta { index, delta } => {
                MessageDelta::ThinkingDelta { index, delta }
            }
            CoreMessageDelta::SignatureDelta { index, delta } => {
                MessageDelta::ThinkingSignatureDelta { index, delta }
            }
            CoreMessageDelta::ToolCallStart { index, id, name } => {
                MessageDelta::ToolCallStart { index, id, name }
            }
            CoreMessageDelta::ToolCallArgsDelta { index, delta } => {
                MessageDelta::ToolCallArgsDelta { index, delta }
            }
            CoreMessageDelta::BlockEnd { index } => MessageDelta::BlockEnd { index },
        }
    }
}

/// Transient tool progress payload for `tool_update` events; never persisted or
/// replayed on resume.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolUpdate {
    StdoutDelta { delta: String },
    StderrDelta { delta: String },
    Progress { data: Value },
}

/// Reference to a stored full output when a terminal tool result was reduced
/// to head+tail previews on the wire.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TruncatedOutput {
    pub total_bytes: usize,
    #[serde(rename = "ref")]
    pub artifact_ref: ArtifactRef,
}

/// Prompt-side token usage against the active model context window.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ContextUsage {
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub context_window: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_prompt_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missed_cache_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_missed_cache_tokens: Option<u64>,
}

/// Snapshot of provider quota / rate-limit headers reported on the session.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct RateLimitSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_requests: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remaining_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_label: Option<String>,
}

/// Model-visible session metadata reported in snapshots and `state_changed`
/// events. Every field is optional so hosts without coding-agent concepts can
/// report only the metadata they support; `metadata` carries host-defined
/// values.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking_level: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limits: Option<RateLimitSnapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<FailureRecord>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, Value>,
}

/// Aggregate token usage and optional estimated cost for a session snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionUsageSummary {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_input_tokens: u64,
    #[serde(default)]
    pub cache_creation_input_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
}

pub use loom_ui_contract::{ExtensionStateLevel, ExtensionStateStatus};

/// Severity of a structured runtime or host diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticLevel {
    Info,
    Warning,
    Error,
}

/// Domain-agnostic diagnostic surfaced to clients via snapshots and live
/// `diagnostic` events. Entries are keyed for deduplication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiagnosticEntry {
    pub key: String,
    pub source: String,
    pub level: DiagnosticLevel,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remediation: Option<String>,
}

/// Latest folded value of one `(extension, key)` state pair on the active
/// branch. `revision` is monotonic in active-branch log order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionStateSnapshot {
    pub extension: String,
    pub key: String,
    pub revision: u64,
    pub value: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<ExtensionStateStatus>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
// Wire schema is fixed by the protocol; boxing the widest variants would
// change the public shape for consumers constructing events directly.
#[allow(clippy::large_enum_variant)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SessionEvent {
    AgentStart,
    AgentEnd {
        reason: AgentEndReason,
    },
    StateChanged {
        info: SessionInfo,
    },
    TurnStart {
        turn_id: String,
        index: usize,
    },
    TurnEnd {
        turn_id: String,
        index: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stop_reason: Option<StopReason>,
        /// Set only on the terminal `turn_end` synthesized when the agent ends
        /// without emitting one (cancel, error).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<AgentEndReason>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<ContextUsage>,
    },
    MessageStart {
        message_id: String,
        role: Role,
        turn_id: String,
    },
    MessageDelta {
        message_id: String,
        delta: MessageDelta,
    },
    MessageEnd {
        message_id: String,
        message: Message,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<ContextUsage>,
    },
    ToolStart {
        tool_call_id: String,
        tool_name: String,
        arguments: Value,
    },
    ToolUpdate {
        tool_call_id: String,
        tool_name: String,
        update: ToolUpdate,
    },
    ToolEnd {
        tool_call_id: String,
        tool_name: String,
        result: ToolResult,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<LoomError>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        truncated: Option<TruncatedOutput>,
    },
    InteractionPending {
        interaction: PendingInteraction,
    },
    InteractionResolved {
        interaction_id: String,
        resolution: InteractionResolution,
    },
    RetryStart {
        attempt: u32,
        delay_ms: u64,
        reason: LoomError,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status_code: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider_code: Option<String>,
    },
    RetryEnd {
        attempt: u32,
        outcome: RetryOutcome,
    },
    CompactionStart {
        trigger: CompactionTrigger,
    },
    CompactionEnd {
        trigger: CompactionTrigger,
        outcome: CompactionOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<LoomError>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<ContextUsage>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tokens_before: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    Error {
        error: LoomError,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    ExtensionState {
        extension: String,
        key: String,
        revision: u64,
        value: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<ExtensionStateStatus>,
    },
    /// Full replacement of the active branch's declarative UI descriptors and
    /// render descriptors, filtered to the client's negotiated capabilities.
    UiDescriptors {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        descriptors: Vec<crate::ui_descriptors::UiDescriptor>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        render_descriptors: Vec<crate::ui_descriptors::UiRenderDescriptor>,
    },
    /// Full replacement of the active session's declared `ui://` resources,
    /// filtered to the client's negotiated capabilities.
    UiResources {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        ui_resources: Vec<crate::ui_descriptors::UiResourceDeclaration>,
    },
    /// Lifecycle update for one tracked child subsession.
    SubsessionUpdated {
        descriptor: SubsessionDescriptor,
    },
    /// Live update for one tracked detached background task.
    TaskUpdated {
        task: crate::tasks::TaskDescriptor,
    },
    /// Live update to the session's active background task and subagent counts.
    ActiveWorkUpdated {
        active_work: crate::results::ActiveBackgroundWork,
    },
    /// Live notification emitted when a post is appended to a shared board.
    BoardPosted {
        board_id: String,
        post: BoardPostDto,
    },
    /// Live notification emitted when the session's available command list
    /// changed (for example after reload or a mutating command).
    CommandsChanged,
    /// Live notification emitted when the session's available UI themes
    /// changed (for example after resource reload).
    ThemesChanged {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        themes: Vec<crate::results::ThemeDescriptor>,
    },
    /// Authoritative update to the session's active UI prompt wait state.
    UiPromptStateChanged {
        active_count: usize,
        depth: usize,
        waiting_for_input: bool,
    },
    /// Authoritative replacement of the session's unconsumed steer/follow-up
    /// input queue.
    QueuedInputsUpdated {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        items: Vec<crate::results::QueuedInputItem>,
    },
    /// Durable observability event emitted when request projection switches
    /// to a new non-initial context epoch (for example microcompact, system
    /// prompt change, tool schema change, or prefix divergence).
    ContextEpochSwitched {
        epoch_id: u64,
        reason: String,
        tokens_before_est: usize,
        tokens_after_est: usize,
        saved_tokens_est: usize,
        compacted_batches: usize,
        omitted_media_delta: i64,
        invalidated_prefix_tokens_est: usize,
    },
    /// Durable diagnostic event emitted when a main model call misses at least
    /// the diagnostic threshold of previously cached prompt tokens.
    CacheMissDiagnostic {
        context_epoch: u64,
        missed_tokens: u64,
        prev_prompt_tokens: u64,
        curr_prompt_tokens: u64,
        cache_read_tokens: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        epoch_switch_reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        idle_gap_secs: Option<u64>,
        #[serde(default)]
        model_changed: bool,
    },
    /// Live diagnostic notification (for example MCP/extension/runtime issues).
    Diagnostic {
        diagnostic: DiagnosticEntry,
    },
    /// Opaque host-defined event payload. Hosts use this for events with no
    /// dedicated protocol variant; clients that do not understand it ignore it
    /// while still advancing their durable cursor.
    Custom {
        #[serde(default)]
        data: Value,
    },
}

impl SessionEvent {
    /// True when the event is live-only and never persisted or replayed. Its
    /// envelope `seq` is the current durable log sequence and must not advance
    /// or count toward replay coverage.
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            SessionEvent::ToolUpdate { .. }
                | SessionEvent::TaskUpdated { .. }
                | SessionEvent::ActiveWorkUpdated { .. }
                | SessionEvent::BoardPosted { .. }
                | SessionEvent::CommandsChanged
                | SessionEvent::ThemesChanged { .. }
                | SessionEvent::UiPromptStateChanged { .. }
                | SessionEvent::QueuedInputsUpdated { .. }
                | SessionEvent::Diagnostic { .. }
        )
    }
}
