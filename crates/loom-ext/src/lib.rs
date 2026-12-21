//! Runtime extension contracts, registry, host abstraction, and session
//! runtime for loom-harness.
//!
//! This crate is the single extension API shared by Rust built-in extensions
//! and external extension hosts. It owns ordered registries, the
//! [`ExtensionRuntimeHost`]/[`ExtensionHostFactory`] contract used by hosts to
//! plug in a concrete runtime, and the provider-agnostic
//! [`extension_session::ExtensionRuntime`] wiring (input admission, state
//! updates, wake queue, jobs, and execution scopes). It carries no scripting
//! runtime, network, or application dependency: host applications discover
//! packages, read files, and own persistence through [`EntrySink`] and the
//! host factory traits, while `loom-script` implements the Lua host and
//! `loom-coding-agent` injects the chosen factory per session.
//!
//! # Manifests and capabilities
//!
//! [`parse_manifest_toml`] validates a TOML manifest from a string. Unknown
//! top-level keys are tolerated; missing required fields, wrong types, unsafe
//! relative paths, malformed versions, invalid hashes, malformed capability
//! tokens, and incompatible API version ranges fail with structured
//! [`loom_core::LoomError`] values. An omitted `api_version` means exactly
//! [`EXTENSION_API_VERSION`].
//!
//! Every extension declares `requires` capability tokens (`category:value`).
//! [`CapabilityGrant::from_manifest`] checks each token against
//! [`HostCapabilities`] and fails closed with `missing requirement: <token>`
//! when the host does not support it. At call time each registration method on
//! [`ExtensionApi`] requires its operation token (for example
//! [`TOOL_REGISTER`] or [`SESSION_WRITE`]); a missing token returns a
//! permission error and registers nothing.
//!
//! # Registration and snapshots
//!
//! [`ExtensionHost`] owns an immutable [`ExtensionSnapshot`] per generation.
//! [`ExtensionHost::begin_generation`] activates the next generation and yields
//! an [`ExtensionBuilder`]; [`ExtensionHost::publish`] swaps a finished
//! snapshot atomically. Registration order is load order then registration
//! order within each extension. Tools, commands, providers, skills, templates,
//! and extension-defined values override earlier registrations by name (last
//! wins, ordered by the winning registration); hooks, middleware, and event
//! handlers append in registration order. Unregistering a winner removes it
//! without re-revealing overridden entries.
//!
//! Contexts and registration handles carry their generation. Once a newer
//! generation is active, `append_entry`, registration calls, and `unregister`
//! on older handles fail with an error containing `stale extension
//! generation`. Old snapshots remain usable for in-flight reads and dispatch.
//!
//! # Event ordering and errors
//!
//! [`notify_event`] invokes matching [`EventHandler`]s in registration order
//! and logs/swallows errors so every handler runs; [`dispatch_event`] is the
//! strict variant that stops at the first error. [`run_session_start`] and
//! [`run_session_shutdown`] call extension lifecycle hooks in load order and
//! then notify the corresponding event handlers. Transform-style behavior is
//! not part of this crate: hooks and middleware are returned as core
//! [`loom_core::HookRegistry`] / [`loom_core::MiddlewareRegistry`] composition
//! helpers so core fail-closed semantics (first non-`Continue` hook decision
//! wins) remain authoritative.

pub mod abi;
mod api;
mod bus;
mod cache;
mod capability;
mod context;
mod event;
pub mod extension_session;
mod host;
pub mod host_runtime;
mod lifecycle;
mod lock;
mod manifest;
mod nested_tool;
mod registry;
mod runtime;
mod settled;
mod ui;
mod ui_descriptors;

