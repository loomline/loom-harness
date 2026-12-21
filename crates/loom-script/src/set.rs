//! Immutable snapshot of one published extension generation.
//!
//! `loom_ext::ExtensionSnapshot` owns the registry of tools, hooks,
//! middleware, commands, providers, skills, templates, and event handlers. The
//! set adds the generation actor handle, per-extension metadata for
//! `extension/list`, and the contained load/runtime errors.

use std::sync::Arc;

use loom_core::{Hook, LoomError, Middleware, ModelProvider, Tool, ToolOrigin};
use loom_ext::{
    EventKind, ExecutionScope, ExtensionContext, ExtensionSnapshot, NestedToolExecutor,
    RegisteredSkill, RegisteredTemplate,
};
use loom_resources::ResourceDiscoveryHook;
use loom_subagent::SubagentDefinition;

use crate::actor::ActorHandle;
use crate::hook::{EventDispatchHook, HookRegistration, LuaHook, LuaResourceDiscoveryHook};
use crate::middleware::LuaMiddleware;
use crate::registrations::{HookEvent, MiddlewareRegistration, ToolRegistration};
use crate::tool::LuaTool;
use crate::{ExtensionCommandInfo, ExtensionError, ExtensionInfo};

/// Adapter metadata retained per extension for scoped views.
#[derive(Clone)]
pub(crate) struct ScopedExtensionSource {
    pub(crate) actor: ActorHandle,
    pub(crate) context: ExtensionContext,
    pub(crate) tools: Vec<ToolRegistration>,
    pub(crate) hooks: Vec<HookRegistration>,
    pub(crate) middlewares: Vec<MiddlewareRegistration>,
}

fn origin_for_extension(id: &str) -> ToolOrigin {
    if id.starts_with("builtin:") {
        ToolOrigin::Builtin
    } else {
        ToolOrigin::Extension(id.to_string())
    }
}

fn snapshot_has_event_handlers(snapshot: &ExtensionSnapshot) -> bool {
    EventKind::ALL
        .into_iter()
        .any(|kind| !snapshot.event_handlers(kind).is_empty())
}

pub struct ExtensionSet {
    pub(crate) snapshot: Arc<ExtensionSnapshot>,
    pub(crate) actor: Option<ActorHandle>,
    pub(crate) metadata: Vec<ExtensionInfo>,
    pub(crate) load_errors: Vec<ExtensionError>,
    pub(crate) scope: Option<ExecutionScope>,
    pub(crate) sources: Vec<ScopedExtensionSource>,
    pub(crate) bus_subscriptions: usize,
}

impl ExtensionSet {
    fn has_event_handlers(&self) -> bool {
        snapshot_has_event_handlers(&self.snapshot)
    }

    /// Published `loom_ext` snapshot backing this set.
    pub fn snapshot(&self) -> Arc<ExtensionSnapshot> {
        Arc::clone(&self.snapshot)
    }

    pub fn generation(&self) -> u64 {
        self.snapshot.generation().get()
    }

    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.snapshot.tools()
    }

    pub fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        self.snapshot.tools_with_origins()
    }

    pub fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        let mut hooks = self.snapshot.hooks();
        if self.has_event_handlers() {
            let dispatch = match &self.scope {
                Some(scope) => {
                    EventDispatchHook::with_scope(Arc::clone(&self.snapshot), scope.clone())
                }
                None => EventDispatchHook::new(Arc::clone(&self.snapshot)),
            };
            hooks.push(Arc::new(dispatch));
        }
        hooks
    }

    /// Builds scoped adapter views with every adapter context carrying `scope`.
    pub fn scoped(&self, scope: ExecutionScope) -> ScopedExtensionSet {
        ScopedExtensionSet {
            snapshot: Arc::clone(&self.snapshot),
            scope,
            sources: self.sources.clone(),
            nested_tool_executor: None,
        }
    }

    pub fn middlewares(&self) -> Vec<Arc<dyn loom_core::Middleware>> {
        self.snapshot.middlewares()
    }

    pub fn commands(&self) -> Vec<ExtensionCommandInfo> {
        self.snapshot
            .command_infos()
            .into_iter()
            .map(|info| ExtensionCommandInfo {
                name: info.name,
                description: info.description,
            })
            .collect()
    }

    pub async fn run_command(&self, name: &str, args: &str) -> Result<Option<String>, LoomError> {
        self.snapshot.run_command(name, args).await
    }

    pub async fn run_command_scoped(
        &self,
        name: &str,
        args: &str,
        scope: ExecutionScope,
    ) -> Result<Option<String>, LoomError> {
        self.snapshot.run_command_scoped(name, args, &scope).await
    }

    /// Discovery hooks for every extension that registered
    /// `resource_discovery`, in extension load order.
    pub fn resource_discovery_hooks(&self) -> Vec<Arc<dyn ResourceDiscoveryHook>> {
        self.sources
            .iter()
            .filter(|source| {
                source
                    .hooks
                    .iter()
                    .any(|reg| reg.event == HookEvent::ResourceDiscovery)
            })
            .map(|source| {
                Arc::new(LuaResourceDiscoveryHook {
                    actor: source.actor.clone(),
                    context: source.context.clone(),
                    hooks: source.hooks.clone(),
                }) as Arc<dyn ResourceDiscoveryHook>
            })
            .collect()
    }

    pub fn providers(&self) -> Vec<(String, Arc<dyn ModelProvider>)> {
        self.snapshot.providers()
    }

    pub fn skills(&self) -> Vec<RegisteredSkill> {
        self.snapshot.skills()
    }

    pub fn templates(&self) -> Vec<RegisteredTemplate> {
        self.snapshot.templates()
    }

    pub fn subagents(&self) -> Vec<SubagentDefinition> {
        loom_subagent::subagent_definitions(&self.snapshot)
    }

    /// Metadata for every planned extension, including load errors.
    pub fn extensions(&self) -> Vec<ExtensionInfo> {
        self.metadata.clone()
    }

    pub fn load_errors(&self) -> Vec<ExtensionError> {
        self.load_errors.clone()
    }

    pub fn take_runtime_errors(&self) -> Vec<ExtensionError> {
        self.actor
            .as_ref()
            .map(ActorHandle::take_errors)
            .unwrap_or_default()
    }

    pub fn is_empty(&self) -> bool {
        self.snapshot.tools().is_empty()
            && self.snapshot.hooks().is_empty()
            && self.snapshot.middlewares().is_empty()
            && self.snapshot.command_infos().is_empty()
            && self.snapshot.providers().is_empty()
            && self.snapshot.skills().is_empty()
            && self.snapshot.templates().is_empty()
            && self.snapshot.extension_values().is_empty()
            && self.snapshot.settled_handlers().is_empty()
            && self.snapshot.session_mutation_handlers().is_empty()
            && self.bus_subscriptions == 0
            && !self.has_event_handlers()
    }
}

