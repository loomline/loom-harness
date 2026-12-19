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

use crate::config::{Config, ResolvedModel, build_catalog, build_subagent_registry};
use crate::context_files::ContextPromptHook;
use crate::extension_runtime::{ExtensionRuntime, NestedAgentSlot};
use crate::permission::CodingPermissionSnapshot;
use crate::session_build::SteerHandle;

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
    #[cfg(feature = "scripting")]
    pub extension_hooks: HookRegistry,
    /// Loaded scripting extensions, if any, for deriving scoped child tools,
    /// hooks, and middlewares.
    #[cfg(feature = "scripting")]
    pub extension_set: Option<Arc<loom_script::ExtensionSet>>,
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
        #[cfg(feature = "scripting")]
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
    let catalog = build_catalog(&context.config);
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
        let extension_source_fingerprint = Some(
            crate::session_build::extension_source_fingerprint(&context.workspace, &context.config),
        );
        let runtime = match &context.budget {
            Some(budget) => SubagentRuntime::with_spawner_and_budget(
                limits,
                Arc::new(TokioSpawner),
                budget.clone(),
            ),
            None => SubagentRuntime::with_spawner(limits, Arc::new(TokioSpawner)),
        };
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
    #[cfg(feature = "scripting")]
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
mod tests {
    use super::*;
    use std::path::Path;
    use std::process::Command;

    use loom_core::{CancellationToken, Message, ModelEvent, PermissionMode};
    use loom_resources::ResourceSet;
    use loom_session::{EntryKind, FileSessionStore};
    use loom_subagent::{
        ChildFinalizeContext, ChildRunEndKind, ChildRunResult, ChildRunSpec, ChildSessionMode,
        ChildSessionSpec, SubagentDefinition,
    };
    use loom_testing::ScriptedProvider;
    use serde_json::json;

    use crate::config::{Config, ModelOverride};
    use crate::permission::PlanModeState;
    use crate::session_build::sessions_dir;

    fn test_config() -> Config {
        let mut config = Config {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            ..Config::default()
        };
        config.models.insert(
            "test-model".to_string(),
            ModelOverride {
                provider: Some("openai".to_string()),
                context_window: None,
                max_output_tokens: None,
            },
        );
        config
    }

