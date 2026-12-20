//! Host abstraction for extension runtimes.
//!
//! A host application supplies an [`ExtensionHostFactory`] that builds an
//! [`ExtensionRuntimeHost`] for a session. The host owns extension discovery
//! and lifetime; `loom-ext` only defines the snapshot, scoped views, metadata,
//! lifecycle, and reload surface the session layer consumes. Implementations
//! may embed a scripting runtime, run extensions out of process, or provide
//! static Rust extensions.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{Hook, LoomError, Middleware, ModelProvider, Tool, ToolOrigin};
use loom_layout::WorkspaceLayout;
use loom_resources::ResourceDiscoveryHook;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    BusSink, CacheSink, CommandInfo, EntrySink, ExecutionScope, ExtensionSnapshot,
    ExtensionUiBroker, ExtensionValue, HostCapabilities, ModelJobSink, NestedToolExecutor,
    RegisteredSkill, RegisteredTemplate, RuntimeInputSink, SessionControlSink,
    SessionShutdownReason, SessionStartReason, UiDescriptorSink,
};

/// One contained load or runtime error reported by an extension host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionHostError {
    /// Script path for load errors, or a callback source label for runtime
    /// errors.
    pub source: String,
    /// Human-readable error details.
    pub message: String,
}

impl fmt::Display for ExtensionHostError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.source, self.message)
    }
}

impl std::error::Error for ExtensionHostError {}

/// Metadata for one planned or loaded extension, including load errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtensionHostInfo {
    pub id: String,
    pub name: String,
    pub version: String,
    /// Script entry path or manifest path for load errors.
    pub source: String,
    pub api_version: Option<String>,
    /// Effective capability grant tokens.
    pub capabilities: Vec<String>,
    /// Errors recorded while loading this extension.
    pub errors: Vec<ExtensionHostError>,
}

/// Scoped view over one published generation.
///
/// Scope-aware adapters rebuild tools, hooks, and middleware with the supplied
/// [`ExecutionScope`]; the session layer calls these per turn and per subagent.
pub trait ScopedExtensionRuntime: Send + Sync {
    fn tools(&self) -> Vec<Arc<dyn Tool>>;
    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)>;
    fn hooks(&self) -> Vec<Arc<dyn Hook>>;
    fn middlewares(&self) -> Vec<Arc<dyn Middleware>>;
}

/// Extension runtime owned by a session.
///
/// The host publishes immutable generations through [`Self::snapshot`] and
/// exposes scoped views, metadata, lifecycle notifications, reloads, and
/// provider/command/resource discovery. Implementations must be safe to call
/// from multiple threads.
#[async_trait]
pub trait ExtensionRuntimeHost: Send + Sync {
    /// Current published snapshot. Callers may retain it for in-flight reads.
    fn snapshot(&self) -> Arc<ExtensionSnapshot>;

    /// Current generation number as reported to protocol clients.
    fn generation(&self) -> u64 {
        self.snapshot().generation().get()
    }

    /// Metadata for every planned or loaded extension, including load errors.
    fn extensions(&self) -> Vec<ExtensionHostInfo>;

    /// Load errors from the current generation.
    fn load_errors(&self) -> Vec<ExtensionHostError>;

    /// Drain runtime errors accumulated by the current generation.
    fn take_runtime_errors(&self) -> Vec<ExtensionHostError>;

    /// Capability tokens supported by this host.
    fn host_capabilities(&self) -> HostCapabilities;

    /// Update the session identity and execution scope for future lifecycle
    /// dispatches and rebuilt generations.
    fn set_session_scope(&self, session_id: String, scope: ExecutionScope);

    /// Clear generation-scoped ephemeral extension state.
    fn clear_ephemeral(&self);

    /// Dispatch `session_start` lifecycle events.
    fn session_start(&self, reason: SessionStartReason) -> Result<(), LoomError>;

    /// Dispatch `session_shutdown` lifecycle events.
    fn session_shutdown(&self, reason: SessionShutdownReason) -> Result<(), LoomError>;

    /// Reload only when watched files changed; returns whether a reload ran.
    fn reload_if_changed(&self) -> bool;

    /// Unconditionally rebuild the current generation.
    fn reload(&self) -> Arc<ExtensionSnapshot>;

    /// Rebuild with a changed package directory set and optional host
    /// capabilities.
    fn reload_with_package_dirs(
        &self,
        package_dirs: Vec<PathBuf>,
        host_capabilities: Option<HostCapabilities>,
    ) -> Arc<ExtensionSnapshot>;

    /// Scoped view of the current generation.
    fn scoped(&self, scope: ExecutionScope) -> Arc<dyn ScopedExtensionRuntime>;

    /// Scoped view whose adapters route nested tool calls to `executor`.
    fn scoped_with_nested_executor(
        &self,
        scope: ExecutionScope,
        executor: Arc<dyn NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime>;

    /// Providers registered by the current generation.
    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)>;

    /// Commands registered by the current generation.
    fn commands(&self) -> Vec<CommandInfo>;

    /// Run a registered command with a scoped extension context.
    async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError>;

    /// Resource discovery hooks registered by extensions.
    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn ResourceDiscoveryHook>>;

    /// Extension-defined values registered in the current snapshot.
    fn extension_values(&self) -> Vec<ExtensionValue> {
        self.snapshot().extension_values()
    }

    /// Skills registered in the current snapshot.
    fn skills(&self) -> Vec<RegisteredSkill> {
        self.snapshot().skills()
    }

