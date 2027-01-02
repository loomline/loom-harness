//! Execution-backend decorator contributors and async builder entry points.
//!
//! Keeps [`loom_runtime`] free of `loom-tools` while letting embedded hosts
//! stack multiple decorators over [`loom_tools::BaseToolsConfig`] and
//! [`loom_tasks::TaskBackend`] alongside tool-agnostic
//! [`loom_runtime::SessionContributor`] hooks.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError};
use loom_runtime::{
    RuntimeHooks, SessionAttachContext, SessionContribution, SessionContributor, SessionOptions,
};

use crate::builder::EmbeddingBuilder;
use crate::session::EmbeddedSession;

/// Per-session context passed to [`ExecutionContributor::attach`].
pub type ExecutionAttachContext<'a> = SessionAttachContext<'a>;

/// Mutable execution-backend configuration passed to
/// [`ExecutionContributor::attach`] so multiple contributors can replace or
/// wrap backends in registration order.
#[derive(Clone, Default)]
pub struct ExecutionBackends {
    #[cfg(feature = "tools")]
    pub tools: loom_tools::BaseToolsConfig,
    #[cfg(feature = "tasks")]
    pub task_backend: Option<Arc<dyn loom_tasks::TaskBackend>>,
}

impl ExecutionBackends {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg(feature = "tools")]
    pub fn with_tools_config(mut self, tools: loom_tools::BaseToolsConfig) -> Self {
        self.tools = tools;
        self
    }

    #[cfg(feature = "tasks")]
    pub fn with_task_backend(mut self, backend: Arc<dyn loom_tasks::TaskBackend>) -> Self {
        self.task_backend = Some(backend);
        self
    }

    #[cfg(feature = "tools")]
    pub(crate) fn has_any_tool_backend(&self) -> bool {
        self.tools.file_backend.is_some()
            || self.tools.shell_backend.is_some()
            || self.tools.search_backend.is_some()
    }
}

/// Async capability that decorates execution backends (`BaseToolsConfig` and
/// `TaskBackend`) and optionally returns composable runtime hooks and shutdown
/// callbacks.
///
/// Multiple contributors execute in registration order; returning an error
/// fails session creation closed, discards the failing contributor's backend
/// mutations, and rolls back previously attached contributors in reverse order.
#[async_trait]
pub trait ExecutionContributor: Send + Sync {
    async fn attach(
        &self,
        ctx: &ExecutionAttachContext<'_>,
        backends: &mut ExecutionBackends,
    ) -> Result<SessionContribution, LoomError>;
}

/// Ordered entry stored on [`EmbeddingBuilder`] so session and execution
/// contributors attach and roll back in exact registration order.
#[derive(Clone)]
pub(crate) enum BuilderContributor {
    Session(Arc<dyn SessionContributor>),
    Execution(Arc<dyn ExecutionContributor>),
}

#[cfg(feature = "tasks")]
pub(crate) struct LateBoundTaskBackend {
    inner: std::sync::RwLock<Option<Arc<dyn loom_tasks::TaskBackend>>>,
}

#[cfg(feature = "tasks")]
impl LateBoundTaskBackend {
    pub(crate) fn new(initial: Option<Arc<dyn loom_tasks::TaskBackend>>) -> Self {
        Self {
            inner: std::sync::RwLock::new(initial),
        }
    }

    pub(crate) fn set(&self, backend: Option<Arc<dyn loom_tasks::TaskBackend>>) {
        *self.inner.write().unwrap_or_else(|e| e.into_inner()) = backend;
    }
}

#[cfg(feature = "tasks")]
impl loom_tasks::TaskBackend for LateBoundTaskBackend {
    fn spawn(
        &self,
        spec: loom_tasks::TaskSpec,
        cancel: loom_core::CancellationToken,
        output: loom_tasks::TaskOutputSink,
    ) -> futures::future::BoxFuture<'static, Result<Box<dyn loom_tasks::RunningTask>, LoomError>>
    {
        let backend = self.inner.read().unwrap_or_else(|e| e.into_inner()).clone();
        match backend {
            Some(backend) => backend.spawn(spec, cancel, output),
            None => Box::pin(async {
                Err(LoomError::new(
                    ErrorKind::Internal,
                    "no task backend is attached to this session",
                )
                .with_retryable(false))
            }),
        }
    }
}

