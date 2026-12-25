//! Generic extension session orchestration and package-layer discovery.
//!
//! Hosts attach extensions through [`ExtensionHostSpec`] on
//! [`SessionOptions`](crate::SessionOptions); `loom-runtime` owns the neutral
//! session-side orchestration: controller wiring, lifecycle dispatch, reload,
//! resource merging/discovery hooks, and package-layer discovery with injected
//! language validation and `loom-packages` management helpers.

#[cfg(feature = "extensions")]
pub mod abi_services;
#[cfg(feature = "packages")]
pub mod packages;
pub mod resources;
#[cfg(feature = "extensions")]
pub mod spec;

#[cfg(all(feature = "extensions", feature = "app-server"))]
pub use abi_services::RuntimeUiBrokerBridge;
#[cfg(feature = "extensions")]
pub use abi_services::{
    JOB_RECORD_KIND, ModelControlRequest, ModelControlSnapshot, ModelRuntimeContext,
    QueuedControlRequest, QueuedModelControlRequest, RuntimeExtensionController,
    RuntimeExtensionControllerBuilder, RuntimeInputAdmitter, RuntimeJobExecutor,
    RuntimeModelControlService, RuntimeNestedToolService, RuntimeSessionControlService,
    RuntimeSessionLogService, RuntimeSubagentService, RuntimeToolCatalogService,
    RuntimeToolControlService, SessionHandoffCallback, SessionToolRegistry, SubagentControlPort,
    TOOL_CONTROL_METADATA_KEY, TOOL_CONTROL_METADATA_NAMESPACE, ToolControlState, UsageObserver,
    build_model_complete_sink, default_host_capabilities, persist_tool_control,
    read_persisted_tool_control, recover_abandoned_jobs, scope_turn_callback,
};
#[cfg(all(feature = "extensions", feature = "collab"))]
pub use abi_services::{RuntimeBoardService, RuntimeMilestoneArtifactsService};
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
#[cfg(feature = "extensions")]
pub use spec::{
    CompositeRuntimeSource, ExtensionAdapterFactory, ExtensionHostSpec, ExtensionSourceContext,
    ExtensionSourceOutput, InMemoryRuntimeSource, RuntimeExtensionSource,
};
