//! Host implementation for delegating bounded work to fresh child sessions.

mod background;
mod background_tracker;
pub mod builtins;
mod child;
mod child_helpers;
mod child_lifecycle;
mod derive;
mod derive_runtime;
mod notifications;
mod skills;
mod skills_deps;
mod spawn;
mod telemetry;
mod tool_host;
mod worktree;

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex, OnceLock, Weak};

use async_trait::async_trait;
use loom_artifacts::{BlobStore, ContextHandleRef};
use loom_core::{
    ArtifactRef, ErrorKind, HookRegistry, LoomError, Middleware, ModelParams, ModelProvider,
    PermissionBroker, PromptSection, Toolkit,
};
use loom_mcp::McpServerConfig;
use loom_resources::{ResourceSet, ResourceSnapshotHandle};
use loom_session::SessionStore;
use loom_subagent::{
    ChildApprovalCleanupHook, ChildServiceGrants, DiscoveryReport, LoadedDefinition, ResolvedRule,
    RolloutBudget, ScopedHandlePolicy, SubagentDefinition, SubagentLifecycleObserver,
    SubagentRegistry, SubagentRuntime, TaskSpawner, authorize_context_refs_fail_closed,
    persist_blob_grant_entry,
};

use crate::config::{Config, ResolvedModel, build_catalog, discover_coding_subagents};
use crate::context_files::ContextPromptHook;
use crate::permission::CodingPermissionSnapshot;
use loom_ext_host::CompositeExtensionHost;
use loom_runtime::RuntimeExtensionController;
use loom_runtime::session::SteerHandle;

use derive::derive_child_context_with_provenance;
use skills::DefinitionProvenance;
pub use skills::{
    DEFAULT_SUBAGENT_SKILL_PRELOAD_ITEM_BYTES, DEFAULT_SUBAGENT_SKILL_PRELOAD_TOTAL_BYTES,
};
pub(crate) use spawn::{ChildMetadata, child_metadata};

pub use builtins::{
    GENERAL_PURPOSE_SUBAGENT_NAME, RESEARCH_SUBAGENT_NAME, SELF_SUBAGENT_NAME,
    builtin_subagent_definitions,
};
pub use tool_host::CodingDelegateTool;

/// Parent session id recorded in a child session's spawn metadata. Hosts use
/// this through the generic `session/list` decorator hook.
pub(crate) fn session_parent_id(session: &loom_session::Session) -> Option<String> {
    let parent = child_metadata(session)?.parent_session_id?;
    (parent != session.id).then_some(parent)
}

pub use background::SendMessageOutcome;
pub use child_lifecycle::ChildApprovalBrokerFactory;
pub(crate) use notifications::notification_sink;
pub use notifications::{ADVISORY_WAKE_TURN_LIMIT, SubagentNotifications};
pub(crate) use worktree::worktree_path_for_config_dir;
pub use worktree::{WorktreeLandingOutcome, land_and_remove_worktree, land_worktree_changes};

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
    pub resources_snapshot: ResourceSnapshotHandle,
    /// Active runtime skills settings inherited from the parent session
    /// (enable switch, paging/file caps, bundle limits, deduplication).
    pub skills_config: loom_runtime::SkillsRuntimeConfig,
    /// Monotonic skill-name allowlist inherited when an ancestor subagent was
    /// narrowed by non-empty `dependencies.skills`.
    pub skill_allowlist: Option<BTreeSet<String>>,
    /// True when the parent profile or an ancestor subagent explicitly
    /// excluded `"skill"` via `disallowed_tools` or a `tools` allowlist so
    /// child derivation never seeds `"skill"` back in.
    pub skill_tool_excluded: bool,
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
    pub extension_set: Option<Arc<CompositeExtensionHost>>,
    /// Guarded scoped extension contributions bound to this child context's
    /// scope. Dropping the last clone revokes the child's call leases.
    pub scoped_contributions: Option<Arc<loom_ext_host::ScopedContributions>>,
    /// Configured MCP servers snapshotted at parent session startup for
    /// `OnDemand` inheritance and reference validation.
    pub mcp_servers_snapshot: Option<BTreeMap<String, McpServerConfig>>,
    /// User-layer MCP servers used when validating project-sourced overrides.
    pub user_mcp_servers: Option<BTreeMap<String, McpServerConfig>>,
    /// Immediate parent's narrowed prompt sections used when cloning `self`.
    pub parent_prompt_sections: Option<Vec<PromptSection>>,
    /// Plain-text rule fragments resolved from this definition's
    /// `dependencies.rules`.
    pub resolved_rules: Vec<ResolvedRule>,
}

