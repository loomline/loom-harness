use std::path::Path;
use std::sync::{Arc, Weak};

use async_trait::async_trait;
use loom_core::{AgentEndReason, CancellationToken, ErrorKind, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildContextManifest, ChildFinalizeContext, ChildRunResult, ChildRunSpec,
    ChildSessionHandle, ChildSessionLauncher, ChildSessionSpec, SubagentProgress,
};

use super::child_helpers::{WorktreeChoice, child_run_result, resolve_worktree};
use super::skills::DefinitionProvenance;
use super::spawn::child_metadata;
use super::{HostInner, SubagentContext, SubagentHost, host_from_inner};

mod launch;
mod turn;

#[derive(Clone, Copy)]
enum ChildFinalization {
    Inline,
    Deferred,
}

pub(super) struct RawChildRun {
    pub(super) last_assistant_text: String,
    pub(super) end_reason: Option<AgentEndReason>,
    pub(super) stream_error: Option<LoomError>,
}

pub(super) struct ChildBodyParams<'a> {
    pub(super) spec: &'a ChildRunSpec,
    pub(super) resume: bool,
    pub(super) parent_context: &'a SubagentContext,
    pub(super) persisted_manifest: Option<&'a ChildContextManifest>,
    pub(super) worktree_path: Option<&'a Path>,
    pub(super) provenance: &'a DefinitionProvenance,
    pub(super) cancel: CancellationToken,
    pub(super) progress: Option<SubagentProgress>,
}

pub(super) struct ChildContributorParams<'a> {
    pub(super) target_workspace: &'a Path,
    pub(super) tools_config: Option<&'a loom_tools::BaseToolsConfig>,
    pub(super) overlays: Vec<Arc<dyn loom_runtime::PermissionOverlay>>,
}

fn upgrade_host(inner: &Weak<HostInner>) -> Result<SubagentHost, LoomError> {
    inner
        .upgrade()
        .map(host_from_inner)
        .ok_or_else(|| LoomError::new(ErrorKind::Internal, "subagent host is not available"))
}

/// Background launcher that references the host weakly so the runtime's
/// child registry cannot form an ownership cycle with the host.
pub(crate) struct HostChildLauncher {
    inner: Weak<HostInner>,
    worktree: bool,
    record_parent: bool,
}

#[async_trait]
impl ChildSessionLauncher for HostChildLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        upgrade_host(&self.inner)?
            .spawn_child_with_worktree_inner(spec, self.worktree, self.record_parent)
            .await
    }

    async fn abort_child(&self, child_session_id: &str) -> Result<(), LoomError> {
        if let Ok(host) = upgrade_host(&self.inner) {
            host.abort_spawned_child(child_session_id, self.worktree);
        }
        Ok(())
    }
}

/// Background runner that references the host weakly so finished or stopped
/// children never keep the session host alive.
pub(crate) struct HostChildRunner {
    inner: Weak<HostInner>,
    worktree: bool,
}

struct AbortOnDrop<T>(Option<tokio::task::JoinHandle<T>>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

async fn run_on_fresh_stack<F>(fut: F) -> Result<ChildRunResult, LoomError>
where
    F: std::future::Future<Output = Result<ChildRunResult, LoomError>> + Send + 'static,
{
    let handle = tokio::spawn(fut);
    let mut guard = AbortOnDrop(Some(handle));
    let joined = guard.0.as_mut().expect("join handle").await;
    guard.0 = None;
    match joined {
        Ok(result) => result,
        Err(error) if error.is_panic() => Err(LoomError::new(
            ErrorKind::Internal,
            "subagent child task panicked",
        )),
        Err(error) => Err(LoomError::new(
            ErrorKind::Internal,
            format!("subagent child task aborted: {error}"),
        )),
    }
}

#[async_trait]
impl ChildAgentRunner for HostChildRunner {
    async fn run_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let host = upgrade_host(&self.inner)?;
        let worktree = self.worktree;
        run_on_fresh_stack(async move {
            host.run_child_with_worktree_deferred(&spec, worktree, cancel, progress)
                .await
        })
        .await
    }

    async fn resume_child(
        &self,
        spec: ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        let host = upgrade_host(&self.inner)?;
        run_on_fresh_stack(async move {
            host.resume_child_with_worktree_deferred(&spec, cancel, progress)
                .await
        })
        .await
    }

    fn steer_child(&self, child_session_id: &str, input: &str) -> Result<bool, LoomError> {
        upgrade_host(&self.inner)?.steer_child(child_session_id, input)
    }

    fn steer_child_input(
        &self,
        child_session_id: &str,
        input: &loom_core::AgentInput,
    ) -> Result<bool, LoomError> {
        let host = upgrade_host(&self.inner)?;
        let caller_session_id = if super::extract_artifact_refs(input).is_empty() {
            String::new()
        } else if let Some(caller) = super::current_steer_caller() {
            caller
        } else {
            let root = host.context()?;
            root.store
                .load(child_session_id)
                .ok()
                .and_then(|session| super::child_metadata(&session))
                .and_then(|meta| meta.parent_session_id)
                .ok_or_else(|| {
                    LoomError::new(
                        ErrorKind::Permission,
                        format!(
                            "cannot authorize artifact handles steered into child session `{child_session_id}` without a caller session"
                        ),
                    )
                })?
        };
        host.steer_child_input(&caller_session_id, child_session_id, input.clone())
    }

    fn finalize_child(&self, context: ChildFinalizeContext<'_>) -> Option<String> {
        upgrade_host(&self.inner)
            .ok()
            .and_then(|host| host.finalize_child_run(context))
    }
}