/// Scoped adapter view over one published generation.
pub struct ScopedExtensionSet {
    snapshot: Arc<ExtensionSnapshot>,
    scope: ExecutionScope,
    sources: Vec<ScopedExtensionSource>,
    nested_tool_executor: Option<Arc<dyn NestedToolExecutor>>,
}

impl ScopedExtensionSet {
    /// Overrides the nested tool executor attached to every rebuilt child
    /// context, letting a subagent route nested calls to its own agent slot.
    pub fn with_nested_tool_executor(
        mut self,
        executor: Arc<dyn NestedToolExecutor>,
    ) -> ScopedExtensionSet {
        self.nested_tool_executor = Some(executor);
        self
    }

    fn scoped_context(&self, source: &ScopedExtensionSource) -> ExtensionContext {
        let context = source.context.scoped(self.scope.clone());
        match &self.nested_tool_executor {
            Some(executor) => context.with_nested_tool_executor(Arc::clone(executor)),
            None => context,
        }
    }
    /// Rebuilds Lua tools with scoped contexts; later same-name registrations
    /// win and move to the end, matching snapshot ordering.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tools_with_origins()
            .into_iter()
            .map(|(tool, _)| tool)
            .collect()
    }

    pub fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        let mut active: Vec<(usize, &ToolRegistration)> = Vec::new();
        for (index, source) in self.sources.iter().enumerate() {
            for reg in &source.tools {
                if let Some(position) = active
                    .iter()
                    .position(|(_, existing)| existing.name == reg.name)
                {
                    active.remove(position);
                }
                active.push((index, reg));
            }
        }
        active
            .into_iter()
            .map(|(index, reg)| {
                let source = &self.sources[index];
                let origin = origin_for_extension(source.context.extension_id().as_str());
                let tool = Arc::new(LuaTool {
                    actor: source.actor.clone(),
                    context: self.scoped_context(source),
                    name: reg.name.clone(),
                    description: reg.description.clone(),
                    parameters: reg.parameters.clone(),
                    callback_key: reg.callback_key.clone(),
                    execution_mode: reg.execution_mode,
                    timeout: reg.timeout,
                    read_only: reg.read_only,
                    scope: reg.scope,
                    exposure: reg.exposure,
                    namespace: reg.namespace.clone(),
                    default_active: reg.default_active,
                    annotations: reg.annotations.clone(),
                }) as Arc<dyn Tool>;
                (tool, origin)
            })
            .collect()
    }

    /// Rebuilds one scoped Lua hook per extension plus a scoped event dispatch
    /// hook when the snapshot has event handlers.
    pub fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        let mut hooks: Vec<Arc<dyn Hook>> = Vec::new();
        for source in &self.sources {
            if source.hooks.is_empty() {
                continue;
            }
            hooks.push(Arc::new(LuaHook {
                actor: source.actor.clone(),
                context: self.scoped_context(source),
                hooks: source.hooks.clone(),
            }));
        }
        if snapshot_has_event_handlers(&self.snapshot) {
            hooks.push(Arc::new(EventDispatchHook::with_scope(
                Arc::clone(&self.snapshot),
                self.scope.clone(),
            )));
        }
        hooks
    }

    /// Rebuilds Lua middleware adapters with scoped contexts.
    pub fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        let mut middlewares: Vec<Arc<dyn Middleware>> = Vec::new();
        for source in &self.sources {
            for registration in &source.middlewares {
                middlewares.push(Arc::new(LuaMiddleware {
                    actor: source.actor.clone(),
                    context: self.scoped_context(source),
                    name: registration.name.clone(),
                    callbacks: registration.callbacks.clone(),
                }));
            }
        }
        middlewares
    }
}
