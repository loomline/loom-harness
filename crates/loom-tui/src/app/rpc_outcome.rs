//! Typed RPC outcomes fed back into [`super::AppState::apply_rpc`].

use loom_app_client::{
    ArtifactListResult, ArtifactReadResult, AttachmentCommitResult, BoardListResult,
    BoardMarkReadResult, BoardPostResult, BoardReadResult, ClientError, CommandInfo,
    CommandListResult, CommandRunResult, ExtensionListResult, ExtensionReloadResult,
    ExtensionUiResolveResult, FileSearchCancelResult, FileSearchResult, InteractionResolveResult,
    ModelListResult, ModelSummary, ResourceDiagnosticInfo, ResourceReloadResult,
    ServerCapabilities, SessionContinueResult, SessionDeleteResult, SessionDequeueInputResult,
    SessionForkResult, SessionHistoryResult, SessionListResult, SessionLoadResult,
    SessionPromptResult, SessionSwitchLeafResult, SessionTreeResult, Snapshot, TaskListResult,
    TaskReadOutputResult, TaskSendInputResult, TaskStopResult, TriggerListResult,
};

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
    /// True when opened via [`super::SessionTarget::ReadOnly`].
    pub read_only: bool,
}

/// Result of an executed [`super::Effect`], consumed by [`super::AppState::apply_rpc`].
#[derive(Debug, Clone, PartialEq)]
pub enum RpcOutcome {
    /// Result of `OpenSession`.
    Opened(Result<OpenedSession, ClientError>),
    /// Result of `ReloadTranscript`.
    Reloaded {
        /// Session whose transcript reload was requested.
        session_id: String,
        /// Reloaded snapshot or transport/RPC failure.
        result: Result<SessionLoadResult, ClientError>,
    },
    /// Result of `ResyncTranscript` for the session current when it was issued.
    Resynced {
        session_id: String,
        result: Result<SessionLoadResult, ClientError>,
    },
    /// Result of `RefreshSnapshot`.
    Refreshed {
        /// Session whose snapshot refresh was requested.
        session_id: String,
        /// Refreshed snapshot or transport/RPC failure.
        result: Result<SessionLoadResult, ClientError>,
    },
    /// Result of `RefreshCommands`.
    Commands {
        /// Session whose commands were requested when the effect was queued.
        session_id: String,
        /// Command list or client/RPC failure.
        result: Result<CommandListResult, ClientError>,
    },
    /// Result of `LoadHistory`.
    History {
        /// Session whose older page was requested when the effect was queued.
        session_id: String,
        /// Cursor that was requested.
        before_entry_id: Option<String>,
        /// Older messages in chronological order and the next older cursor.
        result: Result<SessionHistoryResult, ClientError>,
    },
    /// Result of `LoadSubagentHistory`.
    ChildSessionHistory {
        /// Child session whose history was requested.
        session_id: String,
        /// Generation matching the originating `LoadSubagentHistory`.
        load_id: u64,
        /// Chronological messages for the read-only side panel transcript.
        result: Result<SessionHistoryResult, ClientError>,
    },
    /// Result of `Prompt` or `PromptTarget`.
    Prompt {
        /// Originating tab session id when the prompt effect was queued.
        session_id: String,
        /// Correlation id matching the originating prompt effect.
        prompt_id: u64,
        /// Prompt result or error.
        result: Result<SessionPromptResult, ClientError>,
    },
    /// Result of `DequeueInput`.
    InputDequeued {
        /// Session targeted when the dequeue was requested.
        session_id: String,
        /// Input id requested for removal.
        input_id: String,
        /// Dequeue result or transport/RPC failure.
        result: Result<SessionDequeueInputResult, ClientError>,
    },
    /// Result of `LoadSessions`.
    Sessions {
        /// Originating tab session id when the list was requested.
        session_id: String,
        /// Generation id matching the active session picker load.
        request_id: u64,
        /// Session list entries or error.
        result: Result<SessionListResult, ClientError>,
    },
    /// Result of `LoadSubsessions`.
    Subsessions {
        /// Parent session id that was queried.
        parent_session_id: String,
        /// Filtered child session entries or error.
        result: Result<SessionListResult, ClientError>,
    },
    /// Result of `LoadTriggers`.
    Triggers {
        /// Session id that was queried.
        session_id: String,
        /// Optional query filter sent to `trigger/list`.
        query: Option<String>,
        /// Trigger groups or error.
        result: Result<TriggerListResult, ClientError>,
    },
    /// Result of `CompleteCommand`.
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
    /// Result of `LoadBoards`.
    BoardList {
        /// Originating tab session id.
        session_id: String,
        /// Owning board modal generation id.
        modal_id: u64,
        /// Request sequence id within the modal.
        request_id: u64,
        /// Board list or error.
        result: Result<BoardListResult, ClientError>,
    },
    /// Result of `LoadBoardRead`.
    BoardRead {
        /// Originating tab session id.
        session_id: String,
        /// Owning board modal generation id.
        modal_id: u64,
        /// Request sequence id within the modal.
        request_id: u64,
        /// Board read result or error.
        result: Result<BoardReadResult, ClientError>,
    },
    /// Result of `BoardPost`.
    BoardPosted {
        /// Originating tab session id.
        session_id: String,
        /// Owning board modal generation id.
        modal_id: u64,
        /// Post result or error.
        result: Result<BoardPostResult, ClientError>,
    },
    /// Result of `BoardMarkRead`.
    BoardMarkedRead {
        /// Originating tab session id.
        session_id: String,
        /// Owning board modal generation id.
        modal_id: u64,
        /// Board whose cursor was updated.
        board_id: String,
        /// Mark-read result or error.
        result: Result<BoardMarkReadResult, ClientError>,
    },
    /// Result of `LoadArtifacts`.
    ArtifactList {
        /// Originating tab session id.
        session_id: String,
        /// Owning artifact modal generation id.
        modal_id: u64,
        /// Request sequence id within the modal.
        request_id: u64,
        /// Artifact list or error.
        result: Result<ArtifactListResult, ClientError>,
    },
    /// Result of `LoadArtifactPreview`.
    ArtifactPreview {
        /// Originating tab session id.
        session_id: String,
        /// Owning artifact modal generation id.
        modal_id: u64,
        /// Request sequence id within the modal.
        request_id: u64,
        /// Artifact id that was requested.
        artifact_id: String,
        /// Read result or error.
        result: Result<ArtifactReadResult, ClientError>,
    },
    /// Result of `LoadModels`.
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
    /// Result of `SetPermissionMode`, carrying the originating session id and
    /// effective canonical mode id.
    PermissionModeSet {
        /// Session whose permission mode was updated when the effect was queued.
        session_id: String,
        /// Correlation id linking a quick-switch approval resolution, if any.
        quick_switch_id: Option<u64>,
        /// Effective canonical mode id or transport/RPC failure.
        result: Result<String, ClientError>,
    },
    /// Result of `Fork`.
    Fork {
        /// Session targeted by the fork request.
        session_id: String,
        /// Success or transport/RPC failure.
        result: Result<SessionForkResult, ClientError>,
    },
    /// Result of `LoadTree`.
    Tree {
        /// Session whose tree was requested when the effect was queued.
        session_id: String,
        /// Success or transport/RPC failure.
        result: Result<SessionTreeResult, ClientError>,
    },
    /// Result of `SwitchLeaf`.
    SwitchLeaf {
        /// Session whose leaf was switched when the effect was queued.
        session_id: String,
        /// Success or transport/RPC failure.
        result: Result<SessionSwitchLeafResult, ClientError>,
    },
    /// Result of `DeleteSession`.
    Deleted {
        /// Originating tab session id when the delete was requested.
        origin_session_id: String,
        /// Session that was deleted.
        session_id: String,
        /// Success or failure.
        result: Result<SessionDeleteResult, ClientError>,
    },
    /// Result of `ResolveInteraction`.
    Resolved {
        /// Session that owned the interaction request when queued.
        session_id: String,
        /// Interaction that was resolved.
        interaction_id: String,
        /// Success or failure.
        result: Result<InteractionResolveResult, ClientError>,
    },
    /// Result of `ExtensionUiResolve`.
    ExtensionUiResolved {
        /// Session that owned the resolved request.
        session_id: String,
        /// Extension UI request that was resolved.
        request_id: String,
        /// Resolution acknowledgement or failure.
        result: Result<ExtensionUiResolveResult, ClientError>,
    },
    /// Result of `RunCommand`.
    CommandRun {
        /// Session the command ran against when the effect was queued.
        session_id: String,
        /// Command name that was run.
        name: String,
        /// Success or failure.
        result: Result<CommandRunResult, ClientError>,
    },
    /// Result of `ListExtensions`.
    Extensions {
        /// Originating tab session id.
        session_id: String,
        /// Extension list or failure.
        result: Result<ExtensionListResult, ClientError>,
    },
    /// Result of `ReloadExtensions`.
    ExtensionsReloaded {
        /// Originating tab session id.
        session_id: String,
        /// Reload report or failure.
        result: Result<ExtensionReloadResult, ClientError>,
    },
    /// Result of `ReloadResources`.
    ResourcesReloaded {
        /// Session whose resources were reloaded when the effect was queued.
        session_id: String,
        /// Reload report or failure.
        result: Result<ResourceReloadResult, ClientError>,
    },
    /// Result of `ContinueSession` or `ContinueTarget`.
    Continued {
        /// Session targeted by `session/continue` when the effect was queued.
        session_id: String,
        /// Continuation acknowledgement or failure.
        result: Result<SessionContinueResult, ClientError>,
    },
    /// Result of `TaskList`.
    TaskList {
        /// Session targeted by `task/list`.
        session_id: String,
        /// Task list or error.
        result: Result<TaskListResult, ClientError>,
    },
    /// Result of `TaskReadOutput`.
    TaskOutput {
        /// Owning session id.
        session_id: String,
        /// Task whose output was read.
        task_id: String,
        /// Chunk result or error.
        result: Result<TaskReadOutputResult, ClientError>,
    },
    /// Result of `TaskStop`.
    TaskStopped {
        /// Owning session id.
        session_id: String,
        /// Task requested to stop.
        task_id: String,
        /// Stop result or error.
        result: Result<TaskStopResult, ClientError>,
    },
    /// Result of `TaskSendInput`.
    TaskInputSent {
        /// Owning session id.
        session_id: String,
        /// Task that received input.
        task_id: String,
        /// Send result or error.
        result: Result<TaskSendInputResult, ClientError>,
    },
    /// Result of `AttachFile`.
    Attachment {
        /// Session that owned the attachment request when it was queued.
        session_id: String,
        /// Display name for the completed chip.
        name: String,
        /// Success or failure.
        result: Result<AttachmentCommitResult, ClientError>,
    },
    /// Result of `FileSearch`.
    FileSearch {
        /// Search id that was requested.
        search_id: String,
        /// Query that was requested.
        query: String,
        /// Ranked matches or a client/RPC failure.
        result: Result<FileSearchResult, ClientError>,
    },
    /// Result of `FileSearchCancel`.
    FileSearchCancelled {
        /// Search id that was cancelled.
        search_id: String,
        /// Cancel acknowledgement or failure.
        result: Result<FileSearchCancelResult, ClientError>,
    },
    /// Non-error transient status hint reported by a runner effect.
    StatusHint {
        /// Originating tab session id.
        session_id: String,
        /// Transient hint text.
        hint: String,
    },
    /// Generic transport or protocol failure for any effect.
    Error {
        /// Originating tab session id, when scoped to a session.
        session_id: Option<String>,
        /// Short context used in the error notice, for example `"prompt"`.
        context: &'static str,
        /// Failure from the client.
        error: ClientError,
    },
}

impl From<ClientError> for RpcOutcome {
    fn from(error: ClientError) -> Self {
        Self::Error {
            session_id: None,
            context: "client error",
            error,
        }
    }
}
