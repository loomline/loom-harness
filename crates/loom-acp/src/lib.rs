//! Agent Client Protocol (ACP) adapter over the loom harness.
//!
//! ACP is a separate external adapter boundary: this crate owns its JSON-RPC
//! wire types and line codec, dispatches ACP requests to an [`AcpBackend`],
//! and ships [`AppClientBackend`] to bridge to a loom app-server through
//! `loom-app-client`. The internal app-server protocol is unchanged.

pub mod app_client;
pub mod backend;
pub mod error;
mod mapper;
mod mapper_errors;
pub mod protocol;
pub mod server;
pub mod wire;

pub use app_client::{AppClientBackend, default_client_config};
pub use backend::{AcpBackend, AcpEventSink};
pub use error::{AcpError, error_codes};
pub use protocol::{
    AcpEvent, AcpPromptBlock, AcpStopReason, AgentCapabilities, AuthenticateParams, ContentBlock,
    EmptyResult, InitializeParams, InitializeResult, PROTOCOL_VERSION, PermissionOption,
    PermissionOptionKind, PermissionToolCall, PlanEntry, PlanEntryPriority, PlanEntryStatus,
    PromptCapabilities, RequestPermissionOutcome, RequestPermissionParams, RequestPermissionResult,
    SessionCancelParams, SessionLoadParams, SessionNewParams, SessionNewResult,
    SessionPromptParams, SessionPromptResult, SessionUpdate, SessionUpdateParams, ToolCallContent,
    ToolCallStatus, ToolKind, methods,
};
pub use server::{AcpServer, AcpServerConfig, serve_acp};
pub use wire::{
    DEFAULT_MAX_FRAME_BYTES, FrameError, Incoming, Notification, Request, RequestId, Response,
    RpcError, parse_frame_bytes, parse_incoming, read_frame, to_line, write_frame,
};
