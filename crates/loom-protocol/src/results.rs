use serde::{Deserialize, Serialize};

use loom_core::{ArtifactRef, CommitSeq, MediaKind, Message, PendingInteraction};

use crate::events::{ExtensionStateSnapshot, SessionInfo, SessionUsageSummary};
use crate::subsession::SubsessionDescriptor;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionIdResult {
    pub session_id: String,
}

/// Capability summary for a model entry in `model/list`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ModelCapabilitiesSummary {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_modalities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub output_modalities: Vec<String>,
    #[serde(default)]
    pub tool_call: bool,
    #[serde(default)]
    pub reasoning: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning_levels: Vec<String>,
    #[serde(default)]
    pub prompt_caching: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<String>,
}

/// Optional pricing summary (USD per 1M tokens) for a model entry in `model/list`.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ModelPricingSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_per_million: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_per_million: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelSummary {
    pub id: String,
    pub provider: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    pub context_window: usize,
    pub max_output_tokens: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<ModelCapabilitiesSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricingSummary>,
    /// Non-secret base URL when overridden away from the provider default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url_override: Option<String>,
    /// True when the context window comes from an explicit user override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window_overridden: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelListResult {
    pub models: Vec<ModelSummary>,
}

/// Optional source hint for a command descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum CommandKind {
    #[default]
    Extension,
    Skill,
    Template,
    Builtin,
}

/// How a client should handle the text `command/run` returns for a command.
/// `Display` shows the output locally; `SubmitToModel` submits it as a user
/// prompt to the session; `Silent` suppresses transcript output while letting
/// the client refresh session state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum CommandOutputAction {
    #[default]
    Display,
    SubmitToModel,
    Silent,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Generic terminal UI affordance attached to a server command descriptor.
///
/// Frontends implement only these generic actions; hosts map their own
/// shortcuts onto them. Descriptors without an action run server-side through
/// `command/run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum CommandActionKind {
    /// Open or apply a model selection.
    PickModel,
    /// Open the session picker.
    PickSession,
    /// Open or apply a thinking-level selection.
    PickThinking,
    /// Open or apply a fork-point selection.
    PickFork,
    /// Browse the session entry tree.
    PickTree,
    /// Attach a local file path to the next prompt.
    Attach,
    /// Show a session usage summary.
    ShowUsage,
    /// Start a new session.
    NewSession,
    /// Rename the current session.
    RenameSession,
    /// Compact the session context.
    Compact,
    /// Open or focus the subsession directory view.
    InspectSubsessions,
    /// Jump to or focus a pending approval interaction.
    JumpPendingApproval,
    /// Open or focus the shared board view.
    InspectBoard,
    /// Open or focus the named artifact index view.
    InspectArtifacts,
    /// Open or apply a permission-mode selection.
    PickPermissionMode,
    /// List loaded extensions.
    ListExtensions,
    /// Reload loaded extensions.
    ReloadExtensions,
    /// Reload session resources (skills, prompts, themes).
    ReloadResources,
    /// Explicitly continue an interrupted or paused session.
    ContinueSession,
}

/// Optional generic UI action descriptor carried by a [`CommandInfo`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandAction {
    /// Generic UI action kind.
    pub kind: CommandActionKind,
    /// Generic option values (for example thinking levels for `pick_thinking`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
}

impl CommandAction {
    /// Create an action with no options.
    pub fn new(kind: CommandActionKind) -> Self {
        Self {
            kind,
            options: Vec::new(),
        }
    }

    /// Create an action carrying option values.
    pub fn with_options<I, S>(kind: CommandActionKind, options: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            kind,
            options: options.into_iter().map(Into::into).collect(),
        }
    }
}

