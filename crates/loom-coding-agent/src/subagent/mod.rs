//! Host implementation for delegating bounded work to fresh child sessions.

mod background;
mod background_tracker;
mod child;
mod derive;
mod notifications;
mod spawn;
mod worktree;

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, Weak};

use loom_core::{
    ErrorKind, HookRegistry, LoomError, Middleware, ModelParams, ModelProvider, Toolkit,
};
use loom_resources::ResourceSet;
use loom_session::SessionStore;
use loom_subagent::{
    RolloutBudget, SubagentDefinition, SubagentRegistry, SubagentRuntime, TaskSpawner,
};

use crate::config::{self, Config, ResolvedModel, build_catalog, build_subagent_registry};
use crate::context_files::ContextPromptHook;
use crate::permission::CodingPermissionSnapshot;
use crate::session_build::SteerHandle;
use loom_ext::ExtensionRuntimeHost;
use loom_ext::extension_session::{ExtensionRuntime, NestedAgentSlot};

use derive::derive_child_context;
use spawn::{ChildMetadata, child_metadata};

pub use background::SendMessageOutcome;
pub(crate) use notifications::status_event_sink;
pub use notifications::{ADVISORY_WAKE_TURN_LIMIT, SubagentNotifications};
pub(crate) use worktree::worktree_path_for;

pub type ProviderResolver =
    Arc<dyn Fn(&ResolvedModel) -> Result<Arc<dyn ModelProvider>, LoomError> + Send + Sync>;

/// Snapshot of the parent session state a child inherits at run and spawn time.
#[derive(Clone)]
pub struct SubagentContext {
    pub workspace: PathBuf,
    pub store: Arc<dyn SessionStore>,
    /// Resolved session services inherited by children; `None` constructs
    /// workspace-derived defaults for manually built test contexts.
    pub services: Option<crate::session::SessionServices>,
    pub provider: Arc<dyn ModelProvider>,
    pub provider_name: String,
    pub model: String,
    pub params: ModelParams,
    pub config: Config,
    pub session_id: String,
    pub permission_snapshot: CodingPermissionSnapshot,
    pub resources: Arc<ResourceSet>,
    pub toolkit: Toolkit,
    /// Shared hooks excluding the workspace-bound context hook, which children
    /// rebuild for their own workspace from `context_hook`.
    pub hooks: HookRegistry,
    /// Extension middlewares only; session/workspace-bound runtime
    /// middlewares are reconstructed per child.
    pub middlewares: Vec<Arc<dyn Middleware>>,
    /// Context prompt hook template for rebinding child workspaces.
    pub context_hook: Option<Arc<ContextPromptHook>>,
    pub provider_resolver: Option<ProviderResolver>,
    /// Shared notification/wake handle installed by the owning session host.
    pub notifications: Option<SubagentNotifications>,
    /// Shared rollout budget for the session tree.
    pub budget: Option<Arc<RolloutBudget>>,
    /// Subagent definitions registered by loaded extensions.
    pub extension_definitions: Vec<SubagentDefinition>,
    /// Resolved model capabilities when known; derivation falls back to the
    /// catalog for manually constructed contexts.
    pub model_info: Option<loom_providers::ModelInfo>,
    /// Names of active tools owned by the built-in layer. Extension and MCP
    /// tools are excluded, even when they replace a built-in tool name.
    pub builtin_tool_names: HashSet<String>,
    /// Extension-provided hooks separate from inherited built-in hooks so a
    /// child derivation can replace them with child-scoped adapters.
    pub extension_hooks: HookRegistry,
    /// Extension host, if any, for deriving scoped child tools, hooks, and
    /// middlewares.
    pub extension_set: Option<Arc<dyn ExtensionRuntimeHost>>,
}

impl SubagentContext {
    /// Build the hook chain for a child run: this context's workspace-bound
    /// context hook first, then the stateless shared hooks in order.
    pub(crate) fn hooks_for_child_run(&self) -> HookRegistry {
        let mut hooks = HookRegistry::new();
        if let Some(context_hook) = &self.context_hook {
            hooks.add(context_hook.clone());
        }
        for hook in self.hooks.hooks() {
            hooks.add(hook.clone());
        }
        for hook in self.extension_hooks.hooks() {
            hooks.add(hook.clone());
        }
        hooks
    }
}

