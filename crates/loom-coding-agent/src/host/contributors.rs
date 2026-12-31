//! Composable session and execution-backend contributors for coding-agent hosts.
//!
//! Mirrors the harness-level contracts in `loom-runtime` and `loom-embed` so
//! external capabilities (remote executors, sandboxes, audit/policy packs,
//! telemetry decorators) attach consistently across root sessions, app-server
//! sessions, TUI/REPL/headless CLI modes, and child subagent runs.

use std::path::Path;
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_core::{CancellationToken, ErrorKind, LoomError};
pub use loom_runtime::session::ShutdownHook;
pub use loom_runtime::{
    ApprovalRecorderWrapper, AsyncShutdownHook, DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT,
    HostUiDescriptorsProvider, PermissionOverlay, PermissionOverlayChain, SessionAttachContext,
    SessionContribution, SessionContributor, apply_approval_recorder_wrappers,
    attach_session_contributors_with_timeout, cleanup_contributions_reverse,
};
use loom_tasks::{RunningTask, TaskBackend, TaskOutputSink, TaskSpec};
use loom_tools::BaseToolsConfig;

/// Per-session context passed to [`ExecutionContributor::attach`].
pub type ExecutionAttachContext<'a> = SessionAttachContext<'a>;

/// Mutable execution-backend configuration passed to
/// [`ExecutionContributor::attach`] so multiple contributors can replace or
/// wrap backends in registration order.
#[derive(Clone, Default)]
pub struct ExecutionBackends {
    pub tools: BaseToolsConfig,
    pub task_backend: Option<Arc<dyn TaskBackend>>,
}

impl ExecutionBackends {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_tools_config(mut self, tools: BaseToolsConfig) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_task_backend(mut self, backend: Arc<dyn TaskBackend>) -> Self {
        self.task_backend = Some(backend);
        self
    }
}

/// Async capability that decorates execution backends (`BaseToolsConfig` and
/// `TaskBackend`) and optionally returns composable runtime hooks and shutdown
/// callbacks.
#[async_trait]
pub trait ExecutionContributor: Send + Sync {
    async fn attach(
        &self,
        ctx: &ExecutionAttachContext<'_>,
        backends: &mut ExecutionBackends,
    ) -> Result<SessionContribution, LoomError>;
}

/// Ordered contributor entry preserving exact registration order across
/// session and execution contributors.
#[derive(Clone)]
pub enum HostContributor {
    Session(Arc<dyn SessionContributor>),
    Execution(Arc<dyn ExecutionContributor>),
}

/// Shared slot letting `TaskRegistry` delegate to a `TaskBackend` finalized
/// after async [`ExecutionContributor::attach`] completes.
pub(crate) struct LateBoundTaskBackend {
    inner: RwLock<Option<Arc<dyn TaskBackend>>>,
}

impl LateBoundTaskBackend {
    pub(crate) fn new(initial: Option<Arc<dyn TaskBackend>>) -> Self {
        Self {
            inner: RwLock::new(initial),
        }
    }

    pub(crate) fn set(&self, backend: Option<Arc<dyn TaskBackend>>) {
        *self.inner.write().unwrap_or_else(|e| e.into_inner()) = backend;
    }
}

