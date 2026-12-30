//! Generic host seams wired into runtime session lifecycle paths.
//!
//! These traits keep application-specific background work, model validation,
//! extension preview policy, rebuild coordination, and shutdown cleanup in the
//! host while the runtime owns when each seam runs and how failures roll back.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

#[cfg(feature = "app-server")]
use loom_app_server::WakeInput;
use loom_core::{
    AgentInput, HookRegistry, LoomError, Message, Middleware, ModelProvider, SystemPrompt, Tool,
    ToolOrigin, Toolkit,
};
use loom_ext::abi::{AdapterPreview, BackgroundWorkSummary, ExtensionContributionSet};
use loom_policy::PermissionRule;
use loom_providers::ModelCatalog;
use loom_resources::{ResourceError, ResourceSet, ResourceSnapshotHandle};
use loom_session::SessionStore;

use crate::catalog::ResolvedModel;
use crate::config::RuntimeConfig;
#[cfg(feature = "extensions")]
use crate::extensions::RuntimeExtensionController;

/// Host-owned background input state (for example subagent notifications)
/// coordinated with runtime turns, steering, wake inputs, and shutdown.
pub trait BackgroundInputHook: Send + Sync {
    /// Called at the start of a user turn, before the user message is
    /// processed. Hosts clear pending background wake inputs here.
    fn before_user_turn(&self) {}

    /// Called at the start of a wake turn whose input is not matched by the
    /// extension runtime's queued wake entries.
    fn before_wake_turn(&self, _input: &AgentInput) {}

    /// Called when a steered user message is actually delivered by the agent.
    fn on_steered(&self, _message: &Message) {}

    /// Current host-owned active and queued background counts.
    fn summary(&self) -> BackgroundWorkSummary {
        BackgroundWorkSummary::default()
    }

    /// Current host-owned active and queued background counts scoped to
    /// `session_id`. Defaults to [`Self::summary`] for single-session hooks.
    fn summary_for_session(&self, _session_id: &str) -> BackgroundWorkSummary {
        self.summary()
    }

    /// Drain host-owned wake inputs for the given `session_id` for the next
    /// wake turns.
    #[cfg(feature = "app-server")]
    fn take_wake_inputs(&self, _session_id: &str) -> Vec<WakeInput> {
        Vec::new()
    }

    /// Register or clear the callback invoked when host-owned background work
    /// queues wake inputs for an idle session.
    fn set_wake_notifier(&self, _notifier: Option<Arc<dyn Fn() + Send + Sync>>) {}

    /// Bind the session's leased [`SessionStore`] so host-owned background
    /// persistence writes under the active writer lease.
    fn set_store(&self, _store: Arc<dyn SessionStore>) {}

    /// Called after the active branch or session identity changes (leaf switch,
    /// fork, or session switch) so hosts can cancel or retarget branch-scoped
    /// background work.
    ///
    /// For leaf switches and forks, `new_head` is the new leaf entry id. When
    /// switching away from `session_id` to another session, `new_head` is
    /// `None`.
    fn on_branch_changed(&self, _session_id: &str, _new_head: Option<&str>) {}

    /// Produce durable entries reconciling host-owned background state during
    /// [`RuntimeSession::resume_load`](super::RuntimeSession::resume_load).
    ///
    /// Never called during pure [`RuntimeSession::read_only`](super::RuntimeSession::read_only).
    /// Returned entries are committed atomically under the session's active
    /// writer lease.
    fn on_resume(
        &self,
        _session_id: &str,
        _session: &loom_session::Session,
    ) -> Result<Vec<loom_session::EntryKind>, LoomError> {
        Ok(Vec::new())
    }

    /// Release host background resources during session shutdown.
    fn shutdown(&self) {}
}

/// Validates candidate model/config state before the runtime commits a
/// construction, model switch, or extension reload.
pub trait ModelConfigValidator: Send + Sync {
    fn validate(
        &self,
        config: &RuntimeConfig,
        catalog: &ModelCatalog,
        resolved: &ResolvedModel,
    ) -> Result<(), LoomError>;
}

/// Host policy for extension package roots, source-change fingerprinting,
/// throwaway preview validation, and post-reload provider selection.
pub trait ExtensionLoadPolicy: Send + Sync {
    /// Additional package roots (for example a host-managed bundled package)
    /// merged with [`RuntimeHooks::package_dirs`](super::RuntimeHooks::package_dirs).
    fn package_dirs(&self) -> Vec<PathBuf> {
        Vec::new()
    }

    /// Extra host package diagnostics (for example host-managed package
    /// materialization failures) surfaced as session resource errors.
    fn package_diagnostics(&self) -> Vec<ResourceError> {
        Vec::new()
    }