impl SubagentContext {
    /// Current merged [`ResourceSet`] from the live [`ResourceSnapshotHandle`].
    pub fn resources(&self) -> Arc<ResourceSet> {
        self.resources_snapshot.resources()
    }

    pub(crate) fn config_dir(&self) -> Option<&std::path::Path> {
        self.services.as_ref().map(|services| services.config_dir())
    }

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
    pub(crate) discovery_report: StdMutex<DiscoveryReport>,
    pub(crate) steers: StdMutex<HashMap<String, SteerHandle>>,
    pub(crate) background: background_tracker::BackgroundTracker,
    pub(crate) service_grants: StdMutex<ChildServiceGrants>,
    pub(crate) parent_approval_broker: StdMutex<Option<Arc<dyn PermissionBroker>>>,
    pub(crate) child_approval_broker_factory:
        StdMutex<Option<child_lifecycle::ChildApprovalBrokerFactory>>,
    pub(crate) child_turn_sinks:
        StdMutex<HashMap<String, tokio::sync::mpsc::UnboundedSender<loom_core::AgentEvent>>>,
    pub(crate) approval_cleanup_handlers: StdMutex<Vec<ChildApprovalCleanupHook>>,
    pub(crate) child_model_targets: StdMutex<HashMap<String, child_lifecycle::ChildModelHandles>>,
    pub(crate) kill_diffs: StdMutex<HashMap<String, String>>,
    pub(crate) child_telemetry: telemetry::ChildTelemetryStore,
    pub(crate) child_lifecycle_observer: StdMutex<Option<telemetry::ChildLifecycleObserver>>,
    extension_controller: StdMutex<Option<Arc<RuntimeExtensionController>>>,
    task_registry: StdMutex<Option<Arc<loom_tasks::TaskRegistry>>>,
    child_task_wakers: StdMutex<HashMap<String, loom_tasks::TaskWakerGuard>>,
}

pub(crate) struct HostContexts {
    pub(crate) root: SubagentContext,
    pub(crate) derived: HashMap<String, (u64, SubagentContext)>,
    pub(crate) child_handle_policies: HashMap<String, (u64, ScopedHandlePolicy)>,
    pub(crate) child_context_budgets: HashMap<String, (u64, Option<usize>)>,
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
            if guard
                .child_handle_policies
                .get(&self.session_id)
                .is_some_and(|(current, _)| *current == token)
            {
                guard.child_handle_policies.remove(&self.session_id);
            }
            if guard
                .child_context_budgets
                .get(&self.session_id)
                .is_some_and(|(current, _)| *current == token)
            {
                guard.child_context_budgets.remove(&self.session_id);
            }
            drop(guard);
            if let Some(controller) = inner
                .extension_controller
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .clone()
            {
                controller.nested_tool.unregister_agent(&self.session_id);
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let session_id = self.session_id.clone();
                    handle.spawn(async move {
                        controller.clear_session(&session_id).await;
                    });
                }
            }
        }
    }
}

fn discovery_report_for_context(context: &SubagentContext) -> Result<DiscoveryReport, LoomError> {
    let catalog = match &context.services {
        Some(services) => services.build_model_catalog(&context.config),
        None => build_catalog(&context.config),
    };
    let config_dir = context
        .services
        .as_ref()
        .map(|services| services.config_dir().to_path_buf());
    discover_coding_subagents(
        &context.workspace,
        config_dir.as_deref(),
        &context.config,
        &catalog,
        &context.provider_name,
        &context.extension_definitions,
    )
}

struct CodingSubagentObserver {
    host: Arc<OnceLock<Weak<HostInner>>>,
}

impl SubagentLifecycleObserver for CodingSubagentObserver {
    fn on_killed(&self, child_session_id: &str) {
        if let Some(inner) = self.host.get().and_then(Weak::upgrade) {
            host_from_inner(inner).cleanup_killed_child(child_session_id);
        }
    }

