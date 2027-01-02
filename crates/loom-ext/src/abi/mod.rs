//! Pure, zero-I/O microkernel extension ABI.
//!
//! This module defines the language-agnostic contracts shared across all
//! extension runtimes (native Rust, scripting VMs, out-of-process RPC) and
//! host orchestrators:
//!
//! - [`origin`]: Validated extension identifiers and explicit origin variants.
//! - [`capability`]: Capability tokens, host capability sets, and grants.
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
pub mod capability;
pub mod contribution;
pub mod custom_points;
pub mod manifest;
pub mod metadata;
pub mod origin;
pub mod policy;
pub mod runtime_types;
pub mod scope;
pub mod service;
pub mod wire;
pub mod wire_codec;

#[cfg(test)]
mod tests;

pub use adapter::{
    AdapterGeneration, AdapterPreview, BusDispatchRequest, BusEnvelope, ExtensionLoadError,
    ExtensionLoadSpec, ExtensionRuntimeInfo, LifecycleDispatchRequest, LifecycleEvent,
    LoadGenerationRequest, MiddlewareKind, RuntimeAdapter, RuntimeSupportMatrix,
    ScopedContributionsRequest, SessionShutdownReason, SessionStartReason,
};
pub use capability::{
    ARTIFACTS_READ, ARTIFACTS_WRITE, BOARD_READ, BOARD_WRITE, BUS_DRAIN, CACHE_READ, CACHE_WRITE,
    COMMAND_REGISTER, COMPACTION_REGISTER, CONTEXT_READ, CapabilityGrant, CapabilitySet,
    EVENT_PUBLISH, EVENT_SUBSCRIBE, HOOK_REGISTER, HostCapabilities, INPUT_ADMIT, JOBS_CANCEL,
    JOBS_READ, JOBS_SUBMIT, MCP_REGISTER, MIDDLEWARE_REGISTER, MODEL_CALL, MODEL_CONTROL,
    MODEL_READ, MODEL_REQUEST, PROMPT_MODIFY, PROVIDER_REGISTER, RESOURCE_REGISTER,
    SESSION_CONTROL, SESSION_HANDOFF, SESSION_READ, SESSION_WRITE, SKILL_REGISTER,
    STANDARD_CAPABILITIES, STATE_WRITE, SUBAGENT_CONTROL, SUBAGENT_REGISTER, TASKS_READ,
    TASKS_WRITE, TEMPLATE_REGISTER, THEME_REGISTER, TIMER_SCHEDULE, TOOL_EXECUTE, TOOL_INTERCEPT,
    TOOL_REGISTER, TOOLS_CONTROL, TOOLS_READ, TURN_READ, TURN_REQUEST, UI_DESCRIPTOR, UI_REQUEST,
    UI_RESOURCE, required_data_plane_capability, required_middleware_capability,
};
pub use contribution::{
    ALL_MIDDLEWARE_POINTS, AbiCommand, AbiCompactionHandler, AbiCompactionRequest,
    AbiCompactionResult, AbiResourceDiscoveryHook, AbiSessionMutationHandler,
    CommandCompletionItem, CommandContext, CommandOutcome, CommandOutputMode,
    ExtensionContribution, ExtensionContributionSet, HookContribution,
    MAX_COMMAND_COMPLETION_ITEMS, MAX_COMMAND_COMPLETION_TEXT_BYTES, McpServerContribution,
    NamedMiddleware, PromptSectionContribution, ProviderContribution, ResourceContribution,
    ResourceKind, RichCommandSpec, RpcMethodContribution, SessionMutation, SessionMutationDecision,
    ToolContribution, ToolGroupContribution, check_session_mutation, clamp_command_completion_text,
    sanitize_command_completion_items, validate_tool_read_only_consistency,
};
pub use custom_points::{
    AbiCustomPointHandler, CompiledSchema, CustomPointContribution, CustomPointDescriptor,
    CustomPointKind, CustomPointOutcome, RESERVED_BUILTIN_EVENT_NAMES, is_reserved_point_name,
};
pub use loom_ui_contract::KeybindingHint;
pub use manifest::{
    ABI_API_VERSION, AbiManifest, ApiVersionRange, DependencySpec, HOST_VERSION, HostCompatibility,
    PackageMetadata, parse_abi_manifest_toml, topological_abi_extension_order, validate_config,
    validate_config_schema,
};
pub use metadata::{
    ExtensionEntryMetadata, ExtensionMetadataView, ProviderMetadata, RpcMethodMetadata,
    ToolMetadata,
};
pub use origin::{ExtensionId, ExtensionOrigin};
pub use policy::{
    BuiltinDisableSet, BuiltinKind, BuiltinPolicy, BuiltinPolicyEntry, parse_builtin_selector,
};
pub use runtime_types::{
    DEFAULT_MAX_CONSECUTIVE_TURNS, DEFAULT_MAX_PENDING_INPUTS, DEFAULT_MODEL_JOB_TIMEOUT_MS,
    ExtensionRuntimeSettings, ExtensionWakeInput, SessionControlRequest,
};
pub use scope::{
    AbiExecutionScope, AbiExecutionView, AgentKind, BackgroundWorkSummary, CallLease,
    CallLeaseClaims, ScopePolicy, validate_capability_token,
};
pub use service::{
    BusService, CacheService, DenyAllPreviewRouter, HostServiceRouter, InputAdmissionPredicate,
    InputAdmissionService, InputDelivery, InputOutcome, InputReceipt, InputRefusal, InputRequest,
    InputVisibility, JobService, NestedToolService, SERVICE_ARTIFACTS, SERVICE_BOARD, SERVICE_BUS,
    SERVICE_CACHE, SERVICE_INPUT_ADMISSION, SERVICE_JOBS, SERVICE_MODEL_CONTROL,
    SERVICE_NESTED_TOOL, SERVICE_SESSION_CONTROL, SERVICE_SESSION_LOG, SERVICE_SUBAGENT,
    SERVICE_TASKS, SERVICE_TIMER, SERVICE_TOOL_CATALOG, SERVICE_TOOL_CONTROL, SERVICE_UI,
    ServiceCall, ServiceError, ServiceHandler, SessionControlService, SessionLogService,
    TerminalRefusal, TransientRefusal, UiBrokerBackend, UiService,
};
pub use wire::{
    CANONICAL_HOOK_NAMES, HookMatcher, InputClaimOutcome, MAX_BOUNDARY_ENTRIES_PER_BATCH,
    MAX_BOUNDARY_ENTRY_BYTES, MAX_SUSPEND_CHECKPOINT_BYTES, ModelCallDecision, ModelRequestPatch,
    PendingBoundaryEntry, StreamMode, ToolCallDecision, ToolGate, ToolResultAction,
    ToolSuspendContext, TurnControl, TurnEndAction, Verdict, WireError, WireModelSelectionAction,
    WireSessionMutationDecision, WireToolCallPayload, WireToolLoadoutPatch, WireToolResult,
    WireToolSpec, apply_tool_loadout_value, decode_and_apply_model_selection,
    decode_before_settle_reply, decode_compact_summary_reply, decode_input_claim_reply,
    decode_model_call_decision, decode_tool_call_decision, decode_turn_end_reply,
    decode_verdict_reply, encode_model_request, encode_tool_loadout, hook_points_for_name,
    parse_tool_loadout_patch, parse_tool_suspend_payload, primary_hook_point_for_name,
    validate_boundary_entries,
};
