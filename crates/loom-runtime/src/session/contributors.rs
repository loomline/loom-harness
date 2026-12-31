//! Tool-agnostic async session contributor contract, approval recorder
//! wrappers, bounded async shutdown hooks, and async [`RuntimeSession`]
//! construction/teardown.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError, ModelProvider};
use loom_resources::ResourceLoadRequest;
use loom_session::{DEFAULT_BRANCH_ID, Session};

use crate::catalog::ResolvedModel;
use crate::config::RuntimeConfig;
use crate::paths::SessionPaths;
use crate::permission::PermissionOverlay;
use crate::services::{SessionOptions, SessionServices, UserInputSlot};

use super::commands::CommandSpec;
use super::hooks::{HostUiDescriptorsProvider, RuntimeHooks};
use super::recovery::{ResumeReport, acquire_session_lease, complete_resume_load};
use super::seams::ShutdownHook;
use super::{RuntimeSession, prepare_construction};

/// Default per-hook timeout enforced on [`AsyncShutdownHook::shutdown`].
pub const DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT: Duration = Duration::from_secs(5);

/// Wraps an existing [`loom_app_server::ApprovalRecorder`] without replacing it.
#[cfg(feature = "app-server")]
pub type ApprovalRecorderWrapper = Arc<
    dyn Fn(Arc<dyn loom_app_server::ApprovalRecorder>) -> Arc<dyn loom_app_server::ApprovalRecorder>
        + Send
        + Sync,
>;

/// Applies `wrappers` around `base` in registration order.
#[cfg(feature = "app-server")]
pub fn apply_approval_recorder_wrappers(
    mut base: Arc<dyn loom_app_server::ApprovalRecorder>,
    wrappers: &[ApprovalRecorderWrapper],
) -> Arc<dyn loom_app_server::ApprovalRecorder> {
    for wrapper in wrappers {
        base = wrapper(base);
    }
    base
}

/// Asynchronous cleanup hook invoked in reverse registration order during
/// [`RuntimeSession::shutdown_async`] (and best-effort on `Drop`).
#[async_trait]
pub trait AsyncShutdownHook: Send + Sync {
    async fn shutdown(&self);
}

/// Per-session context supplied to [`SessionContributor::attach`].
pub struct SessionAttachContext<'a> {
    pub workspace: &'a Path,
    pub state_dir: &'a Path,
    pub session_id: &'a str,
    pub parent_session_id: Option<&'a str>,
    pub interactive: bool,
    pub user_input_slot: UserInputSlot,
}

/// Composable runtime hooks returned by [`SessionContributor::attach`].
#[derive(Default)]
pub struct SessionContribution {
    pub permission_overlays: Vec<Arc<dyn PermissionOverlay>>,
    #[cfg(feature = "app-server")]
    pub approval_recorder_wrappers: Vec<ApprovalRecorderWrapper>,
    pub commands: Vec<CommandSpec>,
    pub ui_descriptors: Vec<HostUiDescriptorsProvider>,
    pub shutdown_hooks: Vec<Arc<dyn ShutdownHook>>,
    pub async_shutdown_hooks: Vec<Arc<dyn AsyncShutdownHook>>,
}

impl SessionContribution {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_permission_overlay(mut self, overlay: Arc<dyn PermissionOverlay>) -> Self {
        self.permission_overlays.push(overlay);
        self
    }

    #[cfg(feature = "app-server")]
    pub fn with_approval_recorder_wrapper(mut self, wrapper: ApprovalRecorderWrapper) -> Self {
        self.approval_recorder_wrappers.push(wrapper);
        self
    }

    pub fn with_command(mut self, spec: CommandSpec) -> Self {
        self.commands.push(spec);
        self
    }

    pub fn with_ui_descriptors(mut self, provider: HostUiDescriptorsProvider) -> Self {
        self.ui_descriptors.push(provider);
        self
    }

    pub fn with_shutdown_hook(mut self, hook: Arc<dyn ShutdownHook>) -> Self {
        self.shutdown_hooks.push(hook);
        self
    }

    pub fn with_async_shutdown_hook(mut self, hook: Arc<dyn AsyncShutdownHook>) -> Self {
        self.async_shutdown_hooks.push(hook);
        self
    }
}