struct ExecutionContributorAdapter {
    inner: Arc<dyn ExecutionContributor>,
    backends: Arc<Mutex<ExecutionBackends>>,
    #[cfg(feature = "tasks")]
    task_slot: Option<Arc<LateBoundTaskBackend>>,
}

#[async_trait]
impl SessionContributor for ExecutionContributorAdapter {
    async fn attach(
        &self,
        ctx: &SessionAttachContext<'_>,
    ) -> Result<SessionContribution, LoomError> {
        // Clone before invoking attach so partial mutations from a failing
        // contributor are never committed into the shared slot.
        let mut working = self
            .backends
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let contribution = self.inner.attach(ctx, &mut working).await?;
        #[cfg(feature = "tasks")]
        let next_task_backend = working.task_backend.clone();
        *self.backends.lock().unwrap_or_else(|e| e.into_inner()) = working;
        #[cfg(feature = "tasks")]
        if let Some(slot) = &self.task_slot {
            slot.set(next_task_backend);
        }
        Ok(contribution)
    }
}

#[cfg(any(feature = "tools", feature = "tasks"))]
pub(crate) fn apply_sync_execution_overrides(
    #[cfg(feature = "tools")] workspace: &std::path::Path,
    #[cfg(feature = "tools")] tools_config: Option<&loom_tools::BaseToolsConfig>,
    #[cfg(feature = "tasks")] task_backend: Option<&Arc<dyn loom_tasks::TaskBackend>>,
    #[cfg(feature = "tasks")] options: &mut SessionOptions,
    #[cfg(feature = "tools")] hooks: &mut RuntimeHooks,
) {
    #[cfg(feature = "tools")]
    if let Some(config) = tools_config {
        let prev_provider = hooks.tools.base_tools_provider.take();
        let workspace = workspace.to_path_buf();
        let config = config.clone();
        if let Some(provider) = prev_provider {
            hooks.tools.base_tools_provider = Some(Arc::new(move |ctx| {
                let mut tools = provider(ctx);
                tools.extend(loom_tools::base_tools(workspace.clone(), config.clone()));
                tools
            }));
        } else {
            hooks
                .tools
                .base_tools
                .extend(loom_tools::base_tools(workspace, config));
        }
    }
    #[cfg(feature = "tasks")]
    if options.task_registry.is_none()
        && let Some(backend) = task_backend
    {
        options.task_registry = Some(Arc::new(loom_tasks::TaskRegistry::new(Arc::clone(backend))));
    }
}