    /// Prompt templates registered in the current snapshot.
    fn templates(&self) -> Vec<RegisteredTemplate> {
        self.snapshot().templates()
    }
}

/// Session-scoped inputs supplied when an [`ExtensionHostFactory`] creates a
/// host. Sinks are optional so hosts that do not implement a capability can be
/// constructed without wiring every host service.
#[derive(Clone)]
pub struct ExtensionHostRequest {
    pub layout: WorkspaceLayout,
    pub extension_configs: BTreeMap<String, Value>,
    pub host_capabilities: HostCapabilities,
    pub package_dirs: Vec<PathBuf>,
    pub workspace_trusted: bool,
    pub scope: ExecutionScope,
    pub session_id: String,
    pub model_catalog: Option<Value>,
    pub entry_sink: Option<Arc<dyn EntrySink>>,
    pub ui_broker: Option<Arc<dyn ExtensionUiBroker>>,
    pub ui_descriptor_sink: Option<Arc<dyn UiDescriptorSink>>,
    pub input_sink: Option<Arc<dyn RuntimeInputSink>>,
    pub model_job_sink: Option<Arc<dyn ModelJobSink>>,
    pub nested_tool_executor: Option<Arc<dyn NestedToolExecutor>>,
    pub session_control_sink: Option<Arc<dyn SessionControlSink>>,
    pub bus_sink: Option<Arc<dyn BusSink>>,
    pub cache_sink: Option<Arc<dyn CacheSink>>,
}

impl fmt::Debug for ExtensionHostRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExtensionHostRequest")
            .field("layout", &self.layout)
            .field("package_dirs", &self.package_dirs)
            .field("workspace_trusted", &self.workspace_trusted)
            .field("session_id", &self.session_id)
            .field("extension_configs", &self.extension_configs.keys())
            .finish_non_exhaustive()
    }
}

impl ExtensionHostRequest {
    pub fn new(
        layout: WorkspaceLayout,
        scope: ExecutionScope,
        host_capabilities: HostCapabilities,
    ) -> Self {
        let session_id = scope.session_id.clone();
        Self {
            layout,
            extension_configs: BTreeMap::new(),
            host_capabilities,
            package_dirs: Vec::new(),
            workspace_trusted: false,
            scope,
            session_id,
            model_catalog: None,
            entry_sink: None,
            ui_broker: None,
            ui_descriptor_sink: None,
            input_sink: None,
            model_job_sink: None,
            nested_tool_executor: None,
            session_control_sink: None,
            bus_sink: None,
            cache_sink: None,
        }
    }

    pub fn with_session_id(mut self, session_id: impl Into<String>) -> Self {
        self.session_id = session_id.into();
        self
    }

    pub fn with_scope(mut self, scope: ExecutionScope) -> Self {
        self.scope = scope;
        self
    }

    pub fn with_extension_configs(mut self, configs: BTreeMap<String, Value>) -> Self {
        self.extension_configs = configs;
        self
    }

    pub fn with_package_dirs(mut self, package_dirs: Vec<PathBuf>) -> Self {
        self.package_dirs = package_dirs;
        self
    }

    pub fn with_workspace_trusted(mut self, trusted: bool) -> Self {
        self.workspace_trusted = trusted;
        self
    }

    pub fn with_model_catalog(mut self, catalog: Value) -> Self {
        self.model_catalog = Some(catalog);
        self
    }

    pub fn with_entry_sink(mut self, sink: Arc<dyn EntrySink>) -> Self {
        self.entry_sink = Some(sink);
        self
    }

    pub fn with_ui_broker(mut self, broker: Arc<dyn ExtensionUiBroker>) -> Self {
        self.ui_broker = Some(broker);
        self
    }

    pub fn with_ui_descriptor_sink(mut self, sink: Arc<dyn UiDescriptorSink>) -> Self {
        self.ui_descriptor_sink = Some(sink);
        self
    }

    pub fn with_input_sink(mut self, sink: Arc<dyn RuntimeInputSink>) -> Self {
        self.input_sink = Some(sink);
        self
    }

    pub fn with_model_job_sink(mut self, sink: Arc<dyn ModelJobSink>) -> Self {
        self.model_job_sink = Some(sink);
        self
    }

    pub fn with_nested_tool_executor(mut self, executor: Arc<dyn NestedToolExecutor>) -> Self {
        self.nested_tool_executor = Some(executor);
        self
    }

    pub fn with_session_control_sink(mut self, sink: Arc<dyn SessionControlSink>) -> Self {
        self.session_control_sink = Some(sink);
        self
    }

    pub fn with_bus_sink(mut self, sink: Arc<dyn BusSink>) -> Self {
        self.bus_sink = Some(sink);
        self
    }

    pub fn with_cache_sink(mut self, sink: Arc<dyn CacheSink>) -> Self {
        self.cache_sink = Some(sink);
        self
    }
}

/// Builds extension runtime hosts for sessions.
pub trait ExtensionHostFactory: Send + Sync {
    fn create(
        &self,
        request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError>;

    /// Build a throwaway generation for validation before swapping a live
    /// host. Hosts without a side-effect-free preview return an empty snapshot;
    /// callers still validate the live reload result before publishing.
    fn preview(
        &self,
        _request: &ExtensionHostRequest,
    ) -> Result<Arc<ExtensionSnapshot>, LoomError> {
        Ok(Arc::new(ExtensionSnapshot::empty(crate::Generation::new(
            0,
        ))))
    }
}
