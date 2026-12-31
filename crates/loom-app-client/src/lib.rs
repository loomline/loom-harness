//! JSON-RPC client library for the loom app-server protocol.
//!
//! The client runs one reader task and one writer task over any async
//! read/write transport, multiplexes requests by id, and delivers protocol
//! notifications through an [`EventStream`].

mod client;
mod cursor;
mod error;
mod events;
mod interactions;

pub use client::{
    AppClient, ClientConfig, MAX_ATTACHMENT_BYTES, MAX_ATTACHMENT_CHUNK_BYTES,
    MAX_ATTACHMENT_CHUNKS, connect, connect_stream,
};
pub use cursor::{CursorAdvance, SessionCursor};
pub use error::ClientError;
pub use events::{ClientEvent, EventStream, TryRecvError};
pub use interactions::PendingInteractions;

pub use loom_protocol::board::{
    ArtifactListParams, ArtifactListResult, BoardAdjacencyEdgeDto, BoardListParams,
    BoardListResult, BoardMarkReadParams, BoardMarkReadResult, BoardPostDto, BoardPostParams,
    BoardPostResult, BoardReadParams, BoardReadResult, BoardSummary, NamedArtifactEntry,
};
pub use loom_protocol::events::{
    ContextUsage, DiagnosticEntry, DiagnosticLevel, ExtensionStateLevel, ExtensionStateSnapshot,
    ExtensionStateStatus, MessageDelta, RateLimitSnapshot, SessionEvent, SessionEventParams,
    SessionInfo, SessionUsageSummary, ToolUpdate, TruncatedOutput,
};
pub use loom_protocol::params::{
    ArtifactReadParams, AttachmentAbortParams, AttachmentBeginParams, AttachmentChunkParams,
    AttachmentCommitParams, ClientInfo, CommandCompleteParams, CommandListParams, CommandRunParams,
    DEFAULT_FILE_SEARCH_LIMIT, DEFAULT_SESSION_HISTORY_LIMIT, EXTENSION_API_VERSION,
    ExtensionListParams, ExtensionReloadParams, FileSearchCancelParams, FileSearchParams,
    InitializeParams, InitializeResult, InteractionResolveParams, MAX_FILE_SEARCH_LIMIT,
    MAX_FILE_SEARCH_QUERY_BYTES, MAX_SESSION_HISTORY_LIMIT, ModelListParams, PROTOCOL_VERSION,
    PermissionModeDescriptor, PermissionModeRisk, PromptContent, ResourceReloadParams,
    ServerCapabilities, ServerInfo, SessionCancelParams, SessionCompactParams,
    SessionContinueParams, SessionCreateParams, SessionDeleteParams, SessionDequeueInputParams,
    SessionForkParams, SessionHistoryParams, SessionListParams, SessionLoadParams,
    SessionPromptParams, SessionReadParams, SessionResumeParams, SessionSetLabelParams,
    SessionSetModelParams, SessionSetNameParams, SessionSetPermissionModeParams,
    SessionSetThinkingParams, SessionSubscribeParams, SessionSwitchLeafParams, SessionTreeParams,
    SessionUnsubscribeParams, StreamingBehavior, StreamingCapabilities, WorkspaceInfo,
};
pub use loom_protocol::results::{
    ActiveBackgroundWork, ActiveTurn, ArtifactReadResult, AttachmentAbortResult,
    AttachmentBeginResult, AttachmentBeginState, AttachmentChunkResult, AttachmentCommitResult,
    AttachmentRef, CancelStatus, CommandAction, CommandActionKind, CommandCompleteResult,
    CommandInfo, CommandKind, CommandListResult, CommandOutputAction, CommandRunResult,
    CompactStatus, DiagnosticSeverity, ExtensionInfo, ExtensionListResult, ExtensionReloadResult,
    FileSearchCancelResult, FileSearchMatch, FileSearchResult, InteractionResolveResult,
    InteractionResolveStatus, ModelCapabilitiesSummary, ModelListResult, ModelPricingSummary,
    ModelSummary, QueuedInputItem, ResourceDiagnosticInfo, ResourceReloadResult,
    SNAPSHOT_MESSAGE_LIMIT, SessionCancelResult, SessionCompactResult, SessionContinueResult,
    SessionDeleteResult, SessionDequeueInputResult, SessionForkResult, SessionHistoryResult,
    SessionIdResult, SessionListEntry, SessionListResult, SessionLoadResult, SessionPromptResult,
    SessionReadResult, SessionRelationship, SessionSetLabelResult, SessionSetModelResult,
    SessionSetNameResult, SessionSetPermissionModeResult, SessionSetThinkingResult, SessionStatus,
    SessionSubscribeResult, SessionSwitchLeafResult, SessionTreeNode, SessionTreeResult,
    SessionUnsubscribeResult, Snapshot, SnapshotMessage, ThemeDescriptor,
};
pub use loom_protocol::subsession::{SubsessionDescriptor, SubsessionPhase, SubsessionState};
pub use loom_protocol::tasks::{
    TaskDescriptor, TaskListParams, TaskListResult, TaskReadOutputParams, TaskReadOutputResult,
    TaskSendInputParams, TaskSendInputResult, TaskStopParams, TaskStopResult,
};
pub use loom_protocol::triggers::{
    TriggerGroup, TriggerItem, TriggerKind, TriggerListParams, TriggerListResult,
};
pub use loom_protocol::ui::{
    ExtensionUiAction, ExtensionUiCloseParams, ExtensionUiResolveParams, ExtensionUiResolveResult,
    ExtensionUiResourceMessageParams, ExtensionUiResourceMessageResult, ExtensionUiResponse,
    ExtensionUiShowParams, ExtensionUiUpdateParams, MAX_UI_ACTIONS, MAX_UI_CODE_BYTES,
    MAX_UI_DEPTH, MAX_UI_DOCUMENT_BYTES, MAX_UI_ID_BYTES, MAX_UI_LIST_ITEMS,
    MAX_UI_MULTI_SELECT_VALUES, MAX_UI_NODES, MAX_UI_OPTIONS, MAX_UI_TEXT_BYTES,
    MAX_UI_VALUE_BYTES, MAX_UI_VALUES, REASON_INVALID_UI_DOCUMENT, REASON_INVALID_UI_VALUES,
    UiAction, UiActionStyle, UiDocument, UiListItem, UiNode, validate_ui_document,
    validate_ui_response, validate_ui_response_for_document, validate_ui_values,
    validate_ui_values_for_document,
};
pub use loom_protocol::ui_descriptors::{
    ClientUiCapabilities, KeybindingHint, MAX_UI_CSP_ENTRIES, MAX_UI_CSP_ORIGIN_BYTES,
    MAX_UI_DESCRIPTOR_BYTES, MAX_UI_DESCRIPTORS, MAX_UI_RENDER_DESCRIPTORS,
    MAX_UI_RESOURCE_MESSAGE_BYTES, MAX_UI_RESOURCES, MAX_UI_STRUCTURED_CONTENT_BYTES,
    REASON_INVALID_UI_DESCRIPTOR, REASON_INVALID_UI_RESOURCE, REASON_UI_UNSUPPORTED,
    UiCapabilitySlot, UiCspPolicy, UiDescriptor, UiDescriptorLevel, UiDescriptorProgress,
    UiRenderDescriptor, UiRenderKind, UiRenderSlots, UiResourceDeclaration, UiResourceError,
    UiResourceMessage, UiResourcePermission, UiSlot, parse_client_ui_capabilities,
    parse_ui_resource_uri, validate_ui_descriptor, validate_ui_descriptors,
    validate_ui_render_descriptor, validate_ui_render_descriptors,
    validate_ui_resource_declaration, validate_ui_resource_message,
    validate_ui_resource_message_for_extension, validate_ui_resources,
};
pub use loom_protocol::{DEFAULT_MAX_FRAME_BYTES, RpcError, error_codes, methods};

pub use loom_core::{
    AgentEndReason, ApprovalMode, ApprovalReason, ArtifactRef, CommitSeq, CompactionOutcome,
    CompactionTrigger, ContentBlock, ContextTrust, ErrorKind, ExecutionFrame, ExecutionRef,
    GrantScope, InteractionKind, InteractionResolution, LoomError, MediaKind, MediaSource, Message,
    MessageProvenance, OperationKind, PendingInteraction, PermissionMode, RetryOutcome, Role,
    StopReason, ToolResult, Usage, UserInputQuestion,
};