    fn on_approval_cleanup(&self, child_session_id: &str) {
        if let Some(inner) = self.host.get().and_then(Weak::upgrade) {
            let handlers = inner
                .approval_cleanup_handlers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            for handler in handlers {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    handler(child_session_id);
                }));
            }
        }
    }
}

impl SubagentHost {
    pub fn new(context: SubagentContext) -> Result<Self, LoomError> {
        let limits = context.config.subagent.resolved();
        let report = discovery_report_for_context(&context)?;
        let registry = report.registry.clone();
        let max_background_children = context.config.subagent.resolved_max_background_children();
        let host_slot: Arc<OnceLock<Weak<HostInner>>> = Arc::new(OnceLock::new());
        let blob_slot = Arc::clone(&host_slot);
        let runtime = SubagentRuntime::builder(limits)
            .spawner(Arc::new(TokioSpawner))
            .optional_budget(context.budget.clone())
            .max_background_children(max_background_children)
            .parent_blob_store_resolver(Arc::new(move |parent_session_id: &str| {
                let inner = blob_slot.get().and_then(Weak::upgrade)?;
                host_from_inner(inner).blob_store_for_parent(parent_session_id)
            }))
            .observer(Arc::new(CodingSubagentObserver {
                host: Arc::clone(&host_slot),
            }))
            .build();
        let host = Self {
            inner: Arc::new(HostInner {
                runtime: Arc::new(runtime),
                contexts: StdMutex::new(HostContexts {
                    root: context,
                    derived: HashMap::new(),
                    child_handle_policies: HashMap::new(),
                    child_context_budgets: HashMap::new(),
                    next_token: 0,
                }),
                registry: StdMutex::new(registry),
                discovery_report: StdMutex::new(report),
                steers: StdMutex::new(HashMap::new()),
                background: background_tracker::BackgroundTracker::default(),
                service_grants: StdMutex::new(ChildServiceGrants::deny_all()),
                parent_approval_broker: StdMutex::new(None),
                child_approval_broker_factory: StdMutex::new(None),
                child_turn_sinks: StdMutex::new(HashMap::new()),
                approval_cleanup_handlers: StdMutex::new(Vec::new()),
                child_model_targets: StdMutex::new(HashMap::new()),
                kill_diffs: StdMutex::new(HashMap::new()),
                child_telemetry: telemetry::ChildTelemetryStore::default(),
                child_lifecycle_observer: StdMutex::new(None),
                extension_controller: StdMutex::new(None),
                task_registry: StdMutex::new(None),
                child_task_wakers: StdMutex::new(HashMap::new()),
            }),
        };
        let _ = host_slot.set(Arc::downgrade(&host.inner));
        Ok(host)
    }

