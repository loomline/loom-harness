//! Single host extension attachment seam for [`RuntimeSession`](crate::RuntimeSession).
//!
//! Hosts attach extensions through [`ExtensionHostSpec`] on
//! [`SessionOptions`](crate::SessionOptions): adapters (static or context-aware
//! factories), discovery sources, admission predicates, custom services, reload
//! policies, or a preloaded [`CompositeExtensionHost`] /
//! [`RuntimeExtensionController`].

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{LoomError, NestedToolLimits};
use loom_ext::abi::{
    ExtensionLoadError, ExtensionLoadSpec, HostCapabilities, InputAdmissionPredicate,
    RuntimeAdapter, ServiceHandler,
};
use loom_ext_host::{CompositeExtensionHost, ExtensionSource, ReloadPolicy};
use loom_layout::WorkspaceLayout;
use serde_json::Value;

use super::abi_services::{
    RuntimeExtensionController, SessionHandoffCallback, SubagentControlPort,
};

/// Live session context handed to [`RuntimeExtensionSource`] and adapter
/// factories during initial load and reload.
#[derive(Debug, Clone)]
pub struct ExtensionSourceContext {
    pub layout: WorkspaceLayout,
    pub workspace_trusted: bool,
    pub package_dirs: Vec<PathBuf>,
    /// Names of accepted pure resource packages that are already satisfied by
    /// the host package layer so extension dependency ordering does not reject
    /// extensions declaring `depends_on` against them.
    pub satisfied_dependencies: Vec<String>,
    pub host_capabilities: HostCapabilities,
    pub extension_configs: BTreeMap<String, Value>,
    pub model_catalog: Value,
}

/// Discovered extension specs plus non-fatal discovery/validation diagnostics.
#[derive(Debug, Clone, Default)]
pub struct ExtensionSourceOutput {
    pub specs: Vec<ExtensionLoadSpec>,
    pub load_errors: Vec<ExtensionLoadError>,
}

impl ExtensionSourceOutput {
    pub fn new(specs: Vec<ExtensionLoadSpec>) -> Self {
        Self {
            specs,
            load_errors: Vec::new(),
        }
    }

    pub fn with_load_errors(mut self, load_errors: Vec<ExtensionLoadError>) -> Self {
        self.load_errors = load_errors;
        self
    }

    pub fn extend(&mut self, other: Self) {
        self.specs.extend(other.specs);
        self.load_errors.extend(other.load_errors);
    }
}

/// Discovers [`ExtensionLoadSpec`] entries from the current session context.
#[async_trait]
pub trait RuntimeExtensionSource: Send + Sync {
    async fn discover(
        &self,
        ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError>;
}

/// Static in-memory [`RuntimeExtensionSource`] returning cloned specs.
#[derive(Debug, Clone, Default)]
pub struct InMemoryRuntimeSource {
    specs: Vec<ExtensionLoadSpec>,
}

impl InMemoryRuntimeSource {
    pub fn new(specs: Vec<ExtensionLoadSpec>) -> Self {
        Self { specs }
    }
}

#[async_trait]
impl RuntimeExtensionSource for InMemoryRuntimeSource {
    async fn discover(
        &self,
        _ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        Ok(ExtensionSourceOutput::new(self.specs.clone()))
    }
}

/// Combines multiple [`RuntimeExtensionSource`] instances in registration order.
#[derive(Clone, Default)]
pub struct CompositeRuntimeSource {
    sources: Vec<Arc<dyn RuntimeExtensionSource>>,
}

impl CompositeRuntimeSource {
    pub fn new(sources: Vec<Arc<dyn RuntimeExtensionSource>>) -> Self {
        Self { sources }
    }