/// Tool-agnostic async capability attached to a session before it is returned.
///
/// Returning an error fails session creation closed and rolls back any
/// previously attached contributors in reverse order.
#[async_trait]
pub trait SessionContributor: Send + Sync {
    async fn attach(
        &self,
        ctx: &SessionAttachContext<'_>,
    ) -> Result<SessionContribution, LoomError>;
}

/// Idempotency guard shared across [`RuntimeSession::shutdown_async`],
/// [`RuntimeSession::shutdown`], and `Drop`.
#[derive(Default)]
pub(crate) struct ShutdownGuard {
    session_called: AtomicBool,
    async_hooks_called: AtomicBool,
    sync_hooks_called: AtomicBool,
    async_shutdown_once: tokio::sync::OnceCell<()>,
}

/// Retains only the shutdown hooks from an already-attached contribution so
/// post-attach assembly failures can roll them back without cloning overlays or
/// commands.
struct ContributionCleanup {
    async_shutdown_hooks: Vec<Arc<dyn AsyncShutdownHook>>,
    shutdown_hooks: Vec<Arc<dyn ShutdownHook>>,
}

impl ContributionCleanup {
    fn from_contribution(contribution: &SessionContribution) -> Self {
        Self {
            async_shutdown_hooks: contribution.async_shutdown_hooks.clone(),
            shutdown_hooks: contribution.shutdown_hooks.clone(),
        }
    }
}

/// Runs `hooks` in reverse registration order, bounding each hook by
/// `per_hook_timeout`. Timed-out hooks log a warning and teardown continues.
pub(crate) async fn run_async_shutdown_hooks(
    hooks: &[Arc<dyn AsyncShutdownHook>],
    per_hook_timeout: Duration,
) {
    for (index, hook) in hooks.iter().enumerate().rev() {
        if tokio::time::timeout(per_hook_timeout, hook.shutdown())
            .await
            .is_err()
        {
            tracing::warn!(
                hook_index = index,
                timeout_ms = per_hook_timeout.as_millis() as u64,
                "async shutdown hook timed out; continuing remaining hooks"
            );
        }
    }
}

/// Best-effort synchronous fallback invoked only from `Drop` when callers did
/// not await [`RuntimeSession::shutdown_async`].
pub(crate) fn run_async_shutdown_hooks_best_effort(
    hooks: Vec<Arc<dyn AsyncShutdownHook>>,
    per_hook_timeout: Duration,
) {
    if hooks.is_empty() {
        return;
    }
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread {
                // Run on a dedicated OS thread with its own bounded runtime so
                // synchronous Drop can complete without requiring tokio's
                // `rt-multi-thread` feature in `loom-runtime`.
                let _ = std::thread::spawn(move || {
                    if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build()
                    {
                        rt.block_on(run_async_shutdown_hooks(&hooks, per_hook_timeout));
                    } else {
                        tracing::warn!(
                            "failed to build temporary tokio runtime for async shutdown fallback"
                        );
                    }
                })
                .join();
            } else {
                // Calling block_on on a current-thread runtime panics; spawn
                // teardown as best-effort cleanup.
                handle.spawn(async move {
                    run_async_shutdown_hooks(&hooks, per_hook_timeout).await;
                });
            }
        }
        Err(_) => {
            if let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
            {
                rt.block_on(run_async_shutdown_hooks(&hooks, per_hook_timeout));
            } else {
                tracing::warn!(
                    "failed to build temporary tokio runtime for async shutdown fallback"
                );
            }
        }
    }
}

/// Runs sync shutdown hooks in reverse registration order (last-added runs
/// first, so a host hook placed first runs last).
pub(crate) fn run_sync_shutdown_hooks(hooks: &[Arc<dyn ShutdownHook>]) {
    for hook in hooks.iter().rev() {
        hook.shutdown();
    }
}

async fn cleanup_cleanups_reverse(cleanups: &[ContributionCleanup], per_hook_timeout: Duration) {
    for cleanup in cleanups.iter().rev() {
        run_async_shutdown_hooks(&cleanup.async_shutdown_hooks, per_hook_timeout).await;
        run_sync_shutdown_hooks(&cleanup.shutdown_hooks);
    }
}