/// Spawns detached background tasks on the ambient tokio runtime.
struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(future);
            }
            Err(_) => {
                std::thread::spawn(move || {
                    if let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        runtime.block_on(future);
                    }
                });
            }
        }
    }
}

/// State shared by all [`SubagentHost`] clones and held only weakly by the
/// background launchers/runners so runtime child registries never keep the
/// host alive.
pub(crate) struct HostInner {
    pub(crate) runtime: Arc<SubagentRuntime>,
    pub(crate) contexts: StdMutex<HostContexts>,
    pub(crate) registry: StdMutex<SubagentRegistry>,
    pub(crate) steers: StdMutex<HashMap<String, SteerHandle>>,
    extension_source_fingerprint: StdMutex<Option<u64>>,
    pub(crate) background: background_tracker::BackgroundTracker,
    nested_runtime: StdMutex<Option<ExtensionRuntime>>,
    nested_agents: StdMutex<HashMap<String, NestedAgentSlot>>,
}

pub(crate) struct HostContexts {
    pub(crate) root: SubagentContext,
    pub(crate) derived: HashMap<String, (u64, SubagentContext)>,
    pub(crate) next_token: u64,
}

/// Shared delegation host: owns the runtime limits and a mutable current
/// context slot that sessions refresh whenever the active model, provider, or
/// session identity changes.
#[derive(Clone)]
pub struct SubagentHost {
    inner: Arc<HostInner>,
}

pub(crate) fn host_from_inner(inner: Arc<HostInner>) -> SubagentHost {
    SubagentHost { inner }
}

/// Removes a child's registered context when its run ends, including on
/// cancellation, timeout, error, or early return.
pub(crate) struct ChildContextGuard {
    inner: Weak<HostInner>,
    session_id: String,
    token: Option<u64>,
}

impl Drop for ChildContextGuard {
    fn drop(&mut self) {
        let Some(token) = self.token else {
            return;
        };
        if let Some(inner) = self.inner.upgrade() {
            let mut guard = inner
                .contexts
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if guard
                .derived
                .get(&self.session_id)
                .is_some_and(|(current, _)| *current == token)
            {
                guard.derived.remove(&self.session_id);
            }
            drop(guard);
            inner
                .nested_agents
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&self.session_id);
        }
    }
}

fn registry_for_context(context: &SubagentContext) -> Result<SubagentRegistry, LoomError> {
    let catalog = match &context.services {
        Some(services) => services.build_model_catalog(&context.config),
        None => build_catalog(&context.config),
    };
    build_subagent_registry(
        &context.config,
        &catalog,
        &context.provider_name,
        &context.extension_definitions,
    )
}

impl SubagentHost {
    pub fn new(context: SubagentContext) -> Result<Self, LoomError> {
        let limits = context.config.subagent.resolved();
        let registry = registry_for_context(&context)?;
        let config_dir = context
            .services
            .as_ref()
            .map(|services| services.config_dir().to_path_buf())
            .unwrap_or_else(|| crate::session_build::config_dir(&context.workspace));
        let base_resources = match &context.services {
            Some(services) => services.load_base_resources(context.config.trust_project),
            None => {
                let layout =
                    config::workspace_layout_with_config_dir(&context.workspace, &config_dir);
                loom_resources::load_resources(&layout, context.config.trust_project)
            }
        };
        let include_bundled_goal = match &context.services {
            Some(services) => services.use_bundled_goal_for(&context.config),
            None => context.config.extensions_host_enabled(),
        };
        let extension_source_fingerprint = Some(
            crate::session_build::extension_source_fingerprint_with_base(
                &context.workspace,
                &context.config,
                &config_dir,
                &base_resources,
                include_bundled_goal,
            ),
        );
        let max_background_children = context.config.subagent.resolved_max_background_children();
        let runtime = match &context.budget {
            Some(budget) => SubagentRuntime::with_spawner_and_budget(
                limits,
                Arc::new(TokioSpawner),
                budget.clone(),
            ),
            None => SubagentRuntime::with_spawner(limits, Arc::new(TokioSpawner)),
        }
        .with_max_background_children(max_background_children);
        Ok(Self {
            inner: Arc::new(HostInner {
                runtime: Arc::new(runtime),
                contexts: StdMutex::new(HostContexts {
                    root: context,
                    derived: HashMap::new(),
                    next_token: 0,
                }),
                registry: StdMutex::new(registry),
                steers: StdMutex::new(HashMap::new()),
                extension_source_fingerprint: StdMutex::new(extension_source_fingerprint),
                background: background_tracker::BackgroundTracker::default(),
                nested_runtime: StdMutex::new(None),
                nested_agents: StdMutex::new(HashMap::new()),
            }),
        })
    }