pub use api::{
    CommandHandler, CommandInfo, Extension, ExtensionApi, ExtensionId, ExtensionValue,
    RegisteredCommand, RegisteredSkill, RegisteredTemplate, RegistrationHandle, RegistrationId,
};
pub use bus::{BusHandler, BusSink, publish_bus_event, validate_bus_topic};
pub use cache::{CacheSink, EphemeralStore};
pub use capability::{
    CACHE_READ, CACHE_WRITE, COMMAND_REGISTER, CapabilityGrant, CapabilitySet, EVENT_PUBLISH,
    EVENT_SUBSCRIBE, HOOK_REGISTER, HostCapabilities, MIDDLEWARE_REGISTER, MODEL_CALL,
    PROVIDER_REGISTER, RESOURCE_REGISTER, SESSION_CONTROL, SESSION_READ, SESSION_WRITE,
    SKILL_REGISTER, STANDARD_CAPABILITIES, STATE_WRITE, SUBAGENT_REGISTER, TEMPLATE_REGISTER,
    TOOL_EXECUTE, TOOL_REGISTER, TURN_REQUEST, UI_REQUEST, UI_RESOURCE, validate_capability_token,
};
pub use context::{CommandContext, EntrySink, ExtensionContext, GenerationClock};
pub use event::{
    EventHandler, EventKind, ExtensionEvent, Generation, SessionShutdownReason, SessionStartReason,
};
pub use host::{
    ExtensionBuilder, ExtensionHost, GenerationHost, dispatch_event, dispatch_event_with_scope,
    notify_event, notify_event_with_scope, run_session_shutdown, run_session_start,
};
pub use host_runtime::{
    ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo, ExtensionHostRequest,
    ExtensionRuntimeHost, ScopedExtensionRuntime,
};
pub use lifecycle::{
    SessionControlSink, SessionMutation, SessionMutationDecision, SessionMutationHandler,
    check_session_mutation,
};
pub use manifest::{
    ApiVersionRange, DEFAULT_ENTRY, EXTENSION_API_VERSION, ExtensionManifest, HOST_VERSION,
    HostCompatibility, PackageMetadata, parse_manifest_toml, topological_extension_order,
    validate_config, validate_config_schema,
};
pub use nested_tool::{ActiveToolCall, NestedToolExecutor, NestedToolOptions, NestedToolRequest};
pub use registry::{
    ExtensionError, ExtensionInfo, ExtensionRegistry, ExtensionSet, ExtensionSnapshot,
};
pub use runtime::{
    AgentKind, BackgroundWorkSummary, EventScope, ExecutionScope, ExtensionContentVisibility,
    ExtensionReadEntry, ExtensionStateLevel, ExtensionStateStatus, InputDelivery, InputOutcome,
    InputRefusal, InputVisibility, JobInfo, JobStatus, ModelCompleteRequest, ModelJobSink,
    ModelJobStatus, RuntimeInputRequest, RuntimeInputSink, SessionBookmarkInfo,
};
pub use settled::{SettledHandler, SettledRequest, collect_settled_requests};
pub use ui::{
    ExtensionUiAction, ExtensionUiBroker, ExtensionUiHandle, ExtensionUiRequest,
    ExtensionUiResponse, MAX_UI_DOCUMENT_BYTES, MAX_UI_ID_BYTES, MAX_UI_TEXT_BYTES, UiDocument,
    UiListItem, UiNode,
};
pub use ui_descriptors::{
    ClientUiCapabilities, MAX_UI_CSP_ENTRIES, MAX_UI_CSP_ORIGIN_BYTES, MAX_UI_DESCRIPTOR_BYTES,
    MAX_UI_DESCRIPTORS, MAX_UI_RENDER_DESCRIPTORS, MAX_UI_RESOURCE_MESSAGE_BYTES, MAX_UI_RESOURCES,
    MAX_UI_STRUCTURED_CONTENT_BYTES, REASON_INVALID_UI_DESCRIPTOR, REASON_INVALID_UI_RESOURCE,
    REASON_UI_UNSUPPORTED, UiCapabilitySlot, UiCspPolicy, UiDescriptor, UiDescriptorLevel,
    UiDescriptorProgress, UiDescriptorSink, UiRenderDescriptor, UiRenderKind,
    UiResourceDeclaration, UiResourceError, UiResourceMessage, UiResourcePermission, UiSlot,
    parse_client_ui_capabilities, ui_unsupported, validate_ui_descriptor, validate_ui_descriptors,
    validate_ui_render_descriptor, validate_ui_render_descriptors,
    validate_ui_resource_declaration, validate_ui_resource_message, validate_ui_resources,
};
