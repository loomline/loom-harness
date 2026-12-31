//! Host runtime for the loom app-server protocol.
//!
//! [`serve`] owns one JSON-RPC connection over a bidirectional byte stream,
//! translates host-provided [`SessionBackend`] events into protocol
//! `session/event` notifications, and implements resume/replay, approvals,
//! uploads, and artifact reads. Apps plug in a [`BackendFactory`] so this
//! crate stays independent of concrete tools and providers.

// Protocol handlers return `Result<_, RpcError>`, and `RpcError` embeds the
// full `LoomError` payload by design; boxing every error would ripple through
// the protocol surface for no practical gain.
#![allow(clippy::result_large_err)]

pub mod attachment_processor;
pub mod attachments;
pub mod authorizer;
pub mod backend;
pub mod board;
pub mod broker;
pub mod error;
pub mod extension_ui;
pub mod facets;
pub mod handlers;
pub mod journal;
pub mod ownership;
mod ownership_correlation;
mod ownership_idempotency;
mod ownership_timers;
pub mod permission_control;
pub mod runtime;
pub mod search;
pub mod server;
pub mod task_control;
pub mod translate;
pub mod turn;

pub use attachment_processor::{
    AttachmentOwnership, AttachmentProcessor, DefaultAttachmentProcessor,
    PassthroughAttachmentProcessor, ProcessedAttachment,
};
pub use authorizer::{
    ActionAuthorizer, MAX_ACTION_SUMMARY_BYTES, PrivilegedAction, PrivilegedActionKind,
};
pub use backend::{
    ApprovalRecorder, AsyncBackendFactory, BackendCapabilities, BackendFactory, BackendRequest,
    ChildEventSerializer, CommandCompleter, CompactReport, ContextEventDrainer,
    ExtensionContentDrainer, MethodGate, ModelSwitchHandle, ModelSwitchOutcome, RememberedApproval,
    SessionBackend, SteerSink, SubsessionControl, WakeInput, sync_backend_factory,
};
pub use board::{ArtifactListProvider, BoardProvider};
pub use extension_ui::{
    DEFAULT_EXTENSION_UI_TIMEOUT, ExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest,
    ProtocolExtensionUiBroker, REASON_EXTENSION_UI_UNSUPPORTED, filter_descriptors_for_client,
    filter_resources_for_client,
};
pub use facets::{
    CommandFacet, ControlFacet, ExtensionFacet, REASON_METHOD_NOT_FOUND, REASON_UNSUPPORTED_FACET,
    UiFacet, method_not_found_error, unsupported_facet_error,
};
pub use handlers::{MethodHandler, MethodOutcome};
pub use ownership::SessionOwnershipRegistry;
pub use ownership_timers::{DEFAULT_IDLE_RUNTIME_TTL, SessionDetachPolicy};
pub use permission_control::{ApprovalScopePlan, PermissionModeSwitchHandle};
pub use server::{
    LiveSessionDecorator, ServerConfig, SessionListDecorator, TriggerProvider, serve, serve_async,
};
pub use task_control::{TaskControl, TaskEventSink, is_active_task_state};