    pub fn runtime(&self) -> Arc<SubagentRuntime> {
        self.inner.runtime.clone()
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Attach the session's extension controller so derived children register
    /// their own agent in the scoped nested-tool service and clean up on exit.
    pub(crate) fn set_extension_controller(
        &self,
        controller: Option<Arc<RuntimeExtensionController>>,
    ) {
        *self
            .inner
            .extension_controller
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = controller;
    }

    pub(crate) fn extension_host(&self) -> Option<Arc<loom_ext_host::CompositeExtensionHost>> {
        self.inner
            .extension_controller
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
            .map(|controller| controller.host())
    }

    /// Attach the session's shared [`loom_tasks::TaskRegistry`] so derived
    /// children bind isolated `bash` and `task_*` tools to their own session
    /// id and cancel descendant background tasks on stop/kill/shutdown.
    pub(crate) fn set_task_registry(&self, registry: Option<Arc<loom_tasks::TaskRegistry>>) {
        *self
            .inner
            .task_registry
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = registry;
    }

    pub(crate) fn task_registry(&self) -> Option<Arc<loom_tasks::TaskRegistry>> {
        self.inner
            .task_registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Ensure a single per-session task completion waker is registered for
    /// `child_session_id` so background task completions wake or queue onto
    /// the child through [`SubagentRuntime`] even while the child is `Idle`.
    pub(crate) fn ensure_child_task_waker(&self, child_session_id: &str) {
        let Some(registry) = self.task_registry() else {
            return;
        };
        let Some(notifications) = registry.notifications().cloned() else {
            return;
        };
        let mut wakers = self
            .inner
            .child_task_wakers
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if wakers.contains_key(child_session_id) {
            return;
        }
        let weak = Arc::downgrade(&self.inner);
        let child_id = child_session_id.to_string();
        let waker = Self::build_child_task_waker(weak, child_id, notifications.clone());
        let guard = notifications.register_session_waker(child_session_id, waker);
        wakers.insert(child_session_id.to_string(), guard);
    }

    fn build_child_task_waker(
        weak: Weak<HostInner>,
        child_id: String,
        notif: loom_tasks::TaskNotifications,
    ) -> Arc<dyn Fn() + Send + Sync> {
        Arc::new(move || {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let host = host_from_inner(inner);
            let is_killed = |h: &SubagentHost| {
                matches!(
                    h.runtime().child_status(&child_id).map(|s| s.state),
                    Some(loom_subagent::ChildState::Killed)
                )
            };
            if is_killed(&host) {
                notif.clear_wake_inputs(&child_id);
                host.remove_child_task_waker(&child_id);
                return;
            }
            // Keep the waker alive while inputs are drained and dispatched so a
            // concurrent Completed callback cannot clear wake_eligible mid-wake.
            let wake_guard = host.begin_in_flight_task_wake(&child_id);
            let inputs = notif.take_wake_inputs(&child_id);
            for wake in inputs {
                let err = match host
                    .runtime()
                    .queue_agent_input_with_outcome(&child_id, wake.input.clone())
                {
                    Ok(_) => continue,
                    Err(err) => err,
                };
                if is_killed(&host) {
                    notif.clear_wake_inputs(&child_id);
                    host.remove_child_task_waker(&child_id);
                    return;
                }
                if err.kind == ErrorKind::InvalidRequest
                    && host.is_background_wake_eligible(&child_id)
                    && (host.runtime().child_status(&child_id).is_none()
                        || !host.runtime().has_resume_setup(&child_id))
                {
                    match host.cold_resume_child_for_wake(&child_id) {
                        Ok(()) => {
                            let _ = host
                                .runtime()
                                .queue_agent_input_with_outcome(&child_id, wake.input);
                        }
                        Err(resume_err) => {
                            tracing::warn!(
                                child_session_id = %child_id,
                                error = %resume_err,
                                "failed to cold-resume child for task wake"
                            );
                        }
                    }
                }
            }
            drop(wake_guard);
            host.prune_idle_child_task_waker(&child_id);
        })
    }

    pub(crate) fn remove_child_task_waker(&self, child_session_id: &str) {
        let guard = self
            .inner
            .child_task_wakers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(child_session_id);
        drop(guard);
        self.clear_background_wake_eligible(child_session_id);
    }

    pub(crate) fn remove_child_task_waker_if_no_active_tasks(&self, child_session_id: &str) {
        if let Some(registry) = self.task_registry()
            && !registry.has_pending_activity(child_session_id)
            && !self.has_in_flight_task_wakes(child_session_id)
        {
            self.remove_child_task_waker(child_session_id);
        }
    }

    pub(crate) fn prune_idle_child_task_waker(&self, child_session_id: &str) {
        if matches!(
            self.runtime()
                .child_status(child_session_id)
                .map(|s| s.state),
            Some(loom_subagent::ChildState::Running)
        ) {
            return;
        }
        self.remove_child_task_waker_if_no_active_tasks(child_session_id);
    }

    /// Collect all tracked descendant child session ids under `root_id`
    /// (breadth-first, excluding `root_id`).
    pub(crate) fn collect_descendants(&self, root_id: &str) -> Vec<String> {
        let all = self.runtime().list_children(None);
        let mut result = Vec::new();
        let mut frontier = std::collections::VecDeque::new();
        let mut seen = HashSet::new();
        seen.insert(root_id.to_string());
        frontier.push_back(root_id.to_string());
        while let Some(parent) = frontier.pop_front() {
            for child in &all {
                if child.parent_session_id == parent && seen.insert(child.child_session_id.clone())
                {
                    result.push(child.child_session_id.clone());
                    frontier.push_back(child.child_session_id.clone());
                }
            }
        }
        result
    }

    /// Cancel all background tasks belonging to `child_session_id`, clear its
    /// queued task wake inputs, and unregister its task waker.
    pub(crate) fn cancel_child_tasks(&self, child_session_id: &str) {
        self.remove_child_task_waker(child_session_id);
        if let Some(registry) = self.task_registry() {
            registry.cancel_branch_sync(child_session_id);
            if let Some(notifications) = registry.notifications() {
                notifications.clear_wake_inputs(child_session_id);
            }
        }
    }

    /// Install the agent of a running child into the controller's nested tool
    /// service under `child_session_id`.
    pub(crate) fn set_child_nested_agent(&self, child_session_id: &str, agent: loom_core::Agent) {
        if let Some(controller) = self
            .inner
            .extension_controller
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
        {
            controller
                .nested_tool
                .register_agent(child_session_id, agent);
        }
    }

    pub(crate) fn clear_child_nested_agent(&self, child_session_id: &str) {
        if let Some(controller) = self
            .inner
            .extension_controller
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
        {
            controller.nested_tool.unregister_agent(child_session_id);
        }
    }

    /// Clone the current definitions registry. Definitions follow discovery
    /// precedence (built-ins `general-purpose`/`research`/`self`, plugins,
    /// global, workspace, personal customization, and config overrides) with
    /// the global timeout applied.
    pub fn registry(&self) -> SubagentRegistry {
        self.inner
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Clone the latest discovery report including diagnostics, shadowed
    /// entries, sources, overrides, and token estimates.
    pub fn discovery_report(&self) -> DiscoveryReport {
        self.inner
            .discovery_report
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Resolve one definition by name, listing available names on failure.
    pub fn resolve_definition(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        self.registry().resolve(name)
    }

    /// Resolve full [`LoadedDefinition`] metadata for a definition name.
    pub fn resolve_loaded_definition(&self, name: &str) -> Option<LoadedDefinition> {
        self.registry().get_loaded(name).cloned()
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
                Some(worktree_path_for_config_dir(
                    &base.workspace,
                    base.config_dir(),
                    &child_id,
                )?)
            } else {
                None
            };
            let provenance = DefinitionProvenance {
                origin_path: metadata.origin_path,
                source: metadata.definition_source,
            };
            base = derive_child_context_with_provenance(
                self,
                &base,
                &child_id,
                &definition,
                depth,
                worktree_path.as_deref(),
                &provenance,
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

    pub(crate) fn register_child_context_with_scope(
        &self,
        session_id: &str,
        context: SubagentContext,
        handle_policy: ScopedHandlePolicy,
        context_budget: Option<usize>,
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
            guard
                .child_handle_policies
                .insert(session_id.to_string(), (token, handle_policy));
            guard
                .child_context_budgets
                .insert(session_id.to_string(), (token, context_budget));
            token
        };
        ChildContextGuard {
            inner: Arc::downgrade(&self.inner),
            session_id: session_id.to_string(),
            token: Some(token),
        }
    }

    /// Enforce fail-closed handle attenuation for delegations initiated by
    /// `caller_session_id`. Root sessions hold ambient workspace authority;
    /// delegated children may only grant handles they are themselves
    /// authorized to read.
    pub(crate) fn authorize_context_refs_for(
        &self,
        caller_session_id: &str,
        context_refs: &[ContextHandleRef],
    ) -> Result<(), LoomError> {
        let (root_id, store, active_policy) = {
            let guard = self
                .inner
                .contexts
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (
                guard.root.session_id.clone(),
                guard.root.store.clone(),
                guard
                    .child_handle_policies
                    .get(caller_session_id)
                    .map(|(_, policy)| policy.clone()),
            )
        };
        authorize_context_refs_fail_closed(
            caller_session_id,
            &root_id,
            active_policy.as_ref(),
            context_refs,
            || derive::reconstruct_child_handle_policy(store.as_ref(), caller_session_id),
        )
    }

    /// Grant `blob_id` to `parent_session_id` when it is a delegated child
    /// session (not the root session): updates its active `ScopedHandlePolicy`
    /// in memory and persists a trusted `blob_grant` record in its session log
    /// so the parent child can read the spilled blob immediately and on resume.
    pub(crate) fn grant_blob_to_parent_session(&self, parent_session_id: &str, blob_id: &str) {
        let Ok(normalized) = loom_artifacts::normalize_blob_id(blob_id) else {
            return;
        };
        let (root_id, store, active_policy) = {
            let guard = self
                .inner
                .contexts
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (
                guard.root.session_id.clone(),
                guard.root.store.clone(),
                guard
                    .child_handle_policies
                    .get(parent_session_id)
                    .map(|(_, policy)| policy.clone()),
            )
        };
        if parent_session_id == root_id {
            return;
        }
        if let Some(policy) = &active_policy {
            policy.allow_handle(ContextHandleRef::Blob(normalized.clone()));
        }
        if let Ok(entry) = persist_blob_grant_entry(store.as_ref(), parent_session_id, &normalized)
            && let Some(policy) = &active_policy
        {
            policy.allow_handle(ContextHandleRef::SessionEntry(entry.id));
        }
    }

    /// Resolve a [`BlobStore`] targeting `parent_session_id`'s workspace. When
    /// `parent_session_id` is a non-root child session, every blob persisted
    /// via `put` is automatically granted to `parent_session_id`.
    pub(crate) fn blob_store_for_parent(
        &self,
        parent_session_id: &str,
    ) -> Option<Arc<dyn BlobStore>> {
        let parent_context = self
            .context_for(parent_session_id)
            .ok()
            .or_else(|| self.snapshot())?;
        let raw_store: Arc<dyn BlobStore> = match &parent_context.services {
            Some(services) => services.blob_store_for_workspace(&parent_context.workspace),
            None => Arc::new(crate::artifacts::FileBlobStore::for_layout(
                &crate::config::workspace_layout(&parent_context.workspace),
            )),
        };
        let root_id = self.snapshot().map(|root| root.session_id);
        if root_id.as_deref() == Some(parent_session_id) {
            return Some(raw_store);
        }
        Some(Arc::new(ParentGrantingBlobStore {
            inner: raw_store,
            host: Arc::downgrade(&self.inner),
            parent_session_id: parent_session_id.to_string(),
        }))
    }

    /// Resolve the active or persisted context token budget ceiling for
    /// `parent_session_id`, if it is a narrowed child session.
    pub(crate) fn parent_context_budget_for(&self, parent_session_id: &str) -> Option<usize> {
        let (root_id, store, active_budget) = {
            let guard = self
                .inner
                .contexts
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            (
                guard.root.session_id.clone(),
                guard.root.store.clone(),
                guard
                    .child_context_budgets
                    .get(parent_session_id)
                    .map(|(_, budget)| *budget),
            )
        };
        if parent_session_id == root_id {
            return None;
        }
        if let Some(budget) = active_budget {
            return budget.filter(|&b| b > 0);
        }
        store
            .load(parent_session_id)
            .ok()
            .and_then(|session| child_metadata(&session))
            .and_then(|meta| meta.context_manifest)
            .and_then(|manifest| manifest.context_budget)
            .filter(|&b| b > 0)
    }

    /// Check that `context` produces a valid definition registry without
    /// mutating the host. Used by reload validation to fail closed before
    /// swapping extension generations.
    pub fn validate_context(&self, context: &SubagentContext) -> Result<(), LoomError> {
        discovery_report_for_context(context).map(|_| ())
    }

    /// Atomically replace the root context and its definitions registry.
    /// Invalid definitions return an error and leave both unchanged.
    pub fn update_context(&self, context: SubagentContext) -> Result<(), LoomError> {
        let report = discovery_report_for_context(&context)?;
        let registry = report.registry.clone();
        let mut registry_guard = self
            .inner
            .registry
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut report_guard = self
            .inner
            .discovery_report
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let mut contexts_guard = self
            .inner
            .contexts
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if contexts_guard.root.session_id != context.session_id {
            contexts_guard.derived.clear();
            contexts_guard.child_handle_policies.clear();
            contexts_guard.child_context_budgets.clear();
        }
        *registry_guard = registry;
        *report_guard = report;
        contexts_guard.root = context;
        Ok(())
    }

    /// Cancel all running background children and refuse future background
    /// launches or sends on this host's runtime.
    pub fn shutdown(&self) {
        let mut child_ids: BTreeSet<String> = self
            .inner
            .runtime
            .list_children(None)
            .into_iter()
            .map(|c| c.child_session_id)
            .collect();
        child_ids.extend(
            self.inner
                .child_task_wakers
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .keys()
                .cloned(),
        );
        self.clear_background();
        self.inner.runtime.shutdown();
        for child_id in child_ids {
            self.cancel_child_tasks(&child_id);
        }
        let wakers: Vec<_> = self
            .inner
            .child_task_wakers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .drain()
            .collect();
        drop(wakers);
    }

    /// Queue steer input into a running child agent registered for
    /// `child_session_id`. Returns `false` when no run is active.
    pub(crate) fn steer_child(
        &self,
        child_session_id: &str,
        input: &str,
    ) -> Result<bool, LoomError> {
        self.steer_child_input("", child_session_id, loom_core::AgentInput::text(input))
    }

    /// Queue a full [`loom_core::AgentInput`] (text and media blocks) as steer
    /// input into a running child agent registered for `child_session_id`.
    /// Authorizes every [`loom_core::MediaSource::Artifact`] handle against
    /// `caller_session_id` before granting it to the child's handle scope.
    pub(crate) fn steer_child_input(
        &self,
        caller_session_id: &str,
        child_session_id: &str,
        input: loom_core::AgentInput,
    ) -> Result<bool, LoomError> {
        let artifact_refs = extract_artifact_refs(&input);
        if !artifact_refs.is_empty() {
            self.authorize_context_refs_for(caller_session_id, &artifact_refs)?;
        }
        let handle = self
            .inner
            .steers
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(child_session_id)
            .cloned();
        match handle {
            Some(handle) => {
                if !artifact_refs.is_empty() {
                    let active_policy = self
                        .inner
                        .contexts
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .child_handle_policies
                        .get(child_session_id)
                        .map(|(_, policy)| policy.clone());
                    if let Some(policy) = active_policy {
                        for handle_ref in artifact_refs {
                            policy.allow_handle(handle_ref);
                        }
                    }
                }
                handle.steer(input);
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

std::thread_local! {
    static ACTIVE_STEER_CALLER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn extract_artifact_refs(input: &loom_core::AgentInput) -> Vec<ContextHandleRef> {
    input
        .content
        .iter()
        .filter_map(|block| match block {
            loom_core::ContentBlock::Media {
                source: loom_core::MediaSource::Artifact(artifact),
                ..
            } => Some(ContextHandleRef::Blob(artifact.id.clone())),
            _ => None,
        })
        .collect()
}

pub(super) fn with_steer_caller<T>(caller_session_id: &str, f: impl FnOnce() -> T) -> T {
    struct Guard(Option<String>);
    impl Drop for Guard {
        fn drop(&mut self) {
            ACTIVE_STEER_CALLER.with(|slot| {
                *slot.borrow_mut() = self.0.take();
            });
        }
    }
    let previous =
        ACTIVE_STEER_CALLER.with(|slot| slot.borrow_mut().replace(caller_session_id.to_string()));
    let _guard = Guard(previous);
    f()
}

pub(super) fn current_steer_caller() -> Option<String> {
    ACTIVE_STEER_CALLER.with(|slot| slot.borrow().clone())
}

/// [`BlobStore`] wrapper for spilling oversized descendant returns into the
/// immediate parent child's workspace while granting ONLY blobs actually
/// persisted via `put` to that parent child's handle scope and session log.
struct ParentGrantingBlobStore {
    inner: Arc<dyn BlobStore>,
    host: Weak<HostInner>,
    parent_session_id: String,
}

#[async_trait]
impl BlobStore for ParentGrantingBlobStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let stored = self.inner.put(bytes).await?;
        if let Some(inner) = self.host.upgrade() {
            host_from_inner(inner)
                .grant_blob_to_parent_session(&self.parent_session_id, &stored.id);
        }
        Ok(stored)
    }

    async fn len(&self, artifact: &ArtifactRef) -> Result<u64, LoomError> {
        self.inner.len(artifact).await
    }

    async fn read(
        &self,
        artifact: &ArtifactRef,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<u8>, LoomError> {
        self.inner.read(artifact, offset, limit).await
    }

    async fn erase(&self, id: &str) -> Result<bool, LoomError> {
        self.inner.erase(id).await
    }
}

#[cfg(test)]
mod steer_and_parity_tests;
#[cfg(test)]
mod tests;
