//! Effects emitted by pure state transitions and the RPC outcomes that feed
//! back into the application state.
//!
//! The async runner executes [`Effect`] values with an `AppClient` and turns
//! each result into a [`RpcOutcome`], which [`super::AppState::apply_rpc`]
//! consumes synchronously.

use std::collections::BTreeMap;
use std::path::PathBuf;

use loom_app_client::{
    ArtifactListResult, ArtifactReadResult, ArtifactRef, AttachmentCommitResult, AttachmentRef,
    BoardListResult, BoardMarkReadResult, BoardPostResult, BoardReadParams, BoardReadResult,
    ClientError, CommandInfo, CommandListResult, CommandRunResult, ExtensionListResult,
    ExtensionReloadResult, ExtensionUiAction, ExtensionUiResolveResult, FileSearchCancelResult,
    FileSearchResult, InteractionResolution, InteractionResolveResult, ModelListResult,
    ModelSummary, NamedArtifactEntry, ResourceDiagnosticInfo, ResourceReloadResult,
    ServerCapabilities, SessionContinueResult, SessionDeleteResult, SessionDequeueInputResult,
    SessionForkResult, SessionHistoryResult, SessionListResult, SessionLoadResult,
    SessionPromptResult, SessionSwitchLeafResult, SessionTreeResult, Snapshot, TaskListResult,
    TaskReadOutputResult, TaskSendInputResult, TaskStopResult, TriggerListResult,
};
use loom_protocol::{PromptContent, StreamingBehavior};
use serde_json::Value as JsonValue;

use crate::term::TerminalMode;

use super::modals::CloseTabChoice;

/// Current activity displayed by the spinner and status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// No turn is running and no background work is active.
    Idle,
    /// A model turn is streaming or executing tools.
    Working,
    /// The provider call is waiting for a retry backoff.
    Retrying {
        /// Retry attempt number reported by `retry_start`.
        attempt: u32,
        /// Backoff delay in milliseconds reported by `retry_start`.
        delay_ms: u64,
        /// Local instant when the retry backoff began (for live countdown).
        started_at: std::time::Instant,
        /// Optional HTTP status code associated with the retry.
        status_code: Option<u16>,
    },
    /// Context compaction is in progress.
    Compacting,
}

impl Activity {
    /// Whether the activity is anything other than [`Activity::Idle`].
    pub fn is_busy(&self) -> bool {
        !matches!(self, Self::Idle)
    }
}

/// Session the runner should open for [`Effect::OpenSession`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTarget {
    /// Create a new session, optionally with an explicit model id.
    New {
        /// Model passed to `session/create`, if any.
        model: Option<String>,
    },
    /// Create a new session with an explicit host profile.
    NewWithProfile {
        /// Model passed to `session/create`, if any.
        model: Option<String>,
        /// Profile passed to `session/create`.
        profile: String,
    },
    /// Resume and subscribe to an existing interactive session by id.
    Resume(String),
    /// Open an existing session read-only via `session/read` without subscribing.
    ReadOnly(String),
}

/// Committed attachment waiting to be included in the next prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentChip {
    /// Protocol attachment reference sent with the prompt.
    pub attachment: AttachmentRef,
    /// Display name shown in the composer chip row.
    pub name: String,
}

/// One selectable fork point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkChoice {
    /// Snapshot entry id to fork from, or `None` for the current leaf.
    pub entry_id: Option<String>,
    /// Short human-readable label shown in the picker.
    pub label: String,
}

