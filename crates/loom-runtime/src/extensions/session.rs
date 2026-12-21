//! Session-scoped extension host orchestration.
//!
//! [`SessionExtensions`] wraps an optional [`ExtensionRuntimeHost`] built from
//! a host-injected [`ExtensionHostFactory`]. With no factory the handle stays
//! disabled and every view is empty, so hosts can branch once per session
//! instead of threading `Option` checks through every call site.

use std::path::PathBuf;
use std::sync::Arc;

use loom_core::{Hook, LoomError, Middleware, ModelProvider, Tool, ToolOrigin};
use loom_ext::{
    CommandInfo, ExecutionScope, ExtensionEvent, ExtensionHostError, ExtensionHostFactory,
    ExtensionHostInfo, ExtensionHostRequest, ExtensionRuntimeHost, ExtensionSnapshot,
    ExtensionValue, HostCapabilities, NestedToolExecutor, RegisteredSkill, RegisteredTemplate,
    ScopedExtensionRuntime, SessionShutdownReason, SessionStartReason,
};
use loom_resources::ResourceDiscoveryHook;
use loom_resources::ResourceSet;
use loom_subagent::SubagentDefinition;

use super::resources::{
    ResourceMergeOptions, merge_resources as merge_host_resources, merge_resources_blocking,
};

struct EmptyScopedRuntime;

impl ScopedExtensionRuntime for EmptyScopedRuntime {
    fn tools(&self) -> Vec<Arc<dyn Tool>> {
        Vec::new()
    }

    fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        Vec::new()
    }

    fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        Vec::new()
    }

    fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        Vec::new()
    }
}

/// Session extension handle over an optional host runtime.
pub struct SessionExtensions {
    factory: Option<Arc<dyn ExtensionHostFactory>>,
    request: ExtensionHostRequest,
    host: Option<Arc<dyn ExtensionRuntimeHost>>,
    package_dirs: Vec<PathBuf>,
}

impl SessionExtensions {
    /// Creates the session extension host from `factory` and `request`.
    /// `factory: None` leaves the session with extensions disabled.
    pub fn load(
        factory: Option<Arc<dyn ExtensionHostFactory>>,
        request: ExtensionHostRequest,
    ) -> Result<Self, LoomError> {
        let package_dirs = request.package_dirs.clone();
        let host = match &factory {
            Some(factory) => Some(factory.create(request.clone())?),
            None => None,
        };
        Ok(Self {
            factory,
            request,
            host,
            package_dirs,
        })
    }

    /// Wraps an already-constructed extension host (for example a host
    /// supplied through runtime hooks) with the same lifecycle, reload, and
    /// resource surface as a factory-loaded host.
    pub fn from_host(host: Arc<dyn ExtensionRuntimeHost>, request: ExtensionHostRequest) -> Self {
        let package_dirs = request.package_dirs.clone();
        Self {
            factory: None,
            request,
            host: Some(host),
            package_dirs,
        }
    }

    /// Builds a disabled handle with no host.
    pub fn disabled(request: ExtensionHostRequest) -> Self {
        let package_dirs = request.package_dirs.clone();
        Self {
            factory: None,
            request,
            host: None,
            package_dirs,
        }
    }

    /// Builds a throwaway snapshot for validation without swapping a live host.
    pub fn preview(
        factory: &dyn ExtensionHostFactory,
        request: &ExtensionHostRequest,
    ) -> Result<Arc<ExtensionSnapshot>, LoomError> {
        factory.preview(request)
    }

    pub fn host(&self) -> Option<&Arc<dyn ExtensionRuntimeHost>> {
        self.host.as_ref()
    }

    pub fn host_arc(&self) -> Option<Arc<dyn ExtensionRuntimeHost>> {
        self.host.clone()
    }

    pub fn factory(&self) -> Option<&Arc<dyn ExtensionHostFactory>> {
        self.factory.as_ref()
    }

    pub fn request(&self) -> &ExtensionHostRequest {
        &self.request
    }

    pub fn package_dirs(&self) -> &[PathBuf] {
        &self.package_dirs
    }

