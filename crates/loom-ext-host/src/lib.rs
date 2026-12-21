//! Optional microkernel extension orchestration host for `loom-harness`.
//!
//! Coordinates one or more [`loom_ext::abi::RuntimeAdapter`] implementations
//! under a single generation clock, enforces all capability/scope/provenance/
//! ownership checks centrally via [`ScopedServiceRouter`], and provides lazy,
//! zero-OS-thread implementations of the standard optional host services.

pub mod composite;
pub mod router;
pub mod services;
pub mod static_adapter;

pub use composite::{
    AllowAllReloadPolicy, CompositeExtensionHost, CompositeHostBuilder, ExtensionSource,
    FailOnAnyErrorPolicy, InMemoryExtensionSource, ReloadPolicy, ReloadReport,
};
pub use router::{ScopePolicyResolver, ScopedServiceRouter};
pub use services::{
    BusDispatcher, DEFAULT_JOB_LOG_NAMESPACE, DefaultInputAdmissionService, FsCacheService,
    InputAdmitter, JobCompletionSink, JobExecutor, JobRecord, JobStatus, LazyBusService,
    MemoryCacheService, ScopedJobService, ScopedUiService, SessionActivity, UiBrokerBackend,
    decode_cache_segment, encode_cache_segment,
};
pub use static_adapter::{NativeExtension, StaticAdapterGeneration, StaticRustAdapter};