/// One command, trigger, or prompt template exposed by a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandInfo {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Optional origin hint; clients must branch on [`Self::output_action`]
    /// rather than on this classification.
    #[serde(default)]
    pub kind: CommandKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    /// What the client does with `command/run` output for this command.
    #[serde(default)]
    pub output_action: CommandOutputAction,
    /// Optional generic UI action implemented by the frontend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<CommandAction>,
    /// When true the client hides this command from palettes and completion.
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
    /// When true a client-local command with the same name is overridden by
    /// this server descriptor.
    #[serde(default, skip_serializing_if = "is_false")]
    pub overrides_local: bool,
    /// Optional non-canonical aliases (for example `<name>` for `skill:<name>`)
    /// that resolve to this command when they do not collide with another
    /// command.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// True when the command supports asynchronous argument completions via
    /// `command/complete`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_completions: bool,
    /// Optional advisory keybinding hint advertised by this command descriptor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keybinding_hint: Option<crate::ui_descriptors::KeybindingHint>,
}

fn is_zero(value: &usize) -> bool {
    *value == 0
}

/// Response payload for `command/complete`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CommandCompleteResult {
    #[serde(default)]
    pub items: Vec<crate::triggers::TriggerItem>,
    #[serde(default)]
    pub truncated: bool,
}

/// Severity of a resource discovery or loading diagnostic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Info,
}

/// Wire diagnostic emitted for resource collisions, parse errors, skipped
/// untrusted directories, missing `SKILL.md` files, or prompt metadata
/// truncation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceDiagnosticInfo {
    pub code: String,
    pub severity: DiagnosticSeverity,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_path: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandListResult {
    pub commands: Vec<CommandInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<ResourceDiagnosticInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandRunResult {
    pub output: String,
    /// Canonical descriptor of the command that ran, when resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandInfo>,
    /// Effective client action for `output` (`display`, `submit_to_model`, or `silent`).
    #[serde(default)]
    pub output_action: CommandOutputAction,
}

impl CommandRunResult {
    /// Construct a display-only command result with no canonical descriptor.
    pub fn display(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            command: None,
            output_action: CommandOutputAction::Display,
        }
    }

    /// Construct a command result carrying its canonical descriptor and
    /// effective output action.
    pub fn new(
        output: impl Into<String>,
        command: Option<CommandInfo>,
        output_action: CommandOutputAction,
    ) -> Self {
        Self {
            output: output.into(),
            command,
            output_action,
        }
    }
}

/// One loaded extension (or a failed extension load) on the session host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionInfo {
    pub name: String,
    #[serde(default)]
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Extension API version the package declares, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_version: Option<String>,
    #[serde(default)]
    pub capabilities: Vec<String>,
    #[serde(default)]
    pub errors: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionListResult {
    pub generation: u64,
    pub extensions: Vec<ExtensionInfo>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionReloadResult {
    pub reloaded: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<ResourceDiagnosticInfo>,
}

/// Structured result of `resource/reload`, reporting skill catalog diffs,
/// snapshot generation, diagnostics, and whether the model-visible index or
/// slash-command catalog changed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceReloadResult {
    #[serde(default)]
    pub added: Vec<String>,
    #[serde(default)]
    pub updated: Vec<String>,
    #[serde(default)]
    pub removed: Vec<String>,
    #[serde(default)]
    pub invalid: Vec<String>,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<ResourceDiagnosticInfo>,
    #[serde(default)]
    pub model_index_changed: bool,
    #[serde(default)]
    pub commands_changed: bool,
}