    pub fn is_enabled(&self) -> bool {
        self.host.is_some()
    }

    pub fn generation(&self) -> Option<u64> {
        self.host.as_ref().map(|host| host.generation())
    }

    pub fn snapshot(&self) -> Option<Arc<ExtensionSnapshot>> {
        self.host.as_ref().map(|host| host.snapshot())
    }

    /// Extension metadata for host display, including load errors.
    pub fn extensions(&self) -> Vec<ExtensionHostInfo> {
        self.host
            .as_ref()
            .map(|host| host.extensions())
            .unwrap_or_default()
    }

    /// Load errors from the current generation.
    pub fn load_errors(&self) -> Vec<ExtensionHostError> {
        self.host
            .as_ref()
            .map(|host| host.load_errors())
            .unwrap_or_default()
    }

    /// Drains runtime errors accumulated by the current generation.
    pub fn take_runtime_errors(&self) -> Vec<ExtensionHostError> {
        self.host
            .as_ref()
            .map(|host| host.take_runtime_errors())
            .unwrap_or_default()
    }

    pub fn host_capabilities(&self) -> Option<HostCapabilities> {
        self.host.as_ref().map(|host| host.host_capabilities())
    }

    /// Scoped view over the current generation; empty when disabled.
    pub fn scoped(&self, scope: ExecutionScope) -> Arc<dyn ScopedExtensionRuntime> {
        match &self.host {
            Some(host) => host.scoped(scope),
            None => Arc::new(EmptyScopedRuntime),
        }
    }

    /// Scoped view whose adapters route nested tool calls to `executor`.
    pub fn scoped_with_nested_executor(
        &self,
        scope: ExecutionScope,
        executor: Arc<dyn NestedToolExecutor>,
    ) -> Arc<dyn ScopedExtensionRuntime> {
        match &self.host {
            Some(host) => host.scoped_with_nested_executor(scope, executor),
            None => Arc::new(EmptyScopedRuntime),
        }
    }