    fn host_for(
        workspace: &Path,
        provider: Arc<dyn ModelProvider>,
    ) -> (SubagentHost, String, Arc<dyn SessionStore>) {
        let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(sessions_dir(workspace)));
        let root = store.create().unwrap();
        let context = SubagentContext {
            workspace: workspace.to_path_buf(),
            store: store.clone(),
            provider,
            provider_name: "openai".to_string(),
            model: "test-model".to_string(),
            params: ModelParams::default(),
            model_info: None,
            config: test_config(),
            session_id: root.id.clone(),
            permission_snapshot: CodingPermissionSnapshot::new(
                PermissionMode::new("bypass"),
                Vec::new(),
                PlanModeState::new(workspace, &root.id),
            ),
            resources: Arc::new(ResourceSet::default()),
            toolkit: Toolkit::new(Vec::new(), Vec::new()),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            context_hook: None,
            provider_resolver: None,
            notifications: None,
            budget: None,
            extension_definitions: Vec::new(),
            builtin_tool_names: Default::default(),
            #[cfg(feature = "scripting")]
            extension_hooks: loom_core::HookRegistry::new(),
            #[cfg(feature = "scripting")]
            extension_set: None,
        };
        let host = SubagentHost::new(context).unwrap();
        (host, root.id, store)
    }

    fn derived_len(host: &SubagentHost) -> usize {
        host.inner
            .contexts
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .derived
            .len()
    }

    fn custom_entry(data: serde_json::Value) -> EntryKind {
        EntryKind::Custom {
            namespace: Some("subagent".to_string()),
            data,
        }
    }

    #[test]
    fn context_registry_guard_and_root_session_change_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let (host, root_id, _store) = host_for(&workspace, provider);
        assert_eq!(derived_len(&host), 0);

        let root = host.context().unwrap();
        let mut child = root.clone();
        child.session_id = "child-x".to_string();
        let guard = host.register_child_context("child-x", child);
        assert_eq!(derived_len(&host), 1);
        assert_eq!(host.context_for("child-x").unwrap().session_id, "child-x");
        drop(guard);
        assert_eq!(derived_len(&host), 0);

        assert_eq!(host.context_for(&root_id).unwrap().session_id, root_id);
        let mut child = root.clone();
        child.session_id = "child-y".to_string();
        let guard = host.register_child_context("child-y", child);
        assert_eq!(derived_len(&host), 1);
        let mut new_root = root.clone();
        new_root.session_id = "new-root".to_string();
        host.update_context(new_root).unwrap();
        assert_eq!(derived_len(&host), 0);
        assert_eq!(host.snapshot().unwrap().session_id, "new-root");
        drop(guard);
        assert_eq!(host.snapshot().unwrap().session_id, "new-root");
    }

    #[test]
    fn context_for_reports_missing_metadata_definition_and_cycle_errors() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let (host, root_id, store) = host_for(&workspace, provider);

        let orphan = store.create().unwrap();
        let error = host.context_for(&orphan.id).err().expect("orphan error");
        assert!(
            error.message.contains("has no subagent metadata"),
            "{error}"
        );

        let child = store.create().unwrap();
        store
            .append(
                &child.id,
                custom_entry(json!({
                    "record": "child_metadata",
                    "parent_session_id": root_id,
                    "depth": 1,
                    "worktree": false,
                })),
            )
            .unwrap();
        let error = host.context_for(&child.id).err().expect("definition error");
        assert!(
            error.message.contains("missing pinned definition"),
            "{error}"
        );

        let a = store.create().unwrap();
        let b = store.create().unwrap();
        store
            .append(
                &a.id,
                custom_entry(json!({
                    "parent_session_id": b.id,
                    "depth": 1,
                    "worktree": false,
                })),
            )
            .unwrap();
        store
            .append(
                &b.id,
                custom_entry(json!({
                    "parent_session_id": a.id,
                    "depth": 1,
                    "worktree": false,
                })),
            )
            .unwrap();
        let error = host.context_for(&a.id).err().expect("cycle error");
        assert!(error.message.contains("cycle"), "{error}");
    }

    fn run_spec(child_session_id: &str, definition: &SubagentDefinition) -> ChildRunSpec {
        ChildRunSpec {
            child_session_id: child_session_id.to_string(),
            definition: definition.clone(),
            depth: 1,
            prompt: "task".to_string(),
            max_turns: 3,
            timeout_ms: None,
        }
    }

    #[tokio::test]
    async fn failed_spawn_and_child_run_exits_leave_no_derived_context() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        // Worktree creation fails in a non-git workspace before any run starts.
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let (host, root_id, store) = host_for(&workspace, provider);
        let definition = host.resolve_definition("default").unwrap();
        let spawn_spec = ChildSessionSpec::new(root_id, ChildSessionMode::Fresh)
            .with_definition(definition.clone())
            .with_depth(1);
        let error = host
            .spawn_child_with_worktree(spawn_spec, true)
            .await
            .unwrap_err();
        assert!(error.message.contains("failed"), "{error}");
        assert_eq!(derived_len(&host), 0);
        assert_eq!(store.list().unwrap().len(), 1);

        for events in [
            vec![vec![ModelEvent::Message(Message::assistant_text(
                "child ok",
            ))]],
            vec![vec![ModelEvent::Error(LoomError::new(
                ErrorKind::InvalidRequest,
                "provider exploded",
            ))]],
        ] {
            let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(events));
            let (host, root_id, _store) = host_for(&workspace, provider);
            let definition = host.resolve_definition("default").unwrap();
            let handle = host
                .spawn_child_with_worktree(
                    ChildSessionSpec::new(root_id, ChildSessionMode::Fresh)
                        .with_definition(definition.clone())
                        .with_depth(1),
                    false,
                )
                .await
                .unwrap();
            let spec = run_spec(&handle.child_session_id, &definition);
            let _ = host
                .run_child_with_worktree(&spec, false, CancellationToken::new(), None)
                .await;
            assert_eq!(
                derived_len(&host),
                0,
                "success or error exit must unregister child context"
            );
        }

        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let (host, root_id, _store) = host_for(&workspace, provider);
        let definition = host.resolve_definition("default").unwrap();
        let handle = host
            .spawn_child_with_worktree(
                ChildSessionSpec::new(root_id, ChildSessionMode::Fresh)
                    .with_definition(definition.clone())
                    .with_depth(1),
                false,
            )
            .await
            .unwrap();
        let spec = run_spec(&handle.child_session_id, &definition);
        let cancel = CancellationToken::new();
        cancel.cancel();
        let _ = host
            .run_child_with_worktree(&spec, false, cancel, None)
            .await;
        assert_eq!(
            derived_len(&host),
            0,
            "cancelled exit must unregister child context"
        );
    }

    fn git_command(workspace: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .arg("-C")
            .arg(workspace)
            .args(args)
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    fn git_repo_workspace() -> (tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("repo");
        std::fs::create_dir_all(&workspace).unwrap();
        git_command(&workspace, &["init", "-q"]);
        git_command(&workspace, &["config", "user.email", "test@example.com"]);
        git_command(&workspace, &["config", "user.name", "Test User"]);
        std::fs::write(workspace.join("README.txt"), "seed").unwrap();
        git_command(&workspace, &["add", "README.txt"]);
        git_command(&workspace, &["commit", "-q", "-m", "init"]);
        (dir, workspace)
    }

    #[tokio::test]
    async fn background_launcher_abort_removes_worktree_and_child_session() {
        let (_dir, workspace) = git_repo_workspace();
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let (host, root_id, store) = host_for(&workspace, provider);
        let definition = host.resolve_definition("default").unwrap();
        let spec = ChildSessionSpec::new(root_id.clone(), ChildSessionMode::Fresh)
            .with_definition(definition)
            .with_depth(1);
        let launcher = host.background_launcher(true);
        let handle = launcher.spawn_child(spec).await.unwrap();
        let child_id = handle.child_session_id;
        let worktree = workspace.join(".loom").join("worktrees").join(&child_id);
        assert!(worktree.is_dir(), "{}", worktree.display());
        assert!(git_command(&workspace, &["worktree", "list", "--porcelain"]).contains(&child_id));
        assert!(store.load(&child_id).is_ok());

        launcher.abort_child(&child_id).await.unwrap();
        assert!(!worktree.exists(), "{}", worktree.display());
        assert!(!git_command(&workspace, &["worktree", "list", "--porcelain"]).contains(&child_id));
        assert!(store.load(&child_id).is_err());
        assert_eq!(store.list().unwrap().len(), 1);
        assert!(
            store.load(&root_id).unwrap().entries.is_empty(),
            "aborted background spawn must not leave a parent-child link"
        );

        // Aborting an already-cleaned child is a no-op.
        launcher.abort_child(&child_id).await.unwrap();
    }

    #[tokio::test]
    async fn background_launcher_abort_nested_worktree_uses_parent_workspace() {
        let (_dir, workspace) = git_repo_workspace();
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let (host, root_id, store) = host_for(&workspace, provider);
        let mut root_context = host.context().unwrap();
        root_context.toolkit = Toolkit::new(
            vec![Arc::new(crate::tools::ReadTool::new(workspace.clone()))
                as Arc<dyn loom_core::Tool>],
            Vec::new(),
        );
        host.update_context(root_context).unwrap();
        let definition = host.resolve_definition("default").unwrap();
        let launcher = host.background_launcher(true);
        let parent_handle = launcher
            .spawn_child(
                ChildSessionSpec::new(root_id.clone(), ChildSessionMode::Fresh)
                    .with_definition(definition.clone())
                    .with_depth(1),
            )
            .await
            .unwrap();
        let parent_id = parent_handle.child_session_id;
        let parent_worktree = workspace.join(".loom").join("worktrees").join(&parent_id);
        assert!(parent_worktree.is_dir(), "{}", parent_worktree.display());

        let grandchild_handle = launcher
            .spawn_child(
                ChildSessionSpec::new(parent_id.clone(), ChildSessionMode::Fresh)
                    .with_definition(definition)
                    .with_depth(2),
            )
            .await
            .unwrap();
        let grandchild_id = grandchild_handle.child_session_id;
        let grandchild_worktree = parent_worktree
            .join(".loom")
            .join("worktrees")
            .join(&grandchild_id);
        assert!(
            grandchild_worktree.is_dir(),
            "{}",
            grandchild_worktree.display()
        );
        assert!(
            !workspace
                .join(".loom")
                .join("worktrees")
                .join(&grandchild_id)
                .exists(),
            "nested child worktree must live under the parent worktree"
        );

        launcher.abort_child(&grandchild_id).await.unwrap();
        assert!(
            !grandchild_worktree.exists(),
            "nested worktree must be removed using the parent workspace"
        );
        assert!(parent_worktree.is_dir(), "parent worktree must remain");
        assert!(store.load(&grandchild_id).is_err());
        let parent_entries: Vec<_> = store
            .load(&parent_id)
            .unwrap()
            .entries
            .into_iter()
            .map(|entry| entry.kind)
            .collect();
        assert_eq!(parent_entries.len(), 1, "{parent_entries:?}");
        assert!(store.load(&root_id).unwrap().entries.is_empty());
    }

    fn set_subagent_config(host: &SubagentHost, toml_text: &str) {
        let parsed: Config = toml::from_str(toml_text).unwrap();
        let mut context = host.context().unwrap();
        context.config.subagent = parsed.subagent;
        host.update_context(context).unwrap();
    }

    async fn spawn_worktree_child(
        host: &SubagentHost,
        root_id: &str,
        definition: &SubagentDefinition,
    ) -> (String, std::path::PathBuf) {
        let handle = host
            .spawn_child_with_worktree(
                ChildSessionSpec::new(root_id.to_string(), ChildSessionMode::Fresh)
                    .with_definition(definition.clone())
                    .with_depth(1),
                true,
            )
            .await
            .unwrap();
        let child_id = handle.child_session_id;
        let workspace = host.context().unwrap().workspace;
        let worktree = workspace.join(".loom").join("worktrees").join(&child_id);
        std::fs::write(worktree.join("new.txt"), "changed").unwrap();
        (child_id, worktree)
    }

    #[tokio::test]
    async fn host_finalizer_reports_diff_cleans_up_and_deletes_failed_or_timed_out_children() {
        let (_dir, workspace) = git_repo_workspace();
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let (host, root_id, store) = host_for(&workspace, provider);
        set_subagent_config(
            &host,
            "[subagent]\nworktree_cleanup = \"clean\"\nchild_session_cleanup = \"delete_on_failure\"\n",
        );
        let definition = host.resolve_definition("default").unwrap();
        let runner = host.background_runner(true);

        for (kind, deleted) in [
            (ChildRunEndKind::Failed, true),
            (ChildRunEndKind::TimedOut, true),
            (ChildRunEndKind::Completed, false),
            (ChildRunEndKind::Cancelled, false),
            (ChildRunEndKind::Abandoned, false),
        ] {
            let (child_id, worktree) = spawn_worktree_child(&host, &root_id, &definition).await;
            let result = ChildRunResult::default();
            let summary = runner.finalize_child(ChildFinalizeContext {
                child_session_id: &child_id,
                definition: &definition,
                depth: 1,
                kind,
                result: (kind == ChildRunEndKind::Completed).then_some(&result),
            });
            let summary = summary.expect("worktree diff summary");
            assert!(summary.contains("worktree:"), "{kind:?}: {summary}");
            assert!(summary.contains("new.txt"), "{kind:?}: {summary}");
            assert!(!worktree.exists(), "{kind:?}: worktree not cleaned");
            assert_eq!(
                store.load(&child_id).is_err(),
                deleted,
                "{kind:?}: child session deletion mismatch"
            );
        }
    }

    #[tokio::test]
    async fn host_finalizer_second_call_has_no_double_cleanup_warning() {
        let (_dir, workspace) = git_repo_workspace();
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let (host, root_id, store) = host_for(&workspace, provider);
        set_subagent_config(&host, "[subagent]\nworktree_cleanup = \"clean\"\n");
        let definition = host.resolve_definition("default").unwrap();
        let (child_id, worktree) = spawn_worktree_child(&host, &root_id, &definition).await;
        let runner = host.background_runner(true);
        let result = ChildRunResult::default();
        let context = ChildFinalizeContext {
            child_session_id: &child_id,
            definition: &definition,
            depth: 1,
            kind: ChildRunEndKind::Completed,
            result: Some(&result),
        };
        let first = runner.finalize_child(context);
        assert!(first.is_some_and(|summary| summary.contains("new.txt")));
        assert!(!worktree.exists());
        assert!(
            store.load(&child_id).is_ok(),
            "completed child stays inspectable"
        );
        assert_eq!(
            runner.finalize_child(context),
            None,
            "repeated finalization must not emit a cleanup warning"
        );
    }

    struct PendingProvider;

    impl ModelProvider for PendingProvider {
        fn name(&self) -> &str {
            "pending"
        }

        fn stream(&self, _request: loom_core::ModelRequest) -> loom_core::ModelStream {
            Box::pin(futures::stream::pending())
        }
    }

    #[tokio::test]
    async fn dropped_foreground_future_finalizes_as_abandoned_and_cleans_worktree() {
        let (_dir, workspace) = git_repo_workspace();
        let provider: Arc<dyn ModelProvider> = Arc::new(PendingProvider);
        let (host, root_id, store) = host_for(&workspace, provider);
        let mut context = host.context().unwrap();
        context.toolkit = Toolkit::new(
            vec![Arc::new(crate::tools::ReadTool::new(workspace.clone()))
                as Arc<dyn loom_core::Tool>],
            Vec::new(),
        );
        host.update_context(context).unwrap();
        set_subagent_config(
            &host,
            "[subagent]\nworktree_cleanup = \"clean\"\nchild_session_cleanup = \"delete_on_failure\"\n",
        );
        let definition = host.resolve_definition("default").unwrap();
        let runtime = host.runtime();
        let launcher = host.background_launcher(true);
        let runner = host.background_runner(true);
        let spec = ChildSessionSpec::new(root_id.clone(), ChildSessionMode::Fresh)
            .with_definition(definition.clone())
            .with_depth(1);
        let mut fut = Box::pin(runtime.delegate_with_definition(
            launcher.as_ref(),
            runner.as_ref(),
            spec,
            "task",
            &definition,
            1,
            CancellationToken::new(),
            None,
            None,
        ));
        let timed_out = tokio::time::timeout(std::time::Duration::from_millis(50), &mut fut).await;
        assert!(
            timed_out.is_err(),
            "delegation did not stay pending: {timed_out:?}"
        );
        let sessions = store.list().unwrap();
        let child = sessions
            .iter()
            .find(|summary| summary.id != root_id)
            .unwrap_or_else(|| panic!("child session spawned: {sessions:?}"));
        let worktree = workspace.join(".loom").join("worktrees").join(&child.id);
        assert!(worktree.is_dir(), "{}", worktree.display());
        drop(fut);
        assert!(!worktree.exists(), "abandoned future must clean worktree");
        assert!(
            store.load(&child.id).is_ok(),
            "abandoned/cancelled child session must not be deleted"
        );
    }
}