pub(crate) fn prepare_contributors(
    workspace: &std::path::Path,
    contributors: &[BuilderContributor],
    #[cfg(feature = "tools")] tools_config: Option<&loom_tools::BaseToolsConfig>,
    #[cfg(feature = "tasks")] task_backend: Option<&Arc<dyn loom_tasks::TaskBackend>>,
    #[cfg_attr(not(feature = "tasks"), allow(unused_variables))] options: &mut SessionOptions,
    hooks: &mut RuntimeHooks,
) {
    let has_execution = contributors
        .iter()
        .any(|entry| matches!(entry, BuilderContributor::Execution(_)));
    if !has_execution {
        #[cfg(any(feature = "tools", feature = "tasks"))]
        apply_sync_execution_overrides(
            #[cfg(feature = "tools")]
            workspace,
            #[cfg(feature = "tools")]
            tools_config,
            #[cfg(feature = "tasks")]
            task_backend,
            #[cfg(feature = "tasks")]
            options,
            #[cfg(feature = "tools")]
            hooks,
        );
        #[cfg(not(any(feature = "tools", feature = "tasks")))]
        let _ = (workspace, &options);
        for entry in contributors {
            if let BuilderContributor::Session(contributor) = entry {
                hooks
                    .lifecycle
                    .session_contributors
                    .push(Arc::clone(contributor));
            }
        }
        return;
    }

    let initial = ExecutionBackends {
        #[cfg(feature = "tools")]
        tools: tools_config.cloned().unwrap_or_default(),
        #[cfg(feature = "tasks")]
        task_backend: task_backend.cloned(),
    };
    let shared_backends = Arc::new(Mutex::new(initial));

    #[cfg(feature = "tasks")]
    let task_slot = if options.task_registry.is_none() {
        let slot = Arc::new(LateBoundTaskBackend::new(task_backend.cloned()));
        options.task_registry = Some(Arc::new(loom_tasks::TaskRegistry::new(
            Arc::clone(&slot) as Arc<dyn loom_tasks::TaskBackend>
        )));
        Some(slot)
    } else {
        None
    };

    #[cfg(feature = "tools")]
    {
        let has_tools_config = tools_config.is_some();
        let prev_provider = hooks.tools.base_tools_provider.take();
        let prev_tools = hooks.tools.base_tools.clone();
        let backends_for_tools = Arc::clone(&shared_backends);
        let workspace_for_tools = workspace.to_path_buf();
        hooks.tools.base_tools_provider = Some(Arc::new(move |ctx| {
            let mut tools = match &prev_provider {
                Some(provider) => provider(ctx),
                None => prev_tools.clone(),
            };
            let guard = backends_for_tools.lock().unwrap_or_else(|e| e.into_inner());
            if has_tools_config || guard.has_any_tool_backend() {
                tools.extend(loom_tools::base_tools(
                    workspace_for_tools.clone(),
                    guard.tools.clone(),
                ));
            }
            tools
        }));
    }
    #[cfg(not(feature = "tools"))]
    let _ = workspace;

    for entry in contributors {
        match entry {
            BuilderContributor::Session(contributor) => {
                hooks
                    .lifecycle
                    .session_contributors
                    .push(Arc::clone(contributor));
            }
            BuilderContributor::Execution(contributor) => {
                hooks
                    .lifecycle
                    .session_contributors
                    .push(Arc::new(ExecutionContributorAdapter {
                        inner: Arc::clone(contributor),
                        backends: Arc::clone(&shared_backends),
                        #[cfg(feature = "tasks")]
                        task_slot: task_slot.clone(),
                    }));
            }
        }
    }
}

pub(crate) fn ensure_no_async_contributors(
    contributors: &[BuilderContributor],
    hooks: &RuntimeHooks,
) -> Result<(), LoomError> {
    if !contributors.is_empty() || !hooks.lifecycle.session_contributors.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "builder has async contributor(s); use build_session_async / resume_session_async / session_factory_async",
        ));
    }
    Ok(())
}

impl EmbeddingBuilder {
    /// Appends a tool-agnostic async [`SessionContributor`] attached during
    /// async session construction and app-server session creation.
    pub fn with_session_contributor(mut self, contributor: Arc<dyn SessionContributor>) -> Self {
        self.contributors
            .push(BuilderContributor::Session(contributor));
        self
    }

    /// Appends an async [`ExecutionContributor`] that decorates
    /// `BaseToolsConfig` / `TaskBackend` and may contribute runtime hooks and
    /// shutdown callbacks.
    pub fn with_execution_contributor(
        mut self,
        contributor: Arc<dyn ExecutionContributor>,
    ) -> Self {
        self.contributors
            .push(BuilderContributor::Execution(contributor));
        self
    }

    /// Sets the initial [`loom_tasks::TaskBackend`] wrapped by registered
    /// [`ExecutionContributor`]s when constructing a session's `TaskRegistry`.
    #[cfg(feature = "tasks")]
    pub fn with_task_backend(mut self, backend: Arc<dyn loom_tasks::TaskBackend>) -> Self {
        self.task_backend = Some(backend);
        self
    }

    /// Appends an additive [`loom_runtime::PermissionOverlay`] evaluated after
    /// any host overlay; any denial short-circuits subsequent overlays.
    pub fn with_permission_overlay(
        mut self,
        overlay: Arc<dyn loom_runtime::PermissionOverlay>,
    ) -> Self {
        self.hooks = self.hooks.add_permission_overlay(overlay);
        self
    }

    /// Appends an [`loom_runtime::ApprovalRecorderWrapper`] applied in order
    /// around the base/host `ApprovalRecorder`.
    #[cfg(feature = "app-server")]
    pub fn with_approval_recorder_wrapper(
        mut self,
        wrapper: loom_runtime::ApprovalRecorderWrapper,
    ) -> Self {
        self.hooks = self.hooks.add_approval_recorder_wrapper(wrapper);
        self
    }