    pub fn push(&mut self, source: Arc<dyn RuntimeExtensionSource>) {
        self.sources.push(source);
    }
}

#[async_trait]
impl RuntimeExtensionSource for CompositeRuntimeSource {
    async fn discover(
        &self,
        ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        let mut combined = ExtensionSourceOutput::default();
        for source in &self.sources {
            combined.extend(source.discover(ctx).await?);
        }
        Ok(combined)
    }
}

/// Adapts already-discovered specs into `loom-ext-host`'s [`ExtensionSource`].
pub(crate) struct StaticExtensionSource {
    specs: Vec<ExtensionLoadSpec>,
}

impl StaticExtensionSource {
    pub(crate) fn new(specs: Vec<ExtensionLoadSpec>) -> Self {
        Self { specs }
    }
}

#[async_trait]
impl ExtensionSource for StaticExtensionSource {
    async fn discover(&self) -> Result<Vec<ExtensionLoadSpec>, LoomError> {
        Ok(self.specs.clone())
    }
}

/// Factory building a [`RuntimeAdapter`] with live session context (for example
/// a model catalog snapshot).
pub type ExtensionAdapterFactory =
    Arc<dyn Fn(&ExtensionSourceContext) -> Arc<dyn RuntimeAdapter> + Send + Sync>;

/// Complete extension host configuration attached to a [`RuntimeSession`](crate::RuntimeSession).
#[derive(Clone, Default)]
pub struct ExtensionHostSpec {
    pub adapters: Vec<Arc<dyn RuntimeAdapter>>,
    pub adapter_factories: Vec<ExtensionAdapterFactory>,
    pub default_runtime: Option<String>,
    pub sources: Vec<Arc<dyn RuntimeExtensionSource>>,
    pub predicates: Vec<Arc<dyn InputAdmissionPredicate>>,
    pub custom_services: Vec<Arc<dyn ServiceHandler>>,
    pub job_log_namespace: Option<String>,
    pub reload_policy: Option<Arc<dyn ReloadPolicy>>,
    pub extra_capabilities: Vec<String>,
    pub nested_tool_limits: Option<NestedToolLimits>,
    pub subagent_port: Option<Arc<dyn SubagentControlPort>>,
    pub handoff_callback: Option<SessionHandoffCallback>,
    pub disable_tool_catalog: bool,
    pub disable_tool_control: bool,
    pub disable_model_control: bool,
    pub model_control_override: Option<Arc<dyn ServiceHandler>>,
    pub disable_extension_tool_groups: bool,
    pub disable_extension_prompt_sections: bool,
    pub disable_extension_mcp_servers: bool,
    #[cfg(feature = "collab")]
    pub board: Option<Arc<loom_collab::SharedBoardService>>,
    #[cfg(feature = "collab")]
    pub milestones: Option<Arc<loom_collab::MilestoneArtifactStore>>,
    pub preloaded_controller: Option<Arc<RuntimeExtensionController>>,
    pub preloaded_host: Option<Arc<CompositeExtensionHost>>,
}

impl ExtensionHostSpec {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_composite_host(host: Arc<CompositeExtensionHost>) -> Self {
        Self {
            preloaded_host: Some(host),
            ..Self::default()
        }
    }

    pub fn from_controller(controller: Arc<RuntimeExtensionController>) -> Self {
        Self {
            preloaded_controller: Some(controller),
            ..Self::default()
        }
    }

    pub fn with_adapter(mut self, adapter: Arc<dyn RuntimeAdapter>) -> Self {
        self.adapters.push(adapter);
        self
    }

    pub fn with_adapter_factory<F>(mut self, factory: F) -> Self
    where
        F: Fn(&ExtensionSourceContext) -> Arc<dyn RuntimeAdapter> + Send + Sync + 'static,
    {
        self.adapter_factories.push(Arc::new(factory));
        self
    }

    pub fn with_default_runtime(mut self, runtime_kind: impl Into<String>) -> Self {
        self.default_runtime = Some(runtime_kind.into());
        self
    }

    pub fn with_source(mut self, source: Arc<dyn RuntimeExtensionSource>) -> Self {
        self.sources.push(source);
        self
    }

    pub fn with_predicate(mut self, predicate: Arc<dyn InputAdmissionPredicate>) -> Self {
        self.predicates.push(predicate);
        self
    }

    pub fn with_service(mut self, handler: Arc<dyn ServiceHandler>) -> Self {
        self.custom_services.push(handler);
        self
    }

    pub fn with_job_log_namespace(mut self, namespace: impl Into<String>) -> Self {
        self.job_log_namespace = Some(namespace.into());
        self
    }

