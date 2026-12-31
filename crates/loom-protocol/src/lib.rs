//! Wire layer for the loom app-server protocol: JSON-RPC 2.0 envelopes, an
//! LF-only line codec, and the serializable params, results, and streaming
//! event types. Contains no session, provider, or transport runtime logic.

pub mod board;
pub mod codec;
pub mod error_codes;
pub mod events;
pub mod jsonrpc;
pub mod methods;
pub mod params;
pub mod results;
pub mod schema;
pub mod subsession;
pub mod tasks;
pub mod triggers;
pub mod ui;
pub mod ui_descriptors;

pub use board::{
    ArtifactListParams, ArtifactListResult, BoardAdjacencyEdgeDto, BoardListParams,
    BoardListResult, BoardMarkReadParams, BoardMarkReadResult, BoardPostDto, BoardPostParams,
    BoardPostResult, BoardReadParams, BoardReadResult, BoardSummary, NamedArtifactEntry,
};
pub use codec::{
    DEFAULT_MAX_FRAME_BYTES, FrameError, is_blank, parse_frame_bytes, strip_line_ending,
};
#[cfg(feature = "io")]
pub use codec::{read_frame, write_frame};
pub use events::{
    ContextUsage, DiagnosticEntry, DiagnosticLevel, ExtensionStateLevel, ExtensionStateSnapshot,
    ExtensionStateStatus, MessageDelta, RateLimitSnapshot, SessionEvent, SessionEventParams,
    SessionInfo, SessionUsageSummary, ToolUpdate, TruncatedOutput,
};
pub use jsonrpc::{
    Incoming, JSONRPC_VERSION, Notification, Request, RequestId, Response, RpcError,
    parse_incoming, to_line, try_to_line,
};
pub use params::{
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
pub use results::{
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
    SessionUnsubscribeResult, Snapshot, SnapshotMessage,
};
pub use subsession::{SubsessionDescriptor, SubsessionPhase, SubsessionState};
pub use tasks::{
    TaskDescriptor, TaskListParams, TaskListResult, TaskReadOutputParams, TaskReadOutputResult,
    TaskSendInputParams, TaskSendInputResult, TaskStopParams, TaskStopResult,
};
pub use triggers::{TriggerGroup, TriggerItem, TriggerKind, TriggerListParams, TriggerListResult};

/// Re-exported core contract types so protocol-only clients (such as the
/// terminal frontend) do not need a direct `loom-core` dependency.
pub use loom_core::{
    AgentEndReason, ApprovalMode, ApprovalReason, ArtifactRef, CommitSeq, CompactionOutcome,
    CompactionTrigger, ContentBlock, ContextTrust, ErrorDisposition, ErrorKind, ErrorPhase,
    ErrorVisibility, ExecutionFrame, ExecutionRef, FailureOrigin, FailureRecord, GrantScope,
    InteractionKind, InteractionResolution, LoomError, MediaKind, MediaSource, Message,
    MessageProvenance, OperationKind, PendingInteraction, PermissionMode, RetryOutcome, Role,
    SideEffectState, StopReason, ToolFailure, ToolResult, Usage, UserInputQuestion,
};
pub use schema::{protocol_schema, protocol_schema_json};
pub use ui::{
    ExtensionUiAction, ExtensionUiCloseParams, ExtensionUiResolveParams, ExtensionUiResolveResult,
    ExtensionUiResponse, ExtensionUiShowParams, ExtensionUiUpdateParams, MAX_UI_DEPTH,
    MAX_UI_DOCUMENT_BYTES, MAX_UI_ID_BYTES, MAX_UI_LIST_ITEMS, MAX_UI_NODES, MAX_UI_OPTIONS,
    MAX_UI_TEXT_BYTES, MAX_UI_VALUE_BYTES, MAX_UI_VALUES, REASON_INVALID_UI_DOCUMENT,
    REASON_INVALID_UI_VALUES, UiDocument, UiListItem, UiNode, validate_ui_document,
    validate_ui_response, validate_ui_values,
};
pub use ui_descriptors::{
    ClientUiCapabilities, KeybindingHint, MAX_UI_CSP_ENTRIES, MAX_UI_CSP_ORIGIN_BYTES,
    MAX_UI_DESCRIPTOR_BYTES, MAX_UI_DESCRIPTORS, MAX_UI_RENDER_DESCRIPTORS,
    MAX_UI_RESOURCE_MESSAGE_BYTES, MAX_UI_RESOURCE_PERMISSIONS, MAX_UI_RESOURCES,
    MAX_UI_STRUCTURED_CONTENT_BYTES, REASON_INVALID_UI_DESCRIPTOR, REASON_INVALID_UI_RESOURCE,
    REASON_UI_UNSUPPORTED, UiCapabilitySlot, UiCspPolicy, UiDescriptor, UiDescriptorLevel,
    UiDescriptorProgress, UiRenderDescriptor, UiRenderKind, UiRenderSlots, UiResourceDeclaration,
    UiResourceError, UiResourceMessage, UiResourcePermission, UiSlot, parse_client_ui_capabilities,
    ui_unsupported, validate_ui_descriptor, validate_ui_descriptors, validate_ui_render_descriptor,
    validate_ui_render_descriptors, validate_ui_resource_declaration, validate_ui_resource_message,
    validate_ui_resources,
};