/// Generic relationship between one session and another session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRelationship {
    /// Parent session id when this session is a child of another session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_session_id: Option<String>,
    /// Optional host-defined relationship kind (for example `subagent`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionListEntry {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<String>,
    pub entry_count: usize,
    pub message_count: usize,
    /// Last modification time of the stored session in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Bounded single-line preview of the latest user message on the active branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_user_message: Option<String>,
    /// Optional status summary (for example `idle`, `running`, `paused`, `killed`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// True when the session can be resumed via `session/continue`.
    #[serde(default, skip_serializing_if = "is_false")]
    pub resumable: bool,
    /// Generic parent/child relationship when this session belongs to another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relationship: Option<SessionRelationship>,
    /// Live or tracked subsession metadata when this entry represents a child session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsession: Option<SubsessionDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionListResult {
    pub sessions: Vec<SessionListEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetModelResult {
    pub session_id: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetPermissionModeResult {
    pub session_id: String,
    pub mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetThinkingResult {
    pub session_id: String,
    pub thinking_level: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionForkResult {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTreeNode {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default)]
    pub on_path: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionTreeResult {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<String>,
    #[serde(default)]
    pub active_path: Vec<String>,
    #[serde(default)]
    pub nodes: Vec<SessionTreeNode>,
}

/// One bounded page of the projected persisted transcript for the current
/// leaf, in chronological order. `next_cursor` is the oldest page entry id
/// when older projected messages exist and can be passed as `before_entry_id`.
///
/// `child_event_cursor` is the server's forwarded child-session-event
/// sequence watermark for this session: the same per-child sequence stamped on
/// forwarded child `session/event` notifications on every connection. A
/// forwarded child event whose `seq` is less than or equal to this cursor is
/// already represented in `messages` and must not be applied again. The
/// sequence lives as long as the server process; a client that reconnects
/// must reload history to reseed it. Absent when no child events have been forwarded for the
/// session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionHistoryResult {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<String>,
    #[serde(default)]
    pub messages: Vec<SnapshotMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_event_cursor: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSwitchLeafResult {
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetNameResult {
    pub session_id: String,
    pub name: String,
}

/// Result of `session/set_label`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSetLabelResult {
    pub session_id: String,
    pub entry_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub revision: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDeleteResult {
    pub session_id: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionUnsubscribeResult {
    pub session_id: String,
    pub unsubscribed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Idle,
    Running,
    Paused,
    Killed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveTurn {
    pub turn_id: String,
    pub index: usize,
}

/// Counts of active detached work keeping a session busy while no turn is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ActiveBackgroundWork {
    #[serde(default)]
    pub background_tasks: usize,
    #[serde(default)]
    pub subagents: usize,
}

/// One projected transcript message with its session entry id when persisted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnapshotMessage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entry_id: Option<String>,
    pub message: Message,
}

/// Maximum number of persisted projected messages included in a `Snapshot`.
/// Older messages are fetched through `session/history` using `history_cursor`.
pub const SNAPSHOT_MESSAGE_LIMIT: usize = 200;

/// Point-in-time view of a session used for `session/load`, `session/read`,
/// `session/subscribe`, and `session/resume` responses. `messages` is the
/// newest page of the projected client transcript (bounded to
/// [`SNAPSHOT_MESSAGE_LIMIT`] persisted messages plus pending synthesized user
/// messages); pending interactions must be resolved via `interaction/resolve`.
/// UI theme metadata and semantic palette payload advertised by a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThemeDescriptor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub data: serde_json::Value,
}

/// Authoritative unconsumed steer or follow-up input waiting in a session's
/// input queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedInputItem {
    pub id: String,
    pub text: String,
    pub behavior: crate::params::StreamingBehavior,
    pub attachment_count: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub session_id: String,
    pub log_epoch: u64,
    pub seq: u64,
    /// Canonical session-log commit sequence represented by this snapshot.
    #[serde(default)]
    pub commit_seq: CommitSeq,
    /// Current writer fencing epoch recorded on the session log.
    #[serde(default)]
    pub writer_epoch: u64,
    /// Stable branch identifier for this snapshot's projection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
    /// Current head (leaf) entry id on the active branch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub status: SessionStatus,
    /// Optional reason describing why the session is in `SessionStatus::Paused`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
    /// True when the session can be explicitly continued via `session/continue`
    /// (for example when paused or carrying an abandoned invocation).
    #[serde(default, skip_serializing_if = "is_false")]
    pub resumable: bool,
    /// Subsession descriptor when this snapshot describes a child session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subsession: Option<SubsessionDescriptor>,
    /// Live or tracked child subsessions owned by this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subsessions: Vec<SubsessionDescriptor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_turn: Option<ActiveTurn>,
    /// Active background tasks and subagents associated with this session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_work: Option<ActiveBackgroundWork>,
    /// Live or retained detached background tasks owned by this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<crate::tasks::TaskDescriptor>,
    #[serde(default)]
    pub info: SessionInfo,
    #[serde(default)]
    pub messages: Vec<SnapshotMessage>,
    /// Entry id of the oldest persisted message in `messages` when older
    /// persisted messages exist; pass it as `session/history` `before_entry_id`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_cursor: Option<String>,
    #[serde(default)]
    pub pending_interactions: Vec<PendingInteraction>,
    /// Authoritative count of active UI prompts (pending interactions plus
    /// open extension UI prompts) waiting for user input on this session.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub pending_ui_prompt_count: usize,
    /// Pending extension UI prompts active on this session at snapshot time.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_extension_ui: Vec<crate::ui::ExtensionUiShowParams>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<SessionUsageSummary>,
    /// Latest extension state per `(extension, key)` on the active branch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extension_states: Vec<ExtensionStateSnapshot>,
    /// Declarative UI descriptors filtered to the client's capabilities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_descriptors: Vec<crate::ui_descriptors::UiDescriptor>,
    /// Structured render descriptors filtered to the client's capabilities.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_render_descriptors: Vec<crate::ui_descriptors::UiRenderDescriptor>,
    /// Optional rich resource declarations when the client supports them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ui_resources: Vec<crate::ui_descriptors::UiResourceDeclaration>,
    /// Available UI themes advertised by the session host.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub themes: Vec<ThemeDescriptor>,
    /// Authoritative unconsumed steer and follow-up inputs queued for this session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queued_inputs: Vec<QueuedInputItem>,
    /// Current runtime diagnostics (for example MCP disconnects or failures).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<crate::events::DiagnosticEntry>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionLoadResult {
    pub snapshot: Snapshot,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionReadResult {
    pub snapshot: Snapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionContinueResult {
    pub session_id: String,
    pub invocation_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_invocation_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSubscribeResult {
    pub snapshot: Snapshot,
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionPromptResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    pub queued: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionDequeueInputResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<QueuedInputItem>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum CancelStatus {
    Cancelling,
    NoActiveTurn,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCancelResult {
    pub status: CancelStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum CompactStatus {
    Compacted,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCompactResult {
    pub status: CompactStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum InteractionResolveStatus {
    Resolved,
    AlreadyResolved,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionResolveResult {
    pub interaction_id: String,
    pub status: InteractionResolveStatus,
}

/// Committed upload metadata. The wire `ref` field carries the full core
/// [`ArtifactRef`]; `bytes` and `sha256` mirror the stored blob.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    #[serde(rename = "ref")]
    pub artifact_ref: ArtifactRef,
    pub name: String,
    pub media_type: String,
    pub bytes: usize,
    pub sha256: String,
    pub kind: MediaKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
#[serde(rename_all = "snake_case")]
pub enum AttachmentBeginState {
    Staging,
    Committed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentBeginResult {
    pub upload_id: String,
    pub state: AttachmentBeginState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_chunk_index: Option<usize>,
    #[serde(rename = "ref", default, skip_serializing_if = "Option::is_none")]
    pub attachment_ref: Option<AttachmentRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentChunkResult {
    pub upload_id: String,
    pub next_chunk_index: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentCommitResult {
    #[serde(rename = "ref")]
    pub attachment_ref: AttachmentRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct AttachmentAbortResult {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactReadResult {
    pub data_base64: String,
    pub total_bytes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// One ranked workspace file match. `path` is workspace-relative with `/`
/// separators; `indices` are character indices into `path` for the matched
/// characters, used by clients for highlighting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSearchMatch {
    pub path: String,
    pub score: i64,
    #[serde(default)]
    pub indices: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSearchResult {
    pub search_id: String,
    pub query: String,
    #[serde(default)]
    pub matches: Vec<FileSearchMatch>,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileSearchCancelResult {
    pub search_id: String,
    pub cancelled: bool,
}