    /// Fingerprint of extension sources. A changed fingerprint asks the runtime
    /// to validate a preview snapshot before swapping the live host.
    fn source_fingerprint(&self) -> Option<u64> {
        None
    }

    /// Validate a throwaway preview before the live host reloads.
    fn validate_preview(&self, _preview: &AdapterPreview) -> Result<(), LoomError> {
        Ok(())
    }

    /// Called while evaluating a candidate extension reload before commit.
    /// Returning `true` asks the runtime to reselect the model provider unless
    /// a provider override is installed. Implementations must avoid mutating
    /// live host state here; perform post-commit host updates in
    /// [`Self::on_committed`].
    fn on_reloaded(
        &self,
        _contributions: Option<&ExtensionContributionSet>,
    ) -> Result<bool, LoomError> {
        Ok(false)
    }

    /// Called only after the candidate extension generation and agent rebuild
    /// have committed. Hosts perform post-commit state mutations here so a
    /// rejected reload leaves host state untouched.
    fn on_committed(&self, _contributions: Option<&ExtensionContributionSet>) {}
}

/// Candidate agent state visible to rebuild hooks before and after commit.
pub struct RebuildView<'a> {
    pub workspace: &'a std::path::Path,
    pub config: &'a RuntimeConfig,
    pub resolved: &'a ResolvedModel,
    pub catalog: &'a ModelCatalog,
    pub provider: &'a Arc<dyn ModelProvider>,
    pub store: &'a Arc<dyn SessionStore>,
    pub permission_mode: &'a loom_core::PermissionMode,
    pub permission_rules: &'a [PermissionRule],
    pub live_permissions: super::build_policy::LivePermissionSource,
    pub resources: &'a ResourceSet,
    pub resource_snapshot: &'a ResourceSnapshotHandle,
    pub tools: &'a [Arc<dyn Tool>],
    pub toolkit: &'a Toolkit,
    pub tool_origins: &'a HashMap<String, ToolOrigin>,
    pub tools_with_origins: &'a [(Arc<dyn Tool>, ToolOrigin)],
    pub hooks: &'a HookRegistry,
    pub middlewares: &'a [Arc<dyn Middleware>],
    pub system_prompt: &'a SystemPrompt,
    #[cfg(feature = "extensions")]
    pub extension_controller: Option<&'a Arc<RuntimeExtensionController>>,
    #[cfg(feature = "extensions")]
    pub composite_host: Option<&'a Arc<loom_ext_host::CompositeExtensionHost>>,
    /// Active or candidate staged extension contributions for this rebuild.
    /// During atomic extension reloads this carries generation `N+1` while
    /// `composite_host` remains at generation `N` until commit.
    #[cfg(feature = "extensions")]
    pub extension_contributions: Option<&'a ExtensionContributionSet>,
    /// Effective package and extension subagent definitions for this rebuild.
    pub package_subagents: &'a [loom_subagent::SubagentDefinition],
    /// Candidate package-discovered subagent definitions during pre-commit
    /// extension reload preparation (`None` outside reload preparation).
    pub candidate_package_subagents: Option<&'a [loom_subagent::SubagentDefinition]>,
}

/// Host callbacks around runtime session identity switches and resets.
pub trait SessionSwitchHook: Send + Sync {
    /// Runs after the candidate session id is selected but before the runtime
    /// rebuilds agent state for it, so hosts can retarget session-scoped state
    /// and let rebuild hooks observe the new identity.
    fn before_switch(&self, _from_session_id: &str, _to_session_id: &str) {}

    /// Runs when a switch or reset failed and the runtime restored
    /// `restored_session_id`.
    fn on_rollback(&self, _restored_session_id: &str) {}
}

/// Host callbacks around every runtime agent rebuild.
pub trait RebuildHook: Send + Sync {
    /// Runs with candidate state before the runtime commits fields or side
    /// effects. Returning an error rejects the rebuild and leaves the previous
    /// agent state untouched.
    fn before_commit(&self, _view: &RebuildView<'_>) -> Result<(), LoomError> {
        Ok(())
    }

    /// Runs after the rebuilt agent, hooks, and runtime scope are committed.
    fn after_commit(&self, _view: &RebuildView<'_>) {}
}

/// Host cleanup invoked once from [`RuntimeSession::shutdown`](super::RuntimeSession::shutdown)
/// and on drop.
pub trait ShutdownHook: Send + Sync {
    fn shutdown(&self);
}

/// Adapter turning a closure into a [`ShutdownHook`].
pub struct ShutdownHookFn<F>(pub F);

impl<F> ShutdownHookFn<F> {
    pub fn new(hook: F) -> Self {
        Self(hook)
    }
}

impl<F> ShutdownHook for ShutdownHookFn<F>
where
    F: Fn() + Send + Sync,
{
    fn shutdown(&self) {
        (self.0)();
    }
}
