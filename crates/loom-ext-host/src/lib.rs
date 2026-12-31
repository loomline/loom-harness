//! Optional microkernel extension orchestration host for `loom-harness`.
//!
//! Coordinates one or more [`loom_ext::abi::RuntimeAdapter`] implementations
//! under a single generation clock, enforces all capability/scope/provenance/
//! ownership checks centrally via [`ScopedServiceRouter`], and provides lazy,
//! zero-OS-thread implementations of the standard optional host services.

pub mod composite;
pub mod custom_points;
pub mod hook_guard;
pub mod lease;
pub mod participant;
pub mod partitioned_adapter;
pub mod reload;
pub mod router;
pub mod services;
pub mod static_adapter;
mod static_lease_wrappers;

pub use composite::{
    AllowAllReloadPolicy, CompositeExtensionHost, CompositeHostBuilder, ExtensionSource,
    FailOnAnyErrorPolicy, InMemoryExtensionSource, ReloadPolicy, ReloadReport, ScopedContributions,
};
pub use custom_points::current_custom_point_lease;
pub use hook_guard::{
    FilteredPointHook, FilteredPointMiddleware, validate_contribution_capabilities,
    validate_resource_capabilities, wrap_contribution_hooks, wrap_contribution_middlewares,
};
pub use lease::{CallLeaseGuard, CallLeaseRegistry};
pub use participant::{GenerationCommitContext, GenerationParticipant, ParticipantState};
pub use partitioned_adapter::PartitionedRuntimeAdapter;
pub use reload::{GrantedCapabilities, PreparedReload};
pub use router::{ScopePolicyResolver, ScopedServiceRouter};
pub use services::{
    BusDispatcher, DEFAULT_JOB_LOG_NAMESPACE, DEFAULT_MAX_CONSECUTIVE_TURNS,
    DEFAULT_MAX_PENDING_INPUTS, DEFAULT_MODEL_JOB_TIMEOUT_MS, DefaultInputAdmissionService,
    ExtensionRuntimeSettings, ExtensionWakeInput, FsCacheService, InputAdmitter, JobCompletionSink,
    JobExecutor, JobRecord, JobStatus, LazyBusService, LazyTimerService, MemoryCacheService,
    ScheduleTimerRequest, ScopedJobService, ScopedUiService, SessionActivity,
    SessionControlRequest, TimerFiredSink, TimerInfo, UiBrokerBackend, decode_cache_segment,
    encode_cache_segment,
};
pub use static_adapter::{NativeExtension, StaticAdapterGeneration, StaticRustAdapter};