/// Removes a child's steer handle when the run future ends, including on
/// cancellation, panic, or error.
pub(super) struct SteerGuard {
    inner: Weak<HostInner>,
    child_session_id: String,
    active: bool,
}

impl SteerGuard {
    pub(super) fn new(inner: &Arc<HostInner>, child_session_id: &str) -> Self {
        Self {
            inner: Arc::downgrade(inner),
            child_session_id: child_session_id.to_string(),
            active: true,
        }
    }

    /// Stop accepting steering as soon as the agent loop stops consuming
    /// input, before tail persistence. Idempotent so Drop remains the panic
    /// fallback without removing a newer run's handle.
    pub(super) fn release(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(inner) = self.inner.upgrade() {
            inner
                .steers
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .remove(&self.child_session_id);
        }
    }
}

impl Drop for SteerGuard {
    fn drop(&mut self) {
        self.release();
    }
}

impl SubagentHost {
    pub(crate) fn background_launcher(&self, worktree: bool) -> Arc<dyn ChildSessionLauncher> {
        Arc::new(HostChildLauncher {
            inner: Arc::downgrade(&self.inner),
            worktree,
            record_parent: false,
        })
    }

    pub(crate) fn foreground_launcher(&self, worktree: bool) -> Arc<dyn ChildSessionLauncher> {
        Arc::new(HostChildLauncher {
            inner: Arc::downgrade(&self.inner),
            worktree,
            record_parent: true,
        })
    }

    pub(crate) fn background_runner(&self, worktree: bool) -> Arc<dyn ChildAgentRunner> {
        Arc::new(HostChildRunner {
            inner: Arc::downgrade(&self.inner),
            worktree,
        })
    }

    /// Run a child agent loop in the parent workspace or a fresh git worktree.
    pub async fn run_child_with_worktree(
        &self,
        spec: &ChildRunSpec,
        worktree: bool,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.run_child_attempt(
            spec,
            WorktreeChoice::Flag(worktree),
            cancel,
            progress,
            false,
            ChildFinalization::Inline,
        )
        .await
    }

    pub(crate) async fn run_child_with_worktree_deferred(
        &self,
        spec: &ChildRunSpec,
        worktree: bool,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.run_child_attempt(
            spec,
            WorktreeChoice::Flag(worktree),
            cancel,
            progress,
            false,
            ChildFinalization::Deferred,
        )
        .await
    }

    /// Resume a finished child session by running another turn on its existing
    /// transcript and workspace without creating a new session or link record.
    pub async fn resume_child_with_worktree(
        &self,
        spec: &ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.run_child_attempt(
            spec,
            WorktreeChoice::FromChildMetadata,
            cancel,
            progress,
            true,
            ChildFinalization::Inline,
        )
        .await
    }

    pub(crate) async fn resume_child_with_worktree_deferred(
        &self,
        spec: &ChildRunSpec,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.run_child_attempt(
            spec,
            WorktreeChoice::FromChildMetadata,
            cancel,
            progress,
            true,
            ChildFinalization::Deferred,
        )
        .await
    }

    /// Per-run finalizer no longer removes worktrees or resumable child
    /// sessions. Isolated worktrees survive `Idle` and resumable error states
    /// (`Failed`, `TimedOut`, `Interrupted`, `Paused`) and are diffed and
    /// removed only when the child transitions permanently to `Killed` via
    /// `ChildKillCleanupHook`.
    pub(crate) fn finalize_child_run(&self, _context: ChildFinalizeContext<'_>) -> Option<String> {
        None
    }

    async fn run_child_attempt(
        &self,
        spec: &ChildRunSpec,
        worktree: WorktreeChoice,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        resume: bool,
        finalization: ChildFinalization,
    ) -> Result<ChildRunResult, LoomError> {
        let root = self.context()?;
        let child_session_id = spec.child_session_id.as_str();
        let metadata = {
            let session = root.store.load(child_session_id)?;
            child_metadata(&session).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` has no subagent metadata"),
                )
            })?
        };
        let parent_session_id = metadata
            .parent_session_id
            .clone()
            .filter(|id| !id.trim().is_empty())
            .ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "child session `{child_session_id}` metadata is missing parent_session_id"
                    ),
                )
            })?;
        let parent_context = self.context_for(&parent_session_id)?;
        let provenance = DefinitionProvenance {
            origin_path: metadata.origin_path.clone(),
            source: metadata.definition_source.clone(),
        };
        let worktree_path =
            resolve_worktree(&parent_context, &metadata, child_session_id, &worktree)?;
        let outcome = self
            .run_child_body(ChildBodyParams {
                spec,
                resume,
                parent_context: &parent_context,
                persisted_manifest: metadata.context_manifest.as_ref(),
                worktree_path: worktree_path.as_deref(),
                provenance: &provenance,
                cancel,
                progress,
            })
            .await;
        match outcome {
            Ok(outcome) => child_run_result(
                worktree_path.as_deref(),
                spec.max_turns,
                outcome.last_assistant_text,
                outcome.end_reason,
                outcome.stream_error,
                matches!(finalization, ChildFinalization::Inline),
            ),
            Err(error) => Err(error),
        }
    }
}