    /// Appends slash [`loom_runtime::CommandSpec`] entries without overwriting
    /// existing specs.
    pub fn with_command_specs(
        mut self,
        specs: impl IntoIterator<Item = loom_runtime::CommandSpec>,
    ) -> Self {
        self.hooks = self.hooks.add_command_specs(specs);
        self
    }

    /// Appends an additive [`loom_runtime::HostUiDescriptorsProvider`].
    pub fn with_ui_descriptors_provider(
        mut self,
        provider: loom_runtime::HostUiDescriptorsProvider,
    ) -> Self {
        self.hooks = self.hooks.add_host_ui_descriptors(provider);
        self
    }

    /// Appends an [`loom_runtime::AsyncShutdownHook`] executed in reverse
    /// registration order on async close/shutdown.
    pub fn with_async_shutdown_hook(
        mut self,
        hook: Arc<dyn loom_runtime::AsyncShutdownHook>,
    ) -> Self {
        self.hooks = self.hooks.add_async_shutdown_hook(hook);
        self
    }

    pub(crate) fn apply_async_contributors(
        &self,
        #[cfg_attr(not(feature = "tasks"), allow(unused_variables))] options: &mut SessionOptions,
        hooks: &mut RuntimeHooks,
    ) {
        prepare_contributors(
            &self.workspace,
            &self.contributors,
            #[cfg(feature = "tools")]
            self.tools_config.as_ref(),
            #[cfg(feature = "tasks")]
            self.task_backend.as_ref(),
            options,
            hooks,
        );
    }

    pub(crate) fn apply_sync_overrides(
        &self,
        #[cfg_attr(not(feature = "tasks"), allow(unused_variables))] options: &mut SessionOptions,
        hooks: &mut RuntimeHooks,
    ) {
        #[cfg(any(feature = "tools", feature = "tasks"))]
        apply_sync_execution_overrides(
            #[cfg(feature = "tools")]
            &self.workspace,
            #[cfg(feature = "tools")]
            self.tools_config.as_ref(),
            #[cfg(feature = "tasks")]
            self.task_backend.as_ref(),
            #[cfg(feature = "tasks")]
            options,
            #[cfg(feature = "tools")]
            hooks,
        );
        #[cfg(not(any(feature = "tools", feature = "tasks")))]
        let _ = (options, hooks);
    }

    /// Creates a new session asynchronously, attaching all execution and
    /// session contributors in order and rolling back in reverse order on any
    /// error.
    pub async fn build_session_async(&self) -> Result<EmbeddedSession, LoomError> {
        let crate::builder::ResolvedBuilder {
            paths,
            config,
            resolved,
            mut options,
            mut hooks,
            owned_async_store,
        } = self.resolve_for_builder(None)?;
        self.apply_async_contributors(&mut options, &mut hooks);
        let mut session = loom_runtime::RuntimeSession::new_async(
            paths,
            config,
            resolved,
            self.provider.clone(),
            options,
            hooks,
        )
        .await?;
        self.install_broker(&mut session);
        Ok(EmbeddedSession::new(session).with_owned_async_store(owned_async_store))
    }

    /// Resumes an existing session asynchronously, attaching all execution and
    /// session contributors in order and rolling back in reverse order on any
    /// error.
    pub async fn resume_session_async(
        &self,
        session_id: &str,
    ) -> Result<EmbeddedSession, LoomError> {
        let crate::builder::ResolvedBuilder {
            paths,
            config,
            resolved,
            mut options,
            mut hooks,
            owned_async_store,
        } = self.resolve_for_builder(Some(session_id))?;
        self.apply_async_contributors(&mut options, &mut hooks);
        let mut session = loom_runtime::RuntimeSession::resume_async(
            paths,
            config,
            resolved,
            session_id,
            self.provider.clone(),
            options,
            hooks,
        )
        .await?;
        self.install_broker(&mut session);
        Ok(EmbeddedSession::new(session).with_owned_async_store(owned_async_store))
    }
}