    pub fn runtime(&self) -> Arc<SubagentRuntime> {
        self.inner.runtime.clone()
    }

    /// Attach the session's extension runtime so derived children route nested
    /// extension tool calls to their own agent instead of the root agent.
    pub(crate) fn set_nested_runtime(&self, runtime: ExtensionRuntime) {
        *self
            .inner
            .nested_runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(runtime);
    }

    /// Nested tool executor bound to `child_session_id`'s own agent slot.
    pub(crate) fn nested_sink_for_child(
        &self,
        child_session_id: &str,
    ) -> Option<Arc<dyn loom_ext::NestedToolExecutor>> {
        let runtime = self
            .inner
            .nested_runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()?;
        let slot = {
            let mut slots = self
                .inner
                .nested_agents
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            slots
                .entry(child_session_id.to_string())
                .or_insert_with(|| Arc::new(StdMutex::new(None)))
                .clone()
        };
        Some(runtime.nested_sink_for_slot(slot))
    }

    /// Install the agent of a running child into its nested tool slot.
    pub(crate) fn set_child_nested_agent(&self, child_session_id: &str, agent: loom_core::Agent) {
        let slot = {
            let mut slots = self
                .inner
                .nested_agents
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            slots
                .entry(child_session_id.to_string())
                .or_insert_with(|| Arc::new(StdMutex::new(None)))
                .clone()
        };
        *slot.lock().unwrap_or_else(|error| error.into_inner()) = Some(agent);
    }

    pub(crate) fn clear_child_nested_agent(&self, child_session_id: &str) {
        self.inner
            .nested_agents
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(child_session_id);
    }

    /// Clone the current definitions registry. Definitions are built-in
    /// `default`, extension definitions, and config definitions in precedence
    /// order with the global timeout applied.
    pub fn registry(&self) -> SubagentRegistry {
        self.inner
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Resolve one definition by name, listing available names on failure.
    pub fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        self.registry().resolve(name)
    }

    /// Clone the current root context, or `None` if the shared slot is
    /// poisoned.
    pub fn snapshot(&self) -> Option<SubagentContext> {
        self.inner
            .contexts
            .lock()
            .ok()
            .map(|guard| guard.root.clone())
    }

    pub(crate) fn context(&self) -> Result<SubagentContext, LoomError> {
        self.snapshot().ok_or_else(|| {
            LoomError::new(
                loom_core::ErrorKind::Internal,
                "subagent context is not available",
            )
        })
    }