/// Runs shutdown hooks for `contributions` in reverse order, using bounded
/// per-hook timeouts for async hooks.
pub async fn cleanup_contributions_reverse(
    contributions: &[SessionContribution],
    per_hook_timeout: Duration,
) {
    for contribution in contributions.iter().rev() {
        run_async_shutdown_hooks(&contribution.async_shutdown_hooks, per_hook_timeout).await;
        run_sync_shutdown_hooks(&contribution.shutdown_hooks);
    }
}

/// Attaches `contributors` sequentially using
/// [`DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT`] for rollback cleanup.
pub async fn attach_session_contributors(
    contributors: &[Arc<dyn SessionContributor>],
    ctx: &SessionAttachContext<'_>,
) -> Result<Vec<SessionContribution>, LoomError> {
    attach_session_contributors_with_timeout(contributors, ctx, DEFAULT_ASYNC_SHUTDOWN_HOOK_TIMEOUT)
        .await
}

/// Attaches `contributors` sequentially. On any error, cleans up already
/// attached contributions in reverse order and returns the error.
pub async fn attach_session_contributors_with_timeout(
    contributors: &[Arc<dyn SessionContributor>],
    ctx: &SessionAttachContext<'_>,
    per_hook_timeout: Duration,
) -> Result<Vec<SessionContribution>, LoomError> {
    let mut attached: Vec<SessionContribution> = Vec::with_capacity(contributors.len());
    for contributor in contributors {
        match contributor.attach(ctx).await {
            Ok(contribution) => attached.push(contribution),
            Err(error) => {
                cleanup_contributions_reverse(&attached, per_hook_timeout).await;
                return Err(error);
            }
        }
    }
    Ok(attached)
}

/// Merges attached [`SessionContribution`] values additively into `hooks`.
/// Existing host hooks and commands are preserved.
pub fn merge_contributions_into_hooks(
    hooks: &mut RuntimeHooks,
    contributions: Vec<SessionContribution>,
) {
    for contribution in contributions {
        hooks
            .permissions
            .overlays
            .extend(contribution.permission_overlays);
        #[cfg(feature = "app-server")]
        hooks
            .lifecycle
            .approval_recorder_wrappers
            .extend(contribution.approval_recorder_wrappers);
        for spec in contribution.commands {
            let exists = hooks
                .ui
                .command_specs
                .keys()
                .any(|key| key.eq_ignore_ascii_case(&spec.descriptor.name));
            if !exists {
                hooks
                    .ui
                    .command_specs
                    .insert(spec.descriptor.name.clone(), spec);
            }
        }
        hooks
            .ui
            .host_ui_descriptors
            .extend(contribution.ui_descriptors);
        hooks
            .lifecycle
            .shutdown_hooks
            .extend(contribution.shutdown_hooks);
        hooks
            .lifecycle
            .async_shutdown_hooks
            .extend(contribution.async_shutdown_hooks);
    }
}

/// Fails closed when a synchronous constructor is invoked with registered
/// async [`SessionContributor`]s.
pub(crate) fn ensure_no_session_contributors(hooks: &RuntimeHooks) -> Result<(), LoomError> {
    if !hooks.lifecycle.session_contributors.is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "session has async SessionContributor(s); use RuntimeSession::new_async / resume_async",
        ));
    }
    Ok(())
}

fn ensure_shared_user_input_slot(options: &mut SessionOptions) -> UserInputSlot {
    match &options.user_input_slot {
        Some(slot) => slot.clone(),
        None => {
            let slot = UserInputSlot::empty();
            options.user_input_slot = Some(slot.clone());
            slot
        }
    }
}

struct OpenExistingParams<'a> {
    paths: SessionPaths,
    config: RuntimeConfig,
    resolved_model: ResolvedModel,
    session_id: String,
    parent_session_id: Option<&'a str>,
    provider: Option<Arc<dyn ModelProvider>>,
    options: SessionOptions,
    hooks: RuntimeHooks,
    takeover: bool,
}

struct NewSessionParams<'a> {
    paths: SessionPaths,
    config: RuntimeConfig,
    resolved_model: ResolvedModel,
    parent_session_id: Option<&'a str>,
    provider: Option<Arc<dyn ModelProvider>>,
    options: SessionOptions,
    hooks: RuntimeHooks,
}