impl TaskBackend for LateBoundTaskBackend {
    fn spawn(
        &self,
        spec: TaskSpec,
        cancel: CancellationToken,
        output: TaskOutputSink,
    ) -> BoxFuture<'static, Result<Box<dyn RunningTask>, LoomError>> {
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

/// Adapts an [`ExecutionContributor`] to [`SessionContributor`], cloning
/// `backends` before invoking `attach` so partial mutations from a failing
/// contributor are never committed.
pub(crate) struct ExecutionContributorAdapter {
    inner: Arc<dyn ExecutionContributor>,
    backends: Arc<Mutex<ExecutionBackends>>,
    task_slot: Option<Arc<LateBoundTaskBackend>>,
}

impl ExecutionContributorAdapter {
    pub(crate) fn new(
        inner: Arc<dyn ExecutionContributor>,
        backends: Arc<Mutex<ExecutionBackends>>,
        task_slot: Option<Arc<LateBoundTaskBackend>>,
    ) -> Self {
        Self {
            inner,
            backends,
            task_slot,
        }
    }
}

#[async_trait]
impl SessionContributor for ExecutionContributorAdapter {
    async fn attach(
        &self,
        ctx: &SessionAttachContext<'_>,
    ) -> Result<SessionContribution, LoomError> {
        let mut working = self
            .backends
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let contribution = self.inner.attach(ctx, &mut working).await?;
        let next_task = working.task_backend.clone();
        *self.backends.lock().unwrap_or_else(|e| e.into_inner()) = working;
        if let Some(slot) = &self.task_slot {
            slot.set(next_task);
        }
        Ok(contribution)
    }
}

/// Attaches a host's ordered contributors for a child/subagent session,
/// discarding partial backend mutations and rolling back already-attached
/// contributions in reverse order on any error.
pub(crate) async fn attach_child_contributors(
    contributors: &[HostContributor],
    ctx: &SessionAttachContext<'_>,
    initial_backends: ExecutionBackends,
    per_hook_timeout: Duration,
) -> Result<(ExecutionBackends, Vec<SessionContribution>), LoomError> {
    let mut backends = initial_backends;
    let mut attached: Vec<SessionContribution> = Vec::with_capacity(contributors.len());
    for entry in contributors {
        let result = match entry {
            HostContributor::Session(contributor) => contributor.attach(ctx).await,
            HostContributor::Execution(contributor) => {
                let mut working = backends.clone();
                let res = contributor.attach(ctx, &mut working).await;
                if res.is_ok() {
                    backends = working;
                }
                res
            }
        };
        match result {
            Ok(contribution) => attached.push(contribution),
            Err(error) => {
                cleanup_contributions_reverse(&attached, per_hook_timeout).await;
                return Err(error);
            }
        }
    }
    Ok((backends, attached))
}

/// Helper building a single base tool bound to `workspace` and `config`.
pub(crate) fn workspace_tool_from_config(
    name: &str,
    workspace: &Path,
    config: &BaseToolsConfig,
) -> Option<Arc<dyn loom_core::Tool>> {
    if !matches!(name, "read" | "write" | "edit" | "bash" | "glob" | "grep") {
        return None;
    }
    loom_tools::base_tools(workspace.to_path_buf(), config.clone())
        .into_iter()
        .find(|tool| tool.name() == name)
}

/// Applies an ordered [`PermissionOverlay`] chain over a child session's
/// [`loom_core::PermissionPolicy`].
pub(crate) struct ChildOverlayPolicy {
    base: Arc<dyn loom_core::PermissionPolicy>,
    overlay: Arc<dyn PermissionOverlay>,
}

impl ChildOverlayPolicy {
    pub(crate) fn new(
        base: Arc<dyn loom_core::PermissionPolicy>,
        overlay: Arc<dyn PermissionOverlay>,
    ) -> Self {
        Self { base, overlay }
    }
}

impl loom_core::PermissionPolicy for ChildOverlayPolicy {
    fn evaluate(&self, request: &loom_core::PermissionRequest) -> loom_core::PermissionDecision {
        let base_decision = self.base.evaluate(request);
        if base_decision.is_denied() {
            return base_decision;
        }
        self.overlay.overlay(request, base_decision, false)
    }
}

impl super::CodingHostOptions {
    pub fn with_session_contributor(mut self, contributor: Arc<dyn SessionContributor>) -> Self {
        self.session.session_contributors.push(contributor);
        self
    }

    pub fn with_execution_contributor(
        mut self,
        contributor: Arc<dyn ExecutionContributor>,
    ) -> Self {
        self.session.execution_contributors.push(contributor);
        self
    }

    pub fn with_permission_overlay(mut self, overlay: Arc<dyn PermissionOverlay>) -> Self {
        self.session.permission_overlays.push(overlay);
        self
    }

    pub fn with_approval_recorder_wrapper(mut self, wrapper: ApprovalRecorderWrapper) -> Self {
        self.session.approval_recorder_wrappers.push(wrapper);
        self
    }

    pub fn with_extra_commands(
        mut self,
        specs: impl IntoIterator<Item = loom_runtime::CommandSpec>,
    ) -> Self {
        self.session.extra_commands.extend(specs);
        self
    }

    pub fn with_extra_ui_descriptors(mut self, provider: HostUiDescriptorsProvider) -> Self {
        self.session.extra_ui_descriptors.push(provider);
        self
    }

    pub fn with_shutdown_hook(mut self, hook: Arc<dyn ShutdownHook>) -> Self {
        self.session.shutdown_hooks.push(hook);
        self
    }

    pub fn with_async_shutdown_hook(mut self, hook: Arc<dyn AsyncShutdownHook>) -> Self {
        self.session.async_shutdown_hooks.push(hook);
        self
    }

