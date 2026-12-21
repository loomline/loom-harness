//! Optional out-of-process extension host over JSON-RPC 2.0 on stdio.
//!
//! `loom-ext-rpc` lets non-Lua extensions run as separate processes while
//! reusing the manifest, capability grant, config schema, tool metadata,
//! tool-schema validation, cancellation, and event contracts from
//! `loom-ext` and `loom-core`.
//!
//! # Security boundary
//!
//! A child process is **not** a security sandbox. It runs as the same user as
//! the host, can read and write whatever that user can, and can execute any
//! command the launch configuration names. The process boundary provides
//! language isolation (any runtime able to speak newline-delimited JSON-RPC)
//! and fault isolation (a crashing extension does not crash the host). The
//! declared manifest capabilities are recorded and forwarded to the extension
//! for consent and provenance; they are not an operating-system confinement
//! mechanism.
//!
//! # Lifecycle
//!
//! [`register_rpc_extension`] validates the manifest, capability grant, and
//! config, spawns the child, sends the `initialize` handshake, and registers
//! the advertised tools, commands, and event handlers through a
//! capability-checked [`loom_ext::ExtensionApi`]. [`load_rpc_generation`] is a
//! convenience wrapper that begins and publishes an extension generation on an
//! [`loom_ext::ExtensionHost`]. [`RpcProcess`] is the lower-level transport and
//! process handle.
//!
//! Cancellation sends `$/cancel` with the tool `call_id`, returns a cancelled
//! result promptly, and ignores late child responses. Timeouts, protocol
//! errors, child crashes, and process exits fail closed with structured
//! [`loom_core::LoomError`] values. Dropping [`RpcExtension`] or
//! [`RpcProcess`] closes stdin, waits the shutdown grace period, then kills and
//! reaps the child; there is no automatic restart.

pub mod adapter;
mod codec;
mod command;
mod connection;
mod event;
mod extension;
mod process;
mod protocol;
mod tool;

pub use adapter::{
    AbiCommandCallParams, AbiCommandDescriptor, AbiInitializeParams, AbiInitializeResult,
    AbiToolCallParams, DEFAULT_ABI_REQUEST_TIMEOUT_MS, DEFAULT_ABI_STARTUP_TIMEOUT_MS,
    HookCallParams, HookDecisionResponse, MiddlewareDescriptor, MiddlewareModelCallParams,
    MiddlewareModelCallResponse, RPC_RUNTIME_KIND, RpcAdapterGeneration, RpcLaunchSpec,
    RpcLimitsConfig, RpcMethodDescriptor, RpcRuntimeAdapter, SUPPORTED_RPC_HOOKS,
    ServiceInvokeParams, UNSUPPORTED_RPC_CAPABILITIES,
};
pub use extension::{
    DEFAULT_REQUEST_TIMEOUT, DEFAULT_STARTUP_TIMEOUT, RpcExtension, RpcExtensionOptions,
    load_rpc_generation, register_rpc_extension,
};
pub use process::{
    DEFAULT_MAX_STDERR_LINE_BYTES, DEFAULT_SHUTDOWN_GRACE, RpcExit, RpcLimits, RpcProcess,
    RpcProcessConfig,
};
pub use protocol::{
    CANCELLED_ERROR_CODE, CancelParams, CommandCallParams, CommandCallResult, CommandDescriptor,
    EventNotificationParams, InitializeParams, InitializeResult, ProgressParams,
    RPC_PROTOCOL_VERSION, RpcErrorObject, RpcId, ToolCallParams, ToolCallResult, ToolDescriptor,
    error_codes,
};