/// Side effect the async runner must execute against the app-server client.
///
/// Every variant is data only; state transitions never perform I/O. See the
/// runner contract in the `app` module documentation for the expected
/// [`RpcOutcome`] produced by each effect.
#[derive(Debug, Clone, PartialEq)]
pub enum Effect {
    /// Create or resume a session, subscribe to its events, and fetch its
    /// snapshot plus `command/list` and `model/list`. Report
    /// [`RpcOutcome::Opened`].
    OpenSession {
        /// Target session selection.
        target: SessionTarget,
    },
    /// Open a session in a new tab on the connection that owns the emitting
    /// tab. The shell runner handles this effect; it is not sent to a worker.
    OpenSessionInNewTab {
        /// Target session selection.
        target: SessionTarget,
    },
    /// Close the tab that emitted the confirmation effect. The shell runner
    /// owns this effect; it is not sent to a worker.
    CloseTab {
        /// Choice confirmed in the close-running-tab modal.
        choice: CloseTabChoice,
    },
    /// Load the current session and replace the transcript, metadata, pending
    /// interactions, and fork choices (used after a fork or leaf switch).
    /// Report [`RpcOutcome::Reloaded`].
    ReloadTranscript,
    /// Load the current session to recover from an event-sequence gap or log
    /// epoch change. Unlike [`Effect::ReloadTranscript`], applying the result
    /// keeps local UI that the snapshot does not invalidate (extension UI,
    /// unrelated modals, search, scroll, composer). At most one is
    /// outstanding per state. Report [`RpcOutcome::Resynced`].
    ResyncTranscript,
    /// Load the current session and refresh metadata, usage, context, and fork
    /// choices while keeping the transcript and durable event cursor. Report
    /// [`RpcOutcome::Refreshed`].
    RefreshSnapshot,
    /// Reload the current session's slash-command list via `command/list`.
    /// Report [`RpcOutcome::Commands`].
    RefreshCommands,
    /// Fetch a bounded page of persisted child messages via `session/history`
    /// for the read-only side panel. Report [`RpcOutcome::ChildSessionHistory`].
    LoadSubagentHistory {
        /// Child session whose read-only history is loaded for the side panel.
        session_id: String,
        /// Monotonic generation assigned when opening or reloading the panel.
        load_id: u64,
    },
    /// Fetch one older page of persisted messages via `session/history`,
    /// before the given entry id (or the oldest loaded entry). Report
    /// [`RpcOutcome::History`].
    LoadHistory {
        /// Cursor of the oldest loaded persisted entry id to page before.
        before_entry_id: Option<String>,
    },
    /// Send a prompt to the current session. Report [`RpcOutcome::Prompt`].
    Prompt {
        /// Monotonic correlation id assigned by `AppState`.
        prompt_id: u64,
        /// Ordered text and attachment blocks.
        content: Vec<PromptContent>,
        /// Steering or follow-up behavior on the wire.
        behavior: StreamingBehavior,
    },
    /// Send a direct message to a specific child session without posting to
    /// the parent transcript. Report [`RpcOutcome::Prompt`].
    PromptTarget {
        /// Monotonic correlation id assigned by `AppState`.
        prompt_id: u64,
        /// Target child session id.
        session_id: String,
        /// Ordered text and attachment blocks.
        content: Vec<PromptContent>,
        /// Steering or follow-up behavior on the wire.
        behavior: StreamingBehavior,
    },
    /// Remove an unconsumed queued input via `session/dequeue_input`.
    /// Report [`RpcOutcome::InputDequeued`].
    DequeueInput {
        /// Session that owns the queued input.
        session_id: String,
        /// Stable queued input id returned by the server.
        input_id: String,
    },
    /// Cancel the active turn. Report as a [`RpcOutcome::Mutation`] labeled
    /// `"cancel"`.
    Cancel,
    /// Cancel a specific (typically child) session turn via `session/cancel`.
    /// Report as a [`RpcOutcome::Mutation`] labeled `"cancel subsession"`.
    CancelSession(String),
    /// Compact the session context. Report as a [`RpcOutcome::Mutation`]
    /// labeled `"compact"`.
    Compact {
        /// Optional focus instructions passed to `session/compact`.
        instructions: Option<String>,
    },
    /// Switch the session model. Report as a [`RpcOutcome::Mutation`] labeled
    /// `"set model"`.
    SetModel {
        /// Target model id (or `provider/model` reference when `provider` is absent).
        model: String,
        /// Optional provider id to disambiguate duplicate model ids across providers.
        provider: Option<String>,
    },
    /// Set the thinking level. Report as a [`RpcOutcome::Mutation`] labeled
    /// `"set thinking"`.
    SetThinking(String),
    /// Set the permission mode. Report as a [`RpcOutcome::Mutation`] labeled
    /// `"set permission mode"`.
    SetPermissionMode(String),
    /// Fork the current session at an entry (or the current leaf). Report
    /// [`RpcOutcome::Fork`].
    Fork(Option<String>),
    /// Fork the current session with an optional host-defined profile. Report
    /// [`RpcOutcome::Fork`].
    ForkWithProfile {
        /// Entry id to fork from, or `None` for the current leaf.
        from_entry_id: Option<String>,
        /// Optional profile name passed to `session/fork`.
        profile: Option<String>,
    },
    /// Load the session entry tree via `session/tree`. Report
    /// [`RpcOutcome::Tree`].
    LoadTree,
    /// Switch the active leaf via `session/switch_leaf`. Report
    /// [`RpcOutcome::SwitchLeaf`].
    SwitchLeaf {
        /// Target entry id.
        entry_id: String,
        /// Whether to append a branch summary for the abandoned branch.
        summarize: bool,
    },
    /// Rename a session via `session/set_name`. Report as a
    /// [`RpcOutcome::Mutation`] labeled `"rename"`.
    Rename {
        /// Session to rename.
        session_id: String,
        /// New display name.
        name: String,
    },
    /// Delete a session via `session/delete`. Report [`RpcOutcome::Deleted`].
    DeleteSession(String),
    /// List sessions via `session/list`. Report [`RpcOutcome::Sessions`].
    LoadSessions,
    /// List child sessions filtered by `parent_session_id`. Report
    /// [`RpcOutcome::Subsessions`].
    LoadSubsessions {
        /// Parent session id used to filter `session/list`.
        parent_session_id: String,
    },
    /// List host-supplied trigger completion groups via `trigger/list`. Report
    /// [`RpcOutcome::Triggers`].
    LoadTriggers {
        /// Active session id passed to `trigger/list`.
        session_id: String,
        /// Optional query string filter.
        query: Option<String>,
    },
    /// Fetch async argument completion candidates via `command/complete`.
    /// Report [`RpcOutcome::CommandCompletions`].
    CompleteCommand {
        /// Active session id passed to `command/complete`.
        session_id: String,
        /// Slash command name without leading `/`.
        command: String,
        /// Argument prefix after `/<command> `.
        prefix: String,
    },
    /// List collaboration boards visible to the active session via `board/list`.
    LoadBoards,
    /// Read posts, unread markers, and mention adjacency via `board/read`.
    LoadBoardRead(BoardReadParams),
    /// Append a post to a collaboration board via `board/post`.
    BoardPost {
        /// Target board id.
        board_id: String,
        /// Optional sender label.
        sender: Option<String>,
        /// Post body text.
        body: String,
        /// Optional parent post sequence number.
        reply_to: Option<u64>,
    },
    /// Persist a member's read cursor via `board/mark_read`.
    BoardMarkRead {
        /// Target board id.
        board_id: String,
        /// Viewer member id.
        member_id: String,
        /// Latest read sequence number.
        last_read_seq: u64,
    },
    /// List indexed named artifacts via `artifact/list`.
    LoadArtifacts {
        /// Optional scope filter.
        scope_id: Option<String>,
    },
    /// Read preview bytes for a named artifact or truncated tool output via `artifact/read`.
    LoadArtifactPreview {
        /// Artifact entry to preview.
        entry: NamedArtifactEntry,
        /// Exact artifact reference when available (for example from a truncated
        /// tool output whose `location` is not `blob:<id>`).
        artifact_ref: Option<Box<ArtifactRef>>,
        /// Byte offset for paginated reads.
        offset: u64,
        /// When true, append decoded bytes onto the existing preview buffer.
        append: bool,
    },
    /// Focus the pending child approval modal for an optional child session id.
    /// Handled synchronously by `AppState` when emitted from a modal.
    JumpPendingApproval(Option<String>),
    /// Toggle the read-only side panel for a specific child session id.
    /// Handled synchronously by `AppState` when emitted from a modal.
    ToggleSidePanel(String),
    /// Open the read-only side panel for a specific child session id.
    /// Handled synchronously by `AppState` when emitted from a modal.
    OpenSidePanel(String),
    /// Dismiss a finished subsession from the bottom agent strip.
    /// Handled synchronously by `AppState` when emitted from a modal.
    DismissSubsession(String),
    /// List detached background tasks for a session via `task/list`.
    TaskList {
        /// Owning session id.
        session_id: String,
    },
    /// Read incremental output for one background task via `task/read_output`.
    TaskReadOutput {
        /// Owning session id.
        session_id: String,
        /// Target task id.
        task_id: String,
        /// Optional starting byte offset.
        offset: Option<u64>,
    },
    /// Stop a running or queued background task via `task/stop`.
    TaskStop {
        /// Owning session id.
        session_id: String,
        /// Target task id.
        task_id: String,
        /// Optional stop reason.
        reason: Option<String>,
    },
    /// Send stdin input to an interactive running task via `task/send_input`.
    TaskSendInput {
        /// Owning session id.
        session_id: String,
        /// Target task id.
        task_id: String,
        /// UTF-8 input payload.
        input: String,
    },
    /// List available models via `model/list`. Report [`RpcOutcome::Models`].
    LoadModels,
    /// Resolve a pending interaction via `interaction/resolve`. Report
    /// [`RpcOutcome::Resolved`].
    ResolveInteraction {
        /// Pending interaction id.
        interaction_id: String,
        /// Authoritative session id that owns the interaction, when known.
        session_id: Option<String>,
        /// Authoritative invocation id bound to the pending interaction.
        invocation_id: Option<String>,
        /// Authoritative operation id bound to the pending interaction.
        operation_id: Option<String>,
        /// Authoritative operation attempt number.
        attempt: Option<u32>,
        /// Canonical argument digest bound to the pending interaction.
        argument_digest: Option<String>,
        /// Resolution to submit.
        resolution: InteractionResolution,
    },
    /// Resolve a pending extension custom UI request via
    /// `extension/ui/resolve`. The explicit session id lets session switches
    /// cancel requests for the outgoing session after state has switched.
    /// Report [`RpcOutcome::ExtensionUiResolved`].
    ExtensionUiResolve {
        /// Session that owns the request.
        session_id: String,
        /// Request id from `extension/ui/show`.
        request_id: String,
        /// Submitted or cancelled action.
        action: ExtensionUiAction,
        /// Optional explicit action button id matching `document.actions`.
        action_id: Option<String>,
        /// Scalar or string-array response values keyed by interactive node id.
        values: BTreeMap<String, JsonValue>,
    },
    /// Run a server command via `command/run`. Report
    /// [`RpcOutcome::CommandRun`].
    RunCommand {
        /// Command name without the leading slash.
        name: String,
        /// Argument tail passed to the command.
        arguments: String,
    },
    /// List loaded extensions via `extension/list`. Report
    /// [`RpcOutcome::Extensions`].
    ListExtensions,
    /// Reload host extensions via `extension/reload`. Report
    /// [`RpcOutcome::ExtensionsReloaded`].
    ReloadExtensions,
    /// Reload session resources via `resource/reload`. Report
    /// [`RpcOutcome::ResourcesReloaded`].
    ReloadResources,
    /// Explicitly continue an interrupted or paused session via
    /// `session/continue`. Report [`RpcOutcome::Continued`].
    ContinueSession {
        /// Optional host/user recovery note passed to `session/continue`.
        recovery_note: Option<String>,
    },
    /// Explicitly continue a specific (typically child) session via
    /// `session/continue`. Report [`RpcOutcome::Continued`].
    ContinueTarget {
        /// Target session id to continue.
        session_id: String,
        /// Optional host/user recovery note passed to `session/continue`.
        recovery_note: Option<String>,
    },
    /// Read a local file, infer its media type, upload and commit it as an
    /// attachment, and report [`RpcOutcome::Attachment`].
    AttachFile {
        /// Path to the file to attach.
        path: PathBuf,
    },
    /// Read an image from the host clipboard provider and upload it as an
    /// attachment. Handled by the runner via [`crate::RunOptions::clipboard_provider`].
    PasteClipboardImage,
    /// Search workspace files via `files/search`. The runner executes this
    /// concurrently with other file searches and mutations. Report
    /// [`RpcOutcome::FileSearch`].
    FileSearch {
        /// Client-generated unique search id.
        search_id: String,
        /// Non-empty query after the `@` token.
        query: String,
    },
    /// Cancel an in-flight `files/search` via `files/search/cancel`. Report
    /// [`RpcOutcome::FileSearchCancelled`].
    FileSearchCancel {
        /// Search id to cancel.
        search_id: String,
    },
    /// Switch the terminal UI between fullscreen and inline display modes.
    SetTerminalMode(TerminalMode),
    /// Toggle the temporary alternate-screen full transcript viewer while in
    /// inline mode.
    SetTranscriptPager(bool),
    /// Copy selected transcript text through the runner's clipboard path.
    CopySelection(String),
    /// Edit the composer text in the external editor through the runner's
    /// terminal lifecycle path. The runner restores the terminal, runs
    /// `$VISUAL`/`$EDITOR` (fallback `vi`), and always re-enters the terminal.
    OpenExternalEditor,
    /// Suspend the terminal UI and hand control back to the shell.
    Suspend,
    /// Quit the application.
    Quit,
}