    pub fn with_reload_policy(mut self, policy: Arc<dyn ReloadPolicy>) -> Self {
        self.reload_policy = Some(policy);
        self
    }

    pub fn with_capability(mut self, capability: impl Into<String>) -> Self {
        self.extra_capabilities.push(capability.into());
        self
    }

    pub fn with_capabilities<I, S>(mut self, capabilities: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extra_capabilities
            .extend(capabilities.into_iter().map(Into::into));
        self
    }

    pub fn with_nested_tool_limits(mut self, limits: NestedToolLimits) -> Self {
        self.nested_tool_limits = Some(limits);
        self
    }

    pub fn with_subagent_port(mut self, port: Arc<dyn SubagentControlPort>) -> Self {
        self.subagent_port = Some(port);
        self
    }

    pub fn with_handoff_callback(mut self, callback: SessionHandoffCallback) -> Self {
        self.handoff_callback = Some(callback);
        self
    }

    pub fn without_tool_catalog(mut self) -> Self {
        self.disable_tool_catalog = true;
        self
    }

    pub fn without_tool_control(mut self) -> Self {
        self.disable_tool_control = true;
        self
    }

    pub fn without_model_control(mut self) -> Self {
        self.disable_model_control = true;
        self
    }

    pub fn with_model_control_service(mut self, handler: Arc<dyn ServiceHandler>) -> Self {
        self.model_control_override = Some(handler);
        self
    }

    pub fn without_extension_tool_groups(mut self) -> Self {
        self.disable_extension_tool_groups = true;
        self
    }

    pub fn without_extension_prompt_sections(mut self) -> Self {
        self.disable_extension_prompt_sections = true;
        self
    }

    pub fn without_extension_mcp_servers(mut self) -> Self {
        self.disable_extension_mcp_servers = true;
        self
    }

    #[cfg(feature = "collab")]
    pub fn with_board(mut self, board: Arc<loom_collab::SharedBoardService>) -> Self {
        self.board = Some(board);
        self
    }

    #[cfg(feature = "collab")]
    pub fn with_milestones(mut self, milestones: Arc<loom_collab::MilestoneArtifactStore>) -> Self {
        self.milestones = Some(milestones);
        self
    }

    pub fn with_preloaded_controller(
        mut self,
        controller: Arc<RuntimeExtensionController>,
    ) -> Self {
        self.preloaded_controller = Some(controller);
        self
    }

    pub fn with_preloaded_host(mut self, host: Arc<CompositeExtensionHost>) -> Self {
        self.preloaded_host = Some(host);
        self
    }

    pub fn has_discovery(&self) -> bool {
        !self.sources.is_empty()
    }

    pub fn is_empty(&self) -> bool {
        self.adapters.is_empty()
            && self.adapter_factories.is_empty()
            && self.sources.is_empty()
            && self.preloaded_controller.is_none()
            && self.preloaded_host.is_none()
    }

    /// Resolve static adapters plus context-aware adapter factories.
    pub fn resolve_adapters(&self, ctx: &ExtensionSourceContext) -> Vec<Arc<dyn RuntimeAdapter>> {
        let mut adapters = self.adapters.clone();
        for factory in &self.adapter_factories {
            adapters.push(factory(ctx));
        }
        adapters
    }

    /// Discover all extension specs across configured sources in order.
    pub async fn discover(
        &self,
        ctx: &ExtensionSourceContext,
    ) -> Result<ExtensionSourceOutput, LoomError> {
        let mut combined = ExtensionSourceOutput::default();
        for source in &self.sources {
            combined.extend(source.discover(ctx).await?);
        }
        Ok(combined)
    }
}

/// Runs an async future from synchronous runtime constructors or reload paths.
///
/// Running on a scoped thread with its own current-thread runtime avoids
/// nesting runtimes or panicking inside a caller's `current_thread` Tokio
/// runtime (and does not require `tokio/rt-multi-thread`).
pub(crate) fn block_on_runtime<F>(future: F) -> F::Output
where
    F: Future + Send,
    F::Output: Send,
{
    std::thread::scope(|scope| {
        scope
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("runtime extension bridge runtime must build");
                runtime.block_on(future)
            })
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
    })
}