impl RuntimeSession {
    /// Creates a new session asynchronously, attaching all registered
    /// [`SessionContributor`]s before returning and rolling back on error.
    pub async fn new_async(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        provider: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> Result<Self, LoomError> {
        Self::new_async_inner(NewSessionParams {
            paths,
            config,
            resolved_model,
            parent_session_id: None,
            provider,
            options,
            hooks,
        })
        .await
    }

    /// Creates a new child/subagent session asynchronously, forwarding
    /// `parent_session_id` to every attached [`SessionContributor`].
    pub async fn new_child_async(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        parent_session_id: impl Into<String>,
        provider: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> Result<Self, LoomError> {
        let parent_id = parent_session_id.into();
        Self::new_async_inner(NewSessionParams {
            paths,
            config,
            resolved_model,
            parent_session_id: Some(parent_id.as_str()),
            provider,
            options,
            hooks,
        })
        .await
    }

    async fn new_async_inner(params: NewSessionParams<'_>) -> Result<Self, LoomError> {
        let NewSessionParams {
            paths,
            config,
            resolved_model,
            parent_session_id,
            provider,
            mut options,
            mut hooks,
        } = params;
        let user_input_slot = ensure_shared_user_input_slot(&mut options);
        let services = SessionServices::new(paths, options);
        let (config, resolved, permission_mode, permission_rules, catalog) =
            prepare_construction(&config, resolved_model, &services, &hooks)?;
        let resource_request = ResourceLoadRequest::new(services.layout(), config.trust_project)
            .with_filters(&hooks.prompt.resource_filters)
            .with_load_skills(hooks.prompt.skills_config.enabled);
        let resources = Arc::new(services.load_base_resources_request(&resource_request)?);
        let raw_store = services.session_store();
        let session = raw_store.create()?;
        let session_id = session.id;
        let branch_id = if session.branch_id.is_empty() {
            DEFAULT_BRANCH_ID.to_string()
        } else {
            session.branch_id
        };
        let lease = match acquire_session_lease(
            raw_store.as_ref(),
            &session_id,
            services.acquire_writer_lease(),
            false,
        ) {
            Ok(lease) => lease,
            Err(error) => {
                let _ = raw_store.delete(&session_id);
                return Err(error);
            }
        };
        let lease_for_cleanup = lease.clone();
        let workspace = services.workspace().to_path_buf();
        let state_dir = services.layout().state_dir();
        let timeout = hooks.lifecycle.async_shutdown_timeout;
        let attached = {
            let ctx = SessionAttachContext {
                workspace: &workspace,
                state_dir: &state_dir,
                session_id: &session_id,
                parent_session_id,
                interactive: hooks.lifecycle.interactive,
                user_input_slot,
            };
            match attach_session_contributors_with_timeout(
                &hooks.lifecycle.session_contributors,
                &ctx,
                timeout,
            )
            .await
            {
                Ok(attached) => attached,
                Err(error) => {
                    if let Some(lease) = lease_for_cleanup {
                        let _ = raw_store.release_writer(&lease);
                    }
                    let _ = raw_store.delete(&session_id);
                    return Err(error);
                }
            }
        };
        let cleanup_plan: Vec<ContributionCleanup> = attached
            .iter()
            .map(ContributionCleanup::from_contribution)
            .collect();
        merge_contributions_into_hooks(&mut hooks, attached);
        let result = Self::assemble(super::SessionAssembly {
            workspace,
            config,
            catalog,
            resolved,
            permission_mode,
            permission_rules,
            resources,
            raw_store: raw_store.clone(),
            initial_lease: lease,
            branch_id,
            services,
            session_id: session_id.clone(),
            provider,
            hooks,
            initial_entries: true,
        });
        match result {
            Ok(mut session) => {
                session.parent_session_id = parent_session_id.map(str::to_string);
                Ok(session)
            }
            Err(error) => {
                cleanup_cleanups_reverse(&cleanup_plan, timeout).await;
                if let Some(lease) = lease_for_cleanup {
                    let _ = raw_store.release_writer(&lease);
                }
                let _ = raw_store.delete(&session_id);
                Err(error)
            }
        }
    }

    /// Resumes an existing persisted session asynchronously, attaching all
    /// registered [`SessionContributor`]s before returning and rolling back on
    /// error.
    pub async fn resume_async(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        session_id: impl Into<String>,
        provider: Option<Arc<dyn ModelProvider>>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> Result<Self, LoomError> {
        Self::open_existing_async(OpenExistingParams {
            paths,
            config,
            resolved_model,
            session_id: session_id.into(),
            parent_session_id: None,
            provider,
            options,
            hooks,
            takeover: false,
        })
        .await
        .map(|(session, _)| session)
    }

    /// Resumes an existing child/subagent session asynchronously, forwarding
    /// `parent_session_id` to every attached [`SessionContributor`].
    pub async fn resume_child_async(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        session_id: impl Into<String>,
        parent_session_id: impl Into<String>,
        options: SessionOptions,
        hooks: RuntimeHooks,
    ) -> Result<Self, LoomError> {
        let parent_id = parent_session_id.into();
        Self::open_existing_async(OpenExistingParams {
            paths,
            config,
            resolved_model,
            session_id: session_id.into(),
            parent_session_id: Some(parent_id.as_str()),
            provider: None,
            options,
            hooks,
            takeover: false,
        })
        .await
        .map(|(session, _)| session)
    }

    /// Asynchronous counterpart to [`RuntimeSession::resume_load`].
    pub async fn resume_load_async(
        paths: SessionPaths,
        config: RuntimeConfig,
        resolved_model: ResolvedModel,
        session_id: impl Into<String>,
        options: SessionOptions,
        hooks: RuntimeHooks,
        takeover: bool,
    ) -> Result<(Self, ResumeReport), LoomError> {
        let (session, _existing) = Self::open_existing_async(OpenExistingParams {
            paths,
            config,
            resolved_model,
            session_id: session_id.into(),
            parent_session_id: None,
            provider: None,
            options,
            hooks,
            takeover,
        })
        .await?;
        let report = complete_resume_load(&session)?;
        Ok((session, report))
    }

    async fn open_existing_async(
        params: OpenExistingParams<'_>,
    ) -> Result<(Self, Session), LoomError> {
        let OpenExistingParams {
            paths,
            config,
            resolved_model,
            session_id,
            parent_session_id,
            provider,
            mut options,
            mut hooks,
            takeover,
        } = params;
        let user_input_slot = ensure_shared_user_input_slot(&mut options);
        let services = SessionServices::new(paths, options);
        let (config, resolved, permission_mode, permission_rules, catalog) =
            prepare_construction(&config, resolved_model, &services, &hooks)?;
        let raw_store = services.session_store();
        let lease = acquire_session_lease(
            raw_store.as_ref(),
            &session_id,
            services.acquire_writer_lease(),
            takeover,
        )?;
        let loaded = match raw_store.load(&session_id).and_then(|existing| {
            existing.project()?;
            Ok(existing)
        }) {
            Ok(existing) => existing,
            Err(error) => {
                if let Some(lease) = lease {
                    let _ = raw_store.release_writer(&lease);
                }
                return Err(error);
            }
        };
        let branch_id = if loaded.branch_id.is_empty() {
            DEFAULT_BRANCH_ID.to_string()
        } else {
            loaded.branch_id.clone()
        };
        let resource_request =
            loom_resources::ResourceLoadRequest::new(services.layout(), config.trust_project)
                .with_filters(&hooks.prompt.resource_filters)
                .with_load_skills(hooks.prompt.skills_config.enabled);
        let resources = Arc::new(
            match services.load_base_resources_request(&resource_request) {
                Ok(loaded) => loaded,
                Err(error) => {
                    if let Some(lease) = lease {
                        let _ = raw_store.release_writer(&lease);
                    }
                    return Err(error);
                }
            },
        );
        let workspace = services.workspace().to_path_buf();
        let state_dir = services.layout().state_dir();
        let lease_for_cleanup = lease.clone();
        let timeout = hooks.lifecycle.async_shutdown_timeout;
        let attached = {
            let ctx = SessionAttachContext {
                workspace: &workspace,
                state_dir: &state_dir,
                session_id: &session_id,
                parent_session_id,
                interactive: hooks.lifecycle.interactive,
                user_input_slot,
            };
            match attach_session_contributors_with_timeout(
                &hooks.lifecycle.session_contributors,
                &ctx,
                timeout,
            )
            .await
            {
                Ok(attached) => attached,
                Err(error) => {
                    if let Some(lease) = lease_for_cleanup {
                        let _ = raw_store.release_writer(&lease);
                    }
                    return Err(error);
                }
            }
        };
        let cleanup_plan: Vec<ContributionCleanup> = attached
            .iter()
            .map(ContributionCleanup::from_contribution)
            .collect();
        merge_contributions_into_hooks(&mut hooks, attached);
        match Self::assemble(super::SessionAssembly {
            workspace,
            config,
            catalog,
            resolved,
            permission_mode,
            permission_rules,
            resources,
            raw_store: raw_store.clone(),
            initial_lease: lease,
            branch_id,
            services,
            session_id,
            provider,
            hooks,
            initial_entries: false,
        }) {
            Ok(mut session) => {
                session.parent_session_id = parent_session_id.map(str::to_string);
                Ok((session, loaded))
            }
            Err(error) => {
                cleanup_cleanups_reverse(&cleanup_plan, timeout).await;
                if let Some(lease) = lease_for_cleanup {
                    let _ = raw_store.release_writer(&lease);
                }
                Err(error)
            }
        }
    }

    /// Contributors registered on this session, suitable for propagating to
    /// derived child/subagent sessions.
    pub fn session_contributors(&self) -> &[Arc<dyn SessionContributor>] {
        &self.hook_config.lifecycle.session_contributors
    }

    /// Parent session id when constructed via [`Self::new_child_async`] or
    /// [`Self::resume_child_async`].
    pub fn parent_session_id(&self) -> Option<&str> {
        self.parent_session_id.as_deref()
    }

    /// Runs async shutdown hooks in reverse registration order under the
    /// configured per-hook timeout, followed by sync shutdown hooks in reverse
    /// registration order. Idempotent and safe to combine with `Drop`.
    pub async fn shutdown_async(&self) {
        self.skill_load_cache.clear();
        self.shutdown_guard
            .async_shutdown_once
            .get_or_init(|| async {
                if !self
                    .shutdown_guard
                    .async_hooks_called
                    .swap(true, Ordering::SeqCst)
                {
                    run_async_shutdown_hooks(
                        &self.hook_config.lifecycle.async_shutdown_hooks,
                        self.hook_config.lifecycle.async_shutdown_timeout,
                    )
                    .await;
                }
                if !self
                    .shutdown_guard
                    .sync_hooks_called
                    .swap(true, Ordering::SeqCst)
                {
                    run_sync_shutdown_hooks(&self.hook_config.lifecycle.shutdown_hooks);
                }
            })
            .await;
    }

    /// Shuts down mutable runtime-owned subsystems (MCP, tasks, extensions,
    /// background input hook) exactly once without running contributor hooks.
    pub(crate) fn shutdown_core_resources(&mut self) {
        if self
            .shutdown_guard
            .session_called
            .swap(true, Ordering::SeqCst)
        {
            return;
        }
        self.apply_transition(super::transition::SessionTransition::Shutdown);
        #[cfg(feature = "mcp")]
        if let Some(mcp) = &mut self.mcp {
            mcp.shutdown();
        }
        #[cfg(feature = "tasks")]
        if let Some(registry) = &self.task_registry {
            registry.shutdown_session(&self.session_id);
        }
        #[cfg(all(feature = "extensions", feature = "tasks"))]
        self.task_observer_guard.take();
        #[cfg(feature = "extensions")]
        {
            self.live_scoped_contributions = None;
            self.shutdown_extensions();
        }
        if let Some(hook) = &self.hook_config.lifecycle.background_input_hook {
            hook.shutdown();
        }
    }

    pub(crate) fn finish_shutdown_sync(&mut self) {
        self.shutdown_core_resources();
        if !self
            .shutdown_guard
            .async_hooks_called
            .swap(true, Ordering::SeqCst)
            && !self.hook_config.lifecycle.async_shutdown_hooks.is_empty()
        {
            run_async_shutdown_hooks_best_effort(
                self.hook_config.lifecycle.async_shutdown_hooks.clone(),
                self.hook_config.lifecycle.async_shutdown_timeout,
            );
        }
        if !self
            .shutdown_guard
            .sync_hooks_called
            .swap(true, Ordering::SeqCst)
        {
            run_sync_shutdown_hooks(&self.hook_config.lifecycle.shutdown_hooks);
        }
        self.release_writer_lease();
    }
}