/// Result of opening a session, combining create/resume, subscribe, command
/// list, and model list.
#[derive(Debug, Clone, PartialEq)]
pub struct OpenedSession {
    /// Opened session id.
    pub session_id: String,
    /// Snapshot returned by `session/load` or `session/subscribe`.
    pub snapshot: Box<Snapshot>,
    /// Commands from `command/list` for the session.
    pub commands: Vec<CommandInfo>,
    /// Resource diagnostics returned by `command/list` during open.
    pub command_diagnostics: Vec<ResourceDiagnosticInfo>,
    /// Models from `model/list` for the session.
    pub models: Vec<ModelSummary>,
    /// Server capabilities negotiated on the connection.
    pub capabilities: ServerCapabilities,
}

/// Result of an executed [`Effect`], consumed by [`super::AppState::apply_rpc`].
#[derive(Debug, Clone, PartialEq)]
pub enum RpcOutcome {
    /// Result of [`Effect::OpenSession`].
    Opened(Result<OpenedSession, ClientError>),
    /// Result of [`Effect::ReloadTranscript`].
    Reloaded(Result<SessionLoadResult, ClientError>),
    /// Result of [`Effect::ResyncTranscript`] for the session current when it
    /// was issued.
    Resynced {
        session_id: String,
        result: Result<SessionLoadResult, ClientError>,
    },
    /// Result of [`Effect::RefreshSnapshot`].
    Refreshed(Result<SessionLoadResult, ClientError>),
    /// Result of [`Effect::RefreshCommands`].
    Commands {
        /// Session whose commands were requested when the effect was queued.
        session_id: String,
        /// Command list or client/RPC failure.
        result: Result<CommandListResult, ClientError>,
    },
    /// Result of [`Effect::LoadHistory`].
    History {
        /// Session whose older page was requested when the effect was queued.
        session_id: String,
        /// Cursor that was requested.
        before_entry_id: Option<String>,
        /// Older messages in chronological order and the next older cursor.
        result: Result<SessionHistoryResult, ClientError>,
    },
    /// Result of [`Effect::LoadSubagentHistory`].
    ChildSessionHistory {
        /// Child session whose history was requested.
        session_id: String,
        /// Generation matching the originating [`Effect::LoadSubagentHistory`].
        load_id: u64,
        /// Chronological messages for the read-only side panel transcript.
        result: Result<SessionHistoryResult, ClientError>,
    },
    /// Result of [`Effect::Prompt`] or [`Effect::PromptTarget`].
    Prompt {
        /// Correlation id matching the originating prompt effect.
        prompt_id: u64,
        /// Prompt result or error.
        result: Result<SessionPromptResult, ClientError>,
    },
    /// Result of [`Effect::DequeueInput`].
    InputDequeued {
        /// Session targeted when the dequeue was requested.
        session_id: String,
        /// Input id requested for removal.
        input_id: String,
        /// Dequeue result or transport/RPC failure.
        result: Result<SessionDequeueInputResult, ClientError>,
    },
    /// Result of [`Effect::LoadSessions`].
    Sessions(Result<SessionListResult, ClientError>),
    /// Result of [`Effect::LoadSubsessions`].
    Subsessions {
        /// Parent session id that was queried.
        parent_session_id: String,
        /// Filtered child session entries or error.
        result: Result<SessionListResult, ClientError>,
    },
    /// Result of [`Effect::LoadTriggers`].
    Triggers {
        /// Session id that was queried.
        session_id: String,
        /// Optional query filter sent to `trigger/list`.
        query: Option<String>,
        /// Trigger groups or error.
        result: Result<TriggerListResult, ClientError>,
    },
    /// Result of [`Effect::CompleteCommand`].
    CommandCompletions {
        /// Session id that was queried.
        session_id: String,
        /// Slash command name queried.
        command: String,
        /// Argument prefix queried.
        prefix: String,
        /// Completion candidates or error.
        result: Result<loom_app_client::CommandCompleteResult, ClientError>,
    },
    /// Result of [`Effect::LoadBoards`].
    BoardList(Result<BoardListResult, ClientError>),
    /// Result of [`Effect::LoadBoardRead`].
    BoardRead(Result<BoardReadResult, ClientError>),
    /// Result of [`Effect::BoardPost`].
    BoardPosted(Result<BoardPostResult, ClientError>),
    /// Result of [`Effect::BoardMarkRead`].
    BoardMarkedRead {
        /// Board whose cursor was updated.
        board_id: String,
        /// Mark-read result or error.
        result: Result<BoardMarkReadResult, ClientError>,
    },
    /// Result of [`Effect::LoadArtifacts`].
    ArtifactList(Result<ArtifactListResult, ClientError>),
    /// Result of [`Effect::LoadArtifactPreview`].
    ArtifactPreview {
        /// Artifact id that was requested.
        artifact_id: String,
        /// Read result or error.
        result: Result<ArtifactReadResult, ClientError>,
    },
    /// Result of [`Effect::LoadModels`].
    Models {
        /// Session whose model catalog was requested.
        session_id: String,
        /// Model list or error.
        result: Result<ModelListResult, ClientError>,
    },
    /// Result of a mutation effect after discarding the typed result.
    Mutation {
        /// Session current when the mutation was queued.
        session_id: String,
        /// Short label used in error notices, for example `"set model"`.
        label: &'static str,
        /// Success or transport/RPC failure.
        result: Result<(), ClientError>,
    },
    /// Result of [`Effect::SetPermissionMode`], carrying the originating
    /// session id and effective canonical mode id.
    PermissionModeSet {
        /// Session whose permission mode was updated when the effect was queued.
        session_id: String,
        /// Effective canonical mode id or transport/RPC failure.
        result: Result<String, ClientError>,
    },
    /// Result of [`Effect::Fork`].
    Fork {
        /// Session targeted by the fork request.
        session_id: String,
        /// Success or transport/RPC failure.
        result: Result<SessionForkResult, ClientError>,
    },
    /// Result of [`Effect::LoadTree`].
    Tree {
        /// Session whose tree was requested when the effect was queued.
        session_id: String,
        /// Success or transport/RPC failure.
        result: Result<SessionTreeResult, ClientError>,
    },
    /// Result of [`Effect::SwitchLeaf`].
    SwitchLeaf {
        /// Session whose leaf was switched when the effect was queued.
        session_id: String,
        /// Success or transport/RPC failure.
        result: Result<SessionSwitchLeafResult, ClientError>,
    },
    /// Result of [`Effect::DeleteSession`].
    Deleted {
        /// Session that was deleted.
        session_id: String,
        /// Success or failure.
        result: Result<SessionDeleteResult, ClientError>,
    },
    /// Result of [`Effect::ResolveInteraction`].
    Resolved {
        /// Session that owned the interaction request when queued.
        session_id: String,
        /// Interaction that was resolved.
        interaction_id: String,
        /// Success or failure.
        result: Result<InteractionResolveResult, ClientError>,
    },
    /// Result of [`Effect::ExtensionUiResolve`].
    ExtensionUiResolved {
        /// Session that owned the resolved request.
        session_id: String,
        /// Extension UI request that was resolved.
        request_id: String,
        /// Resolution acknowledgement or failure.
        result: Result<ExtensionUiResolveResult, ClientError>,
    },
    /// Result of [`Effect::RunCommand`].
    CommandRun {
        /// Session the command ran against when the effect was queued.
        session_id: String,
        /// Command name that was run.
        name: String,
        /// Success or failure.
        result: Result<CommandRunResult, ClientError>,
    },
    /// Result of [`Effect::ListExtensions`].
    Extensions(Result<ExtensionListResult, ClientError>),
    /// Result of [`Effect::ReloadExtensions`].
    ExtensionsReloaded(Result<ExtensionReloadResult, ClientError>),
    /// Result of [`Effect::ReloadResources`].
    ResourcesReloaded {
        /// Session whose resources were reloaded when the effect was queued.
        session_id: String,
        /// Reload report or failure.
        result: Result<ResourceReloadResult, ClientError>,
    },
    /// Result of [`Effect::ContinueSession`] or [`Effect::ContinueTarget`].
    Continued {
        /// Session targeted by `session/continue` when the effect was queued.
        session_id: String,
        /// Continuation acknowledgement or failure.
        result: Result<SessionContinueResult, ClientError>,
    },
    /// Result of [`Effect::TaskList`].
    TaskList {
        /// Session targeted by `task/list`.
        session_id: String,
        /// Task list or error.
        result: Result<TaskListResult, ClientError>,
    },
    /// Result of [`Effect::TaskReadOutput`].
    TaskOutput {
        /// Owning session id.
        session_id: String,
        /// Task whose output was read.
        task_id: String,
        /// Chunk result or error.
        result: Result<TaskReadOutputResult, ClientError>,
    },
    /// Result of [`Effect::TaskStop`].
    TaskStopped {
        /// Owning session id.
        session_id: String,
        /// Task requested to stop.
        task_id: String,
        /// Stop result or error.
        result: Result<TaskStopResult, ClientError>,
    },
    /// Result of [`Effect::TaskSendInput`].
    TaskInputSent {
        /// Owning session id.
        session_id: String,
        /// Task that received input.
        task_id: String,
        /// Send result or error.
        result: Result<TaskSendInputResult, ClientError>,
    },
    /// Result of [`Effect::AttachFile`].
    Attachment {
        /// Session that owned the attachment request when it was queued.
        session_id: String,
        /// Display name for the completed chip.
        name: String,
        /// Success or failure.
        result: Result<AttachmentCommitResult, ClientError>,
    },
    /// Result of [`Effect::FileSearch`].
    FileSearch {
        /// Search id that was requested.
        search_id: String,
        /// Query that was requested.
        query: String,
        /// Ranked matches or a client/RPC failure.
        result: Result<FileSearchResult, ClientError>,
    },
    /// Result of [`Effect::FileSearchCancel`].
    FileSearchCancelled {
        /// Search id that was cancelled.
        search_id: String,
        /// Cancel acknowledgement or failure.
        result: Result<FileSearchCancelResult, ClientError>,
    },
    /// Non-error transient status hint reported by a runner effect.
    StatusHint(String),
    /// Generic transport or protocol failure for any effect.
    Error {
        /// Short context used in the error notice, for example `"prompt"`.
        context: &'static str,
        /// Failure from the client.
        error: ClientError,
    },
}

impl From<ClientError> for RpcOutcome {
    fn from(error: ClientError) -> Self {
        Self::Error {
            context: "client error",
            error,
        }
    }
}
