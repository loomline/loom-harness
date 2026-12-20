//! `loom_ext` host abstraction over the Lua extension host.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{Hook, LoomError, Middleware, ModelProvider, Tool, ToolOrigin};
use loom_ext::{
    CommandInfo, ExecutionScope, ExtensionHostError, ExtensionHostFactory, ExtensionHostInfo,
    ExtensionHostRequest, ExtensionRuntimeHost, ExtensionSnapshot, HostCapabilities,
    ScopedExtensionRuntime, SessionShutdownReason, SessionStartReason,
};
use loom_resources::ResourceDiscoveryHook;

use crate::{ExtensionHost, ExtensionOptions, ExtensionSet, ScopedExtensionSet};

/// Builds Lua extension hosts for the generic extension session runtime.
#[derive(Debug, Clone, Copy, Default)]
pub struct LoomScriptHostFactory;

impl LoomScriptHostFactory {
    pub fn new() -> Self {
        Self
    }

    fn options(request: &ExtensionHostRequest) -> ExtensionOptions {
        let mut options = ExtensionOptions::default()
            .with_host_capabilities(request.host_capabilities.clone())
            .with_package_dirs(request.package_dirs.clone())
            .with_workspace_trusted(request.workspace_trusted)
            .with_extension_configs(request.extension_configs.clone())
            .with_scope(request.scope.clone())
            .with_session_id(request.session_id.clone());
        if let Some(catalog) = request.model_catalog.clone() {
            options = options.with_model_catalog(catalog);
        }
        if let Some(sink) = request.entry_sink.clone() {
            options = options.with_entry_sink(sink);
        }
        if let Some(broker) = request.ui_broker.clone() {
            options = options.with_ui_broker(broker);
        }
        if let Some(sink) = request.ui_descriptor_sink.clone() {
            options = options.with_ui_descriptor_sink(sink);
        }
        if let Some(sink) = request.input_sink.clone() {
            options = options.with_input_sink(sink);
        }
        if let Some(sink) = request.model_job_sink.clone() {
            options = options.with_model_job_sink(sink);
        }
        if let Some(executor) = request.nested_tool_executor.clone() {
            options = options.with_nested_tool_executor(executor);
        }
        if let Some(sink) = request.session_control_sink.clone() {
            options = options.with_session_control_sink(sink);
        }
        if let Some(sink) = request.bus_sink.clone() {
            options = options.with_bus_sink(sink);
        }
        if let Some(sink) = request.cache_sink.clone() {
            options = options.with_cache_sink(sink);
        }
        options
    }
}

impl ExtensionHostFactory for LoomScriptHostFactory {
    fn create(
        &self,
        request: ExtensionHostRequest,
    ) -> Result<Arc<dyn ExtensionRuntimeHost>, LoomError> {
        let options = Self::options(&request);
        let host = ExtensionHost::load_with_layout(request.layout, options);
        Ok(Arc::new(host))
    }

    fn preview(&self, request: &ExtensionHostRequest) -> Result<Arc<ExtensionSnapshot>, LoomError> {
        let mut options = Self::options(request);
        // Validation builds a throwaway generation without sink side effects.
        options.entry_sink = None;
        options.ui_broker = None;
        options.input_sink = None;
        options.model_job_sink = None;
        options.session_control_sink = None;
        options.nested_tool_executor = None;
        options.ui_descriptor_sink = None;
        options.bus_sink = None;
        options.cache_sink = None;
        let host = ExtensionHost::load_with_layout(request.layout.clone(), options);
        Ok(host.current().snapshot())
    }
}

struct LoomScriptScopedRuntime {
    set: ScopedExtensionSet,
}

impl ScopedExtensionRuntime for LoomScriptScopedRuntime {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.set.tools()
    }

    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        self.set.tools_with_origins()
    }

    fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        self.set.hooks()
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        self.set.middlewares()
    }
}

fn host_info(info: crate::ExtensionInfo) -> ExtensionHostInfo {
    ExtensionHostInfo {
        id: info.id,
        name: info.name,
        version: info.version,
        source: info.source,
        api_version: info.api_version,
        capabilities: info.capabilities,
        errors: info.errors.into_iter().map(host_error).collect(),
    }
}

fn host_error(error: crate::ExtensionError) -> ExtensionHostError {
    ExtensionHostError {
        source: error.source,
        message: error.message,
    }
}

#[async_trait]
impl ExtensionRuntimeHost for ExtensionHost {
    fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        ExtensionHost::current(self).snapshot()
    }

    fn extensions(&self) -> Vec<ExtensionHostInfo> {
        ExtensionHost::current(self)
            .extensions()
            .into_iter()
            .map(host_info)
            .collect()
    }

    fn load_errors(&self) -> Vec<ExtensionHostError> {
        ExtensionHost::current(self)
            .load_errors()
            .into_iter()
            .map(host_error)
            .collect()
    }

    fn take_runtime_errors(&self) -> Vec<ExtensionHostError> {
        ExtensionHost::current(self)
            .take_runtime_errors()
            .into_iter()
            .map(host_error)
            .collect()
    }

    fn host_capabilities(&self) -> HostCapabilities {
        ExtensionHost::host_capabilities(self)
    }

    fn set_session_scope(&self, session_id: String, scope: ExecutionScope) {
        ExtensionHost::set_session_scope(self, session_id, scope);
    }

    fn clear_ephemeral(&self) {
        ExtensionHost::clear_ephemeral(self);
    }

    fn session_start(&self, reason: SessionStartReason) -> Result<(), LoomError> {
        ExtensionHost::session_start(self, reason)
    }

    fn session_shutdown(&self, reason: SessionShutdownReason) -> Result<(), LoomError> {
        ExtensionHost::session_shutdown(self, reason)
    }

    fn reload_if_changed(&self) -> bool {
        ExtensionHost::reload_if_changed(self)
    }

    fn reload(&self) -> Arc<ExtensionSnapshot> {
        ExtensionSet::snapshot(&ExtensionHost::reload(self))
    }

    fn reload_with_package_dirs(
        &self,
        package_dirs: Vec<std::path::PathBuf>,
        host_capabilities: Option<HostCapabilities>,
    ) -> Arc<ExtensionSnapshot> {
        ExtensionSet::snapshot(&ExtensionHost::reload_with_package_dirs(
            self,
            package_dirs,
            host_capabilities,
        ))
    }

    fn scoped(&self, scope: ExecutionScope) -> Arc<dyn ScopedExtensionRuntime> {
        let set = ExtensionHost::current(self).scoped(scope);
        Arc::new(LoomScriptScopedRuntime { set })
    }

    fn scoped_with_nested_executor(
        &self,
        scope: ExecutionScope,
        executor: Arc<dyn loom_ext::NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime> {
        let set = ExtensionHost::current(self)
            .scoped(scope)
            .with_nested_tool_executor(executor);
        Arc::new(LoomScriptScopedRuntime { set })
    }

    fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        ExtensionHost::current(self).providers()
    }

    fn commands(&self) -> Vec<CommandInfo> {
        ExtensionHost::current(self)
            .commands()
            .into_iter()
            .map(|command| CommandInfo {
                name: command.name,
                description: command.description,
            })
            .collect()
    }

    async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        let set = ExtensionHost::current(self);
        set.run_command_scoped(name, args, scope).await
    }

    fn resource_discovery_hooks(&self) -> Vec<Arc<dyn ResourceDiscoveryHook>> {
        ExtensionHost::current(self).resource_discovery_hooks()
    }
}
