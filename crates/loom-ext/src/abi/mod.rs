//! Pure, zero-I/O microkernel extension ABI.
//!
//! This module defines the language-agnostic contracts shared across all
//! extension runtimes (native Rust, scripting VMs, out-of-process RPC) and
//! host orchestrators:
//!
//! - [`origin`]: Validated extension identifiers and explicit origin variants.
//! - [`manifest`]: Language-agnostic TOML manifest parsing and validation.
//! - [`scope`]: Execution scopes and fail-closed per-scope capability policies.
//! - [`service`]: Structured host-service dispatch and standard service traits.
//! - [`contribution`]: Typed extension contributions and open custom slots.
//! - [`adapter`]: Unified async [`RuntimeAdapter`] and [`AdapterGeneration`].
//! - [`policy`]: Declarative host-owned [`BuiltinPolicy`] and disable sets.
//!
//! Purity invariant: nothing in this module imports `tokio`, `std::fs`,
//! layout/session/resource crates, or legacy `loom-ext` runtime modules.

pub mod adapter;
pub mod contribution;
pub mod manifest;
pub mod origin;
pub mod policy;
pub mod scope;
pub mod service;

#[cfg(test)]
mod tests;

pub use adapter::{
    AdapterGeneration, AdapterPreview, BusEnvelope, ExtensionLoadError, ExtensionLoadSpec,
    LifecycleEvent, RuntimeAdapter, SessionStartReason,
};
pub use contribution::{
    AbiCommand, CommandContext, CommandOutcome, CommandOutputMode, ExtensionContribution,
    ExtensionContributionSet, NamedMiddleware, ProviderContribution, ResourceContribution,
    ResourceKind, RichCommandSpec, RpcMethodContribution, ToolContribution,
    validate_tool_read_only_consistency,
};
pub use manifest::{ABI_API_VERSION, AbiManifest, DependencySpec, parse_abi_manifest_toml};
pub use origin::{ExtensionId, ExtensionOrigin};
pub use policy::{
    BuiltinDisableSet, BuiltinKind, BuiltinPolicy, BuiltinPolicyEntry, parse_builtin_selector,
};
pub use scope::{AbiExecutionScope, AgentKind, ScopePolicy, validate_capability_token};
pub use service::{
    BusService, CacheService, HostServiceRouter, InputAdmissionPredicate, InputAdmissionService,
    InputDelivery, InputOutcome, InputReceipt, InputRefusal, InputRequest, InputVisibility,
    JobService, NestedToolService, SERVICE_BUS, SERVICE_CACHE, SERVICE_INPUT_ADMISSION,
    SERVICE_JOBS, SERVICE_NESTED_TOOL, SERVICE_SESSION_CONTROL, SERVICE_SESSION_LOG, SERVICE_UI,
    ServiceCall, ServiceError, ServiceHandler, SessionControlService, SessionLogService,
    TerminalRefusal, TransientRefusal, UiService,
};