    pub fn with_subagent_contributors_inherited(mut self, inherit: bool) -> Self {
        self.session.inherit_subagent_contributors = Some(inherit);
        self
    }
}

impl super::PreparedCodingHost {
    /// Construct the runtime session asynchronously (attaching all session and
    /// execution contributors before returning) and bind the coding host state.
    pub async fn start_async(self) -> Result<super::CodingHostSession, LoomError> {
        let super::PreparedCodingHost {
            paths,
            runtime_config,
            resolved,
            provider,
            options,
            hooks,
            state,
            session_id,
            resume,
        } = self;
        if resume {
            let session = Box::pin(loom_runtime::RuntimeSession::resume_async(
                paths,
                runtime_config,
                resolved,
                session_id,
                provider,
                options,
                hooks,
            ))
            .await?;
            if let Err(error) = state.bind_runtime_session(&session) {
                session.shutdown_async().await;
                return Err(error);
            }
            return Ok(super::start_host_session(session, state));
        }
        match Box::pin(loom_runtime::RuntimeSession::new_async(
            paths,
            runtime_config,
            resolved,
            provider,
            options,
            hooks,
        ))
        .await
        {
            Ok(session) => {
                if let Err(error) = state.bind_runtime_session(&session) {
                    session.shutdown_async().await;
                    let _ = state.store().delete(&session_id);
                    return Err(error);
                }
                Ok(super::start_host_session(session, state))
            }
            Err(error) => {
                let _ = state.store().delete(&session_id);
                Err(error)
            }
        }
    }
}

impl super::CodingHostSession {
    pub async fn new_async_with_options(
        workspace: impl Into<std::path::PathBuf>,
        config: crate::config::Config,
        provider: Arc<dyn loom_core::ModelProvider>,
        options: impl Into<super::CodingHostOptions>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let options = options.into();
        let env_store = crate::session::services::options_api_key_store(&options.session);
        let catalog = crate::session::services::catalog_for_options(&config, &options.session);
        let resolved =
            crate::session::resolve_explicit_model_with_env(&config, &catalog, &|key| {
                env_store.get(key)
            })?;
        let parts = super::prepare_coding_host(super::PrepareCodingHostParams {
            workspace,
            config,
            catalog,
            resolved,
            provider: Some(provider),
            options,
            resume: None,
        })?;
        parts.start_async().await
    }

    pub async fn new_async_with_provider_and_resolved_and_options(
        workspace: impl Into<std::path::PathBuf>,
        config: crate::config::Config,
        resolved: crate::config::ResolvedModel,
        provider: Arc<dyn loom_core::ModelProvider>,
        options: impl Into<super::CodingHostOptions>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let options = options.into();
        let catalog = crate::session::services::catalog_for_options(&config, &options.session);
        let parts = super::prepare_coding_host(super::PrepareCodingHostParams {
            workspace,
            config,
            catalog,
            resolved,
            provider: Some(provider),
            options,
            resume: None,
        })?;
        parts.start_async().await
    }

    pub async fn new_async_with_config_and_resolved_and_options(
        workspace: impl Into<std::path::PathBuf>,
        config: crate::config::Config,
        resolved: crate::config::ResolvedModel,
        options: impl Into<super::CodingHostOptions>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let options = options.into();
        let catalog = crate::session::services::catalog_for_options(&config, &options.session);
        let parts = super::prepare_coding_host(super::PrepareCodingHostParams {
            workspace,
            config,
            catalog,
            resolved,
            provider: None,
            options,
            resume: None,
        })?;
        parts.start_async().await
    }

    pub async fn resume_async_with_resolved_and_options(
        workspace: impl Into<std::path::PathBuf>,
        config: crate::config::Config,
        resume: super::ResumeSpec,
        resolved: crate::config::ResolvedModel,
        provider: Option<Arc<dyn loom_core::ModelProvider>>,
        options: impl Into<super::CodingHostOptions>,
    ) -> Result<Self, LoomError> {
        let workspace = workspace.into();
        let options = options.into();
        let catalog = crate::session::services::catalog_for_options(&config, &options.session);
        let parts = super::prepare_coding_host(super::PrepareCodingHostParams {
            workspace,
            config,
            catalog,
            resolved,
            provider,
            options,
            resume: Some(resume),
        })?;
        parts.start_async().await
    }

    /// Runs async and sync shutdown hooks in reverse registration order under
    /// the configured per-hook timeout. Idempotent and safe to combine with
    /// `Drop`.
    pub async fn shutdown_async(&self) {
        self.session().shutdown_async().await;
    }
}

/// Ensures sync entry points fail closed when async contributors are attached.
pub(crate) fn ensure_no_async_contributors(
    options: &crate::session::SessionOptions,
) -> Result<(), LoomError> {
    if options.has_async_contributors() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "session has async contributor(s); use async constructor or app_server_components_with_contributors",
        ));
    }
    Ok(())
}

/// Async cleanup guard running child contributor shutdown hooks in reverse
/// order if the child run returns early or completes.
pub(crate) async fn cleanup_child_contributions(
    contributions: &[SessionContribution],
    per_hook_timeout: Duration,
) {
    cleanup_contributions_reverse(contributions, per_hook_timeout).await;
}

/// Wire ordered contributors into `hooks` using `execution_backends` and
/// optional `task_slot`.
pub(crate) fn wire_contributors_into_hooks(
    contributors: &[HostContributor],
    execution_backends: &Arc<Mutex<ExecutionBackends>>,
    task_slot: Option<&Arc<LateBoundTaskBackend>>,
    hooks: &mut loom_runtime::RuntimeHooks,
) {
    for entry in contributors {
        match entry {
            HostContributor::Session(contributor) => {
                hooks
                    .lifecycle
                    .session_contributors
                    .push(Arc::clone(contributor));
            }
            HostContributor::Execution(contributor) => {
                hooks.lifecycle.session_contributors.push(Arc::new(
                    ExecutionContributorAdapter::new(
                        Arc::clone(contributor),
                        Arc::clone(execution_backends),
                        task_slot.cloned(),
                    ),
                ));
            }
        }
    }
}
