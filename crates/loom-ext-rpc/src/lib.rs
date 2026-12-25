//! Optional out-of-process extension host over JSON-RPC 2.0 on stdio.
//!
//! `loom-ext-rpc` implements [`loom_ext::abi::RuntimeAdapter`] as
//! [`RpcRuntimeAdapter`], letting non-Lua extensions run as separate processes
//! while reusing the ABI manifest, capability negotiation, config schema, tool
//! metadata, cancellation, hook, middleware, bus, and host-service contracts
//! from `loom-ext::abi` and `loom-core`.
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
//! [`RpcRuntimeAdapter`] validates manifests, config schemas, and capability
//! grants against explicit host capabilities, spawns each child in its own OS
//! process group, performs the bidirectional `initialize` handshake, and
//! returns an [`RpcAdapterGeneration`] exposing typed tools, commands, hooks,
//! middlewares, custom slots, and namespaced RPC methods.
//!
//! Cancellation sends `$/cancel` on a prioritized lane, returns a cancelled
//! result promptly, and ignores late child responses. Timeouts, protocol
//! errors, child crashes, and process exits fail closed with structured
//! [`loom_core::LoomError`] values. Shutting down an [`RpcAdapterGeneration`]
//! notifies each child, closes stdin, waits the shutdown grace period, and
//! terminates the process group so orphaned grandchildren cannot hang teardown.
//! Dropping a generation without shutting it down kills the process group as a
//! synchronous backstop. There is no automatic restart.

pub mod adapter;
mod codec;
mod process;
mod protocol;

pub use adapter::{
    AbiCommandCallParams, AbiCommandCompleteParams, AbiCommandDescriptor, AbiInitializeParams,
    AbiInitializeResult, AbiToolCallParams, DEFAULT_ABI_REQUEST_TIMEOUT_MS,
    DEFAULT_ABI_STARTUP_TIMEOUT_MS, HookCallParams, HookDecisionResponse,
    MAX_RPC_VIRTUAL_RESOURCE_BYTES, MAX_RPC_VIRTUAL_RESOURCE_ENTRIES, MiddlewareCompactionParams,
    MiddlewareDescriptor, MiddlewareModelCallParams, MiddlewareModelCallResponse,
    MiddlewareSystemPromptParams, RPC_RUNTIME_KIND, RpcAdapterGeneration, RpcHookDescriptor,
    RpcLaunchSpec, RpcLimitsConfig, RpcMethodDescriptor, RpcProviderDescriptor, RpcResourceKind,
    RpcResourceSpec, RpcRuntimeAdapter, SUPPORTED_RPC_HOOKS, SUPPORTED_RPC_MIDDLEWARE_POINTS,
    ServiceInvokeParams, UNSUPPORTED_RPC_CAPABILITIES,
};
pub use process::{DEFAULT_MAX_STDERR_LINE_BYTES, DEFAULT_SHUTDOWN_GRACE, RpcExit};
pub use protocol::{
    CANCELLED_ERROR_CODE, CancelParams, CommandCallResult, ProgressParams, RPC_PROTOCOL_VERSION,
    RpcErrorObject, RpcId, ToolCallResult, ToolDescriptor, error_codes,
};