    /// Resolve the effective context for `session_id`: the root context,
    /// a registered derived child context, or one derived on demand from the
    /// root through pinned child metadata chains (cold resume/ancestors).
    pub fn context_for(&self, session_id: &str) -> Result<SubagentContext, LoomError> {
        let (root, cached) = {
            let guard = self
                .inner
                .contexts
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if guard.root.session_id == session_id {
                return Ok(guard.root.clone());
            }
            if let Some((_, context)) = guard.derived.get(session_id) {
                return Ok(context.clone());
            }
            let cached: HashMap<String, SubagentContext> = guard
                .derived
                .iter()
                .map(|(id, (_, context))| (id.clone(), context.clone()))
                .collect();
            (guard.root.clone(), cached)
        };
        let mut chain: Vec<(String, ChildMetadata)> = Vec::new();
        let mut visited: HashSet<String> = HashSet::new();
        let mut current_id = session_id.to_string();
        let mut base = loop {
            if current_id == root.session_id {
                break root.clone();
            }
            if let Some(context) = cached.get(&current_id) {
                break context.clone();
            }
            if !visited.insert(current_id.clone()) {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("subagent context chain cycle at session `{current_id}`"),
                ));
            }
            let session = root.store.load(&current_id).map_err(|error| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("cannot resolve subagent context for session `{current_id}`: {error}"),
                )
            })?;
            let metadata = child_metadata(&session).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "session `{current_id}` is not the root session and has no subagent metadata"
                    ),
                )
            })?;
            let parent_id = metadata
                .parent_session_id
                .clone()
                .filter(|id| !id.trim().is_empty())
                .ok_or_else(|| {
                    LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!(
                            "child session `{current_id}` metadata is missing parent_session_id"
                        ),
                    )
                })?;
            chain.push((current_id.clone(), metadata));
            current_id = parent_id;
        };
        chain.reverse();
        let mut derived_now = Vec::new();
        for (child_id, metadata) in chain {
            let definition = metadata.definition_spec.ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_id}` metadata is missing pinned definition"),
                )
            })?;
            let depth = metadata.depth.ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_id}` metadata is missing depth"),
                )
            })?;
            let worktree_path = if let Some(path) = metadata.worktree_path {
                Some(path)
            } else if metadata.worktree {
                Some(worktree_path_for(&base.workspace, &child_id)?)
            } else {
                None
            };
            base = derive_child_context(
                self,
                &base,
                &child_id,
                &definition,
                depth,
                worktree_path.as_deref(),
            )?;
            derived_now.push(child_id);
        }
        // Cold-derived contexts are not running; discard their nested tool
        // slots so lookups cannot leave orphaned slots behind.
        for child_id in derived_now {
            self.clear_child_nested_agent(&child_id);
        }
        Ok(base)
    }

    pub(crate) fn register_child_context(
        &self,
        session_id: &str,
        context: SubagentContext,
    ) -> ChildContextGuard {
        let token = {
            let mut guard = self
                .inner
                .contexts
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if session_id == guard.root.session_id {
                return ChildContextGuard {
                    inner: Arc::downgrade(&self.inner),
                    session_id: session_id.to_string(),
                    token: None,
                };
            }
            let token = guard.next_token;
            guard.next_token = guard.next_token.wrapping_add(1);
            guard
                .derived
                .insert(session_id.to_string(), (token, context));
            token
        };
        ChildContextGuard {
            inner: Arc::downgrade(&self.inner),
            session_id: session_id.to_string(),
            token: Some(token),
        }
    }

    /// Check that `context` produces a valid definition registry without
    /// mutating the host. Used by reload validation to fail closed before
    /// swapping extension generations.
    pub fn validate_context(&self, context: &SubagentContext) -> Result<(), LoomError> {
        registry_for_context(context).map(|_| ())
    }

    /// Atomically replace the root context and its definitions registry.
    /// Invalid definitions return an error and leave both unchanged.
    pub fn update_context(&self, context: SubagentContext) -> Result<(), LoomError> {
        let registry = registry_for_context(&context)?;
        let mut registry_guard = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut contexts_guard = self
            .inner
            .contexts
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if contexts_guard.root.session_id != context.session_id {
            contexts_guard.derived.clear();
        }
        *registry_guard = registry;
        contexts_guard.root = context;
        Ok(())
    }

    pub(crate) fn extension_sources_match(&self, fingerprint: u64) -> bool {
        self.inner
            .extension_source_fingerprint
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .is_some_and(|recorded| recorded == fingerprint)
    }

    pub(crate) fn record_extension_sources(&self, fingerprint: u64) {
        *self
            .inner
            .extension_source_fingerprint
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(fingerprint);
    }

    /// Cancel all running background children and refuse future background
    /// launches or sends on this host's runtime.
    pub fn shutdown(&self) {
        self.clear_background();
        self.inner.runtime.shutdown();
    }

    /// Queue steer input into a running child agent registered for
    /// `child_session_id`. Returns `false` when no run is active.
    pub(crate) fn steer_child(
        &self,
        child_session_id: &str,
        input: &str,
    ) -> Result<bool, LoomError> {
        let handle = self
            .inner
            .steers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(child_session_id)
            .cloned();
        match handle {
            Some(handle) => {
                handle.steer(input.to_string());
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

#[cfg(test)]
mod tests;
