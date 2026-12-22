//! Generic extension session orchestration and package-layer discovery.
//!
//! Hosts inject an [`loom_ext::ExtensionHostFactory`] to enable extensions;
//! `loom-runtime` owns the neutral session-side orchestration: optional host
//! lifecycle and reload, scoped view aggregation, subagent definition
//! adaptation, resource merging/discovery hooks, and package-layer discovery
//! with injected language validation and `loom-packages` management helpers.

#[cfg(feature = "extensions")]
pub mod abi_services;
pub mod bus;
pub mod cache;
#[cfg(feature = "packages")]
pub mod packages;
pub mod resources;
pub mod session;

#[cfg(all(feature = "extensions", feature = "app-server"))]
pub use abi_services::RuntimeUiBrokerBridge;
#[cfg(feature = "extensions")]
pub use abi_services::{
    JOB_RECORD_KIND, ModelRuntimeContext, QueuedControlRequest, RuntimeExtensionController,
    RuntimeExtensionControllerBuilder, RuntimeInputAdmitter, RuntimeJobExecutor,
    RuntimeNestedToolService, RuntimeSessionControlService, RuntimeSessionLogService,
    UsageObserver, build_model_complete_sink, default_host_capabilities, recover_abandoned_jobs,
    scope_turn_callback,
};
pub use bus::ExtensionBusSink;
pub use cache::ExtensionCacheSink;
#[cfg(feature = "packages")]
pub use packages::{
    InstalledPackage, PackageDiagnostic, PackageLayer, PackageLayerOptions, build_package_manager,
    discover_installed_packages, discover_installed_packages_with_diagnostics,
    discover_package_layer, package_manager_config,
};
pub use resources::{
    ResourceMergeOptions, ResourcePolicyFn, merge_resource_sets, merge_resources,
    merge_resources_blocking,
};
pub use session::SessionExtensions;