    pub fn tools_with_origins(&self, scope: &ExecutionScope) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        self.scoped(scope.clone()).tools_with_origins()
    }

    pub fn tools(&self, scope: &ExecutionScope) -> Vec<Arc<dyn Tool>> {
        self.scoped(scope.clone()).tools()
    }

    pub fn hooks(&self, scope: &ExecutionScope) -> Vec<Arc<dyn Hook>> {
        self.scoped(scope.clone()).hooks()
    }

    pub fn middlewares(&self, scope: &ExecutionScope) -> Vec<Arc<dyn Middleware>> {
        self.scoped(scope.clone()).middlewares()
    }

    pub fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        self.host
            .as_ref()
            .map(|host| host.providers())
            .unwrap_or_default()
    }

    pub fn commands(&self) -> Vec<CommandInfo> {
        self.host
            .as_ref()
            .map(|host| host.commands())
            .unwrap_or_default()
    }

    pub async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        match &self.host {
            Some(host) => host.run_command_scoped(name, args, scope).await,
            None => Ok(None),
        }
    }

    pub fn skills(&self) -> Vec<RegisteredSkill> {
        self.host
            .as_ref()
            .map(|host| host.skills())
            .unwrap_or_default()
    }

    pub fn templates(&self) -> Vec<RegisteredTemplate> {
        self.host
            .as_ref()
            .map(|host| host.templates())
            .unwrap_or_default()
    }

    pub fn extension_values(&self) -> Vec<ExtensionValue> {
        self.host
            .as_ref()
            .map(|host| host.extension_values())
            .unwrap_or_default()
    }

    pub fn extension_values_of_kind(&self, kind: &str) -> Vec<ExtensionValue> {
        self.host
            .as_ref()
            .map(|host| host.snapshot().extension_values_of_kind(kind))
            .unwrap_or_default()
    }

    /// Subagent definitions registered through the generic extension-value
    /// adapter in `loom-subagent`.
    pub fn subagent_definitions(&self) -> Vec<SubagentDefinition> {
        match &self.host {
            Some(host) => loom_subagent::subagent_definitions(host.snapshot().as_ref()),
            None => Vec::new(),
        }
    }

    pub fn resource_discovery_hooks(&self) -> Vec<Arc<dyn ResourceDiscoveryHook>> {
        self.host
            .as_ref()
            .map(|host| host.resource_discovery_hooks())
            .unwrap_or_default()
    }

    /// Strict extension event dispatch; fails on the first handler error.
    pub async fn dispatch_event(
        &self,
        event: &ExtensionEvent,
        scope: Option<&ExecutionScope>,
    ) -> Result<(), LoomError> {
        let Some(host) = &self.host else {
            return Ok(());
        };
        let snapshot = host.snapshot();
        match scope {
            Some(scope) => {
                loom_ext::dispatch_event_with_scope(snapshot.as_ref(), event, scope).await
            }
            None => loom_ext::dispatch_event(snapshot.as_ref(), event).await,
        }
    }

    /// Notification dispatch: handler errors are logged and swallowed so every
    /// handler runs.
    pub async fn notify_event(
        &self,
        event: &ExtensionEvent,
        scope: Option<&ExecutionScope>,
    ) -> Result<(), LoomError> {
        let Some(host) = &self.host else {
            return Ok(());
        };
        let snapshot = host.snapshot();
        match scope {
            Some(scope) => loom_ext::notify_event_with_scope(snapshot.as_ref(), event, scope).await,
            None => loom_ext::notify_event(snapshot.as_ref(), event).await,
        }
    }

    pub fn set_session_scope(&mut self, session_id: impl Into<String>, scope: ExecutionScope) {
        let session_id = session_id.into();
        self.request.session_id = session_id.clone();
        self.request.scope = scope.clone();
        if let Some(host) = &self.host {
            host.set_session_scope(session_id, scope);
        }
    }

    pub fn clear_ephemeral(&self) {
        if let Some(host) = &self.host {
            host.clear_ephemeral();
        }
    }

    pub fn session_start(&self, reason: SessionStartReason) -> Result<(), LoomError> {
        match &self.host {
            Some(host) => host.session_start(reason),
            None => Ok(()),
        }
    }

    pub fn session_shutdown(&self, reason: SessionShutdownReason) -> Result<(), LoomError> {
        match &self.host {
            Some(host) => host.session_shutdown(reason),
            None => Ok(()),
        }
    }

    /// Reloads only when watched files changed; returns whether a reload ran.
    pub fn reload_if_changed(&self) -> bool {
        self.host
            .as_ref()
            .is_some_and(|host| host.reload_if_changed())
    }

    /// Unconditionally rebuilds the current generation. Returns `None` when
    /// extensions are disabled.
    pub fn reload(&self) -> Option<Arc<ExtensionSnapshot>> {
        self.host.as_ref().map(|host| host.reload())
    }

    /// Rebuilds with a changed package directory set, or falls back to
    /// [`Self::reload_if_changed`] when the directories did not change.
    /// Returns whether the host reloaded.
    pub fn reload_with_package_dirs(
        &mut self,
        package_dirs: Vec<PathBuf>,
        host_capabilities: Option<HostCapabilities>,
    ) -> bool {
        let dirs_changed = package_dirs != self.package_dirs;
        if dirs_changed {
            self.package_dirs = package_dirs.clone();
            self.request.package_dirs = package_dirs;
        }
        let Some(host) = &self.host else {
            return false;
        };
        if dirs_changed {
            host.reload_with_package_dirs(self.package_dirs.clone(), host_capabilities);
            true
        } else {
            host.reload_if_changed()
        }
    }

    /// Blocking resource aggregation over host base resources, package
    /// resources, extension registrations, discovery hooks, and filters.
    pub fn merge_resources(&self, options: ResourceMergeOptions) -> ResourceSet {
        merge_resources_blocking(self.host.as_ref(), options)
    }

    /// Async resource aggregation variant for hosts already running inside a
    /// runtime that must not block on discovery hooks.
    pub async fn merge_resources_async(&self, options: ResourceMergeOptions) -> ResourceSet {
        merge_host_resources(self.host.as_ref(), options).await
    }
}
