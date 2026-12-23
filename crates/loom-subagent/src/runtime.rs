use std::collections::{HashMap, VecDeque};
use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use futures::FutureExt;
use loom_ext_host::ScopedJobService;
use serde::{Deserialize, Serialize};

use loom_artifacts::BlobStore;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};

use crate::budget::{ReturnBudget, RolloutBudget, bound_failure_with_diff, bound_subagent_payload};
use crate::contracts::{
    ChildNotificationSink, ChildSessionLauncher, ChildSessionSpec, ChildState, ChildStatus,
    SubAgentEvent, TaskSpawner,
};
use crate::definition::SubagentDefinition;
use crate::isolation::ChildJobGuard;
use crate::runner::{ChildAgentRunner, ChildRunResult, ChildRunSpec, SubagentProgress};
use crate::semaphore::{Semaphore, acquire_cancellable};
use crate::settings::DEFAULT_MAX_BACKGROUND_CHILDREN;

mod background;

use background::{
    BackgroundRun, ForegroundFinalizer, emit_background, emit_foreground, end_kind_for_result,
    run_background_attempt,
};

/// Bounds applied to a [`SubagentRuntime`]: how many child delegations may run
/// concurrently, how many turns each child run may take by default, and how
/// deep nested delegation may go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubagentLimits {
    pub max_concurrent: usize,
    pub max_turns: usize,
    /// Maximum allowed child depth. Root is 0, a direct child is 1.
    pub max_depth: usize,
}

impl Default for SubagentLimits {
    fn default() -> Self {
        Self {
            max_concurrent: 4,
            max_turns: 20,
            max_depth: 1,
        }
    }
}

impl SubagentLimits {
    pub fn new(max_concurrent: usize, max_turns: usize) -> Self {
        Self {
            max_concurrent,
            max_turns,
            max_depth: 1,
        }
    }

    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }
}

/// Sink receiving lifecycle events for background child runs.
pub type SubAgentEventSink = Arc<dyn Fn(SubAgentEvent) + Send + Sync>;

/// Whether [`SubagentRuntime::send_input_with_outcome`] steered input into a
/// running child or started a resume run for a finished child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendInputOutcome {
    Steered,
    Resumed,
}

/// Successful outcome of a delegation, pairing the spawned child id with its
/// run result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentOutcome {
    pub child_session_id: String,
    pub result: ChildRunResult,
}

/// Handle returned immediately by a background delegation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct BackgroundHandle {
    pub child_session_id: String,
    pub state: ChildState,
}

/// Coordinates child-session spawning, bounded concurrent agent runs, and
/// lifecycle event emission for sub-agent delegation.
pub struct SubagentRuntime {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    limits: SubagentLimits,
    semaphore: Semaphore,
    spawner: Option<Arc<dyn TaskSpawner>>,
    budget: Option<Arc<RolloutBudget>>,
    extension_jobs: OnceLock<Arc<ScopedJobService>>,
    return_budget: Mutex<ReturnBudget>,
    children: Mutex<HashMap<String, BackgroundChild>>,
    max_background_children: AtomicUsize,
    shutdown: AtomicBool,
    shutdown_cancel: CancellationToken,
}

#[derive(Clone)]
struct BackgroundChildRun {
    spec: ChildSessionSpec,
    runner: Arc<dyn ChildAgentRunner>,
    _launcher: Arc<dyn ChildSessionLauncher>,
    sink: ChildNotificationSink,
    events: Option<SubAgentEventSink>,
    progress: Option<SubagentProgress>,
    max_turns: usize,
    timeout_ms: Option<u64>,
}

struct BackgroundChild {
    state: ChildState,
    run_id: u64,
    run_seq: u64,
    stop_requested: bool,
    finishing: bool,
    cancel: Option<CancellationToken>,
    setup: BackgroundChildRun,
    pending_resumes: VecDeque<String>,
    /// Registered only for cold resume; retained until the first resume runs.
    resumable: bool,
}

enum BackgroundAttempt {
    Initial,
    Resume,
}

enum SendAction {
    Steer(Arc<dyn ChildAgentRunner>),
    Resume {
        setup: Box<BackgroundChildRun>,
        run_id: u64,
        cancel: CancellationToken,
    },
    QueuedPending,
}

impl SubagentRuntime {
    pub fn new(limits: SubagentLimits) -> Self {
        Self::with_optional_spawner(limits, None, None)
    }

    /// Build a runtime that can run background delegations through `spawner`.
    pub fn with_spawner(limits: SubagentLimits, spawner: Arc<dyn TaskSpawner>) -> Self {
        Self::with_optional_spawner(limits, Some(spawner), None)
    }

    /// Build a runtime with a task spawner and a shared rollout budget handle.
    /// The runtime exposes the handle but does not itself cancel siblings or
    /// block spawns when the budget is exhausted.
    pub fn with_spawner_and_budget(
        limits: SubagentLimits,
        spawner: Arc<dyn TaskSpawner>,
        budget: Arc<RolloutBudget>,
    ) -> Self {
        Self::with_optional_spawner(limits, Some(spawner), Some(budget))
    }

    fn with_optional_spawner(
        limits: SubagentLimits,
        spawner: Option<Arc<dyn TaskSpawner>>,
        budget: Option<Arc<RolloutBudget>>,
    ) -> Self {
        let semaphore = Semaphore::new(limits.max_concurrent);
        Self {
            inner: Arc::new(RuntimeInner {
                limits,
                semaphore,
                spawner,
                budget,
                extension_jobs: OnceLock::new(),
                return_budget: Mutex::new(ReturnBudget::default()),
                children: Mutex::new(HashMap::new()),
                max_background_children: AtomicUsize::new(DEFAULT_MAX_BACKGROUND_CHILDREN),
                shutdown: AtomicBool::new(false),
                shutdown_cancel: CancellationToken::new(),
            }),
        }
    }

    /// Cap the number of tracked in-memory background children. Admission
    /// prunes finished entries first; active, unwinding, pending-resume, and
    /// registered resumable entries count toward the cap.
    pub fn with_max_background_children(self, max: usize) -> Self {
        self.inner
            .max_background_children
            .store(max, Ordering::SeqCst);
        self
    }

    pub fn max_background_children(&self) -> usize {
        self.inner.max_background_children.load(Ordering::SeqCst)
    }

    /// Number of tracked background children, including finished entries not
    /// yet pruned.
    pub fn background_child_count(&self) -> usize {
        self.inner.lock_children().len()
    }

    /// Remove finished, non-resumable background children that are not active
    /// or waiting to resume. Returns how many entries were removed.
    pub fn prune_background_children(&self) -> usize {
        let mut children = self.inner.lock_children();
        RuntimeInner::prune_children_locked(&mut children)
    }

    pub fn limits(&self) -> &SubagentLimits {
        &self.inner.limits
    }

    pub fn budget(&self) -> Option<Arc<RolloutBudget>> {
        self.inner.budget.clone()
    }

    /// Attach an extension job service so any jobs scoped to a child session
    /// are cancelled when that child finishes, fails, is stopped, or is dropped.
    pub fn with_extension_jobs(self, jobs: Arc<ScopedJobService>) -> Self {
        let _ = self.inner.extension_jobs.set(jobs);
        self
    }

    pub fn extension_jobs(&self) -> Option<Arc<ScopedJobService>> {
        self.inner.extension_jobs()
    }

    /// Configure the unified return/notification character cap and optional
    /// blob store for spilling oversized subagent payloads.
    pub fn with_return_budget(self, budget: ReturnBudget) -> Self {
        self.set_return_budget(budget);
        self
    }

    pub fn with_return_budget_chars(self, max_chars: usize) -> Self {
        self.inner
            .return_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .max_chars = max_chars;
        self
    }

    pub fn with_blob_store(self, store: Arc<dyn BlobStore>) -> Self {
        self.set_blob_store(Some(store));
        self
    }

    pub fn set_return_budget(&self, budget: ReturnBudget) {
        *self
            .inner
            .return_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = budget;
    }

    pub fn set_blob_store(&self, store: Option<Arc<dyn BlobStore>>) {
        self.inner
            .return_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .blob_store = store;
    }

    pub fn return_budget(&self) -> ReturnBudget {
        self.inner.return_budget()
    }

    /// Run one single-level delegation end to end with the default definition
    /// at depth 1. The permit is held from before `spawn_child` until after the
    /// terminal event is emitted, so concurrent callers are serialized by
    /// `limits.max_concurrent`. A spawn error returns before any `Started`
    /// event because no child id exists yet.
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate(
        &self,
        launcher: &dyn ChildSessionLauncher,
        runner: &dyn ChildAgentRunner,
        spec: ChildSessionSpec,
        prompt: &str,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        events: Option<&(dyn Fn(SubAgentEvent) + Send + Sync)>,
    ) -> Result<SubagentOutcome, LoomError> {
        let definition = SubagentDefinition::default();
        self.delegate_with_definition(
            launcher,
            runner,
            spec,
            prompt,
            &definition,
            1,
            cancel,
            progress,
            events,
        )
        .await
    }

    /// Run one delegation at `depth` using the default definition.
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate_with_depth(
        &self,
        launcher: &dyn ChildSessionLauncher,
        runner: &dyn ChildAgentRunner,
        spec: ChildSessionSpec,
        prompt: &str,
        depth: usize,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        events: Option<&(dyn Fn(SubAgentEvent) + Send + Sync)>,
    ) -> Result<SubagentOutcome, LoomError> {
        let definition = SubagentDefinition::default();
        self.delegate_with_definition(
            launcher,
            runner,
            spec,
            prompt,
            &definition,
            depth,
            cancel,
            progress,
            events,
        )
        .await
    }

    /// Run one delegation using a resolved definition.
    ///
    /// The definition is validated and `depth` is checked against
    /// `limits.max_depth` before acquiring a permit. The definition's
    /// `max_turns` overrides the runtime default and its `timeout_ms` races
    /// the child run against a timer; on timeout the child's cancellation token
    /// fires, a `Failed` event is emitted, and a `ToolTimeout` error returns.
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate_with_definition(
        &self,
        launcher: &dyn ChildSessionLauncher,
        runner: &dyn ChildAgentRunner,
        mut spec: ChildSessionSpec,
        prompt: &str,
        definition: &SubagentDefinition,
        depth: usize,
        cancel: CancellationToken,
        progress: Option<SubagentProgress>,
        events: Option<&(dyn Fn(SubAgentEvent) + Send + Sync)>,
    ) -> Result<SubagentOutcome, LoomError> {
        validate_limits(&self.inner.limits)?;
        if prompt.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            ));
        }
        definition.validate()?;
        validate_depth(&self.inner.limits, depth)?;
        let max_turns = definition.max_turns.unwrap_or(self.inner.limits.max_turns);
        let timeout_ms = definition.timeout_ms;
        let permit = acquire_cancellable(&self.inner.semaphore, &cancel).await?;
        if cancel.is_cancelled() {
            drop(permit);
            return Err(LoomError::cancel());
        }
        spec.definition = definition.clone();
        spec.depth = depth;
        let context_manifest = spec.context_manifest.clone();
        let handle = match AssertUnwindSafe(launcher.spawn_child(spec))
            .catch_unwind()
            .await
        {
            Ok(result) => result?,
            Err(_) => {
                drop(permit);
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    "subagent launcher panicked",
                ));
            }
        };
        let child_session_id = handle.child_session_id.clone();
        let job_guard = self
            .inner
            .extension_jobs()
            .map(|jobs| ChildJobGuard::new(child_session_id.clone(), Some(jobs)));
        let mut finalizer =
            ForegroundFinalizer::new(runner, child_session_id.clone(), definition, depth);
        emit_foreground(
            events,
            SubAgentEvent::started(child_session_id.clone(), handle.mode),
        );
        let child_cancel = cancel.child_token();
        let run_spec = ChildRunSpec {
            child_session_id: child_session_id.clone(),
            definition: definition.clone(),
            depth,
            prompt: prompt.to_string(),
            max_turns,
            timeout_ms,
            context_manifest: context_manifest.clone(),
        };
        let run_result = {
            let run = AssertUnwindSafe(runner.run_child(run_spec, child_cancel.clone(), progress))
                .catch_unwind();
            futures::pin_mut!(run);
            match timeout_ms {
                Some(timeout_ms) => {
                    let delay = futures_timer::Delay::new(Duration::from_millis(timeout_ms));
                    futures::pin_mut!(delay);
                    match futures::future::select(run, delay).await {
                        futures::future::Either::Left((result, _)) => result,
                        futures::future::Either::Right(_) => {
                            child_cancel.cancel();
                            Ok(Err(LoomError::new(
                                ErrorKind::ToolTimeout,
                                format!("subagent timed out after {timeout_ms}ms"),
                            )))
                        }
                    }
                }
                None => run.await,
            }
        };
        let result = match run_result {
            Ok(result) => result,
            Err(_) => Err(LoomError::new(
                ErrorKind::Internal,
                "subagent runner panicked",
            )),
        };
        let kind = end_kind_for_result(&result, false);
        let finalizer_diff = finalizer.finalize(kind, result.as_ref().ok());
        if let Some(guard) = &job_guard {
            let _ = guard.cancel_child_jobs().await;
        }
        let manifest_cap = context_manifest.as_ref().and_then(|m| m.return_budget);
        let return_budget = self.return_budget().narrowed_by(manifest_cap);
        let outcome = match result {
            Ok(mut result) => {
                if result.diff_summary.is_none() {
                    result.diff_summary = finalizer_diff;
                }
                if return_budget.max_chars > 0 {
                    let diff = result.diff_summary.as_deref().filter(|d| !d.is_empty());
                    let combined_chars = result.final_text.chars().count()
                        + diff.map_or(0, |d| {
                            "\n\n--- subagent diff ---\n".len() + d.chars().count()
                        });
                    if combined_chars > return_budget.max_chars {
                        let combined = match diff {
                            Some(diff) => {
                                format!("{}\n\n--- subagent diff ---\n{diff}", result.final_text)
                            }
                            None => result.final_text.clone(),
                        };
                        let bounded = bound_subagent_payload(
                            &combined,
                            &child_session_id,
                            "delegate",
                            false,
                            return_budget.max_chars,
                            return_budget.blob_store.as_deref(),
                        )
                        .await;
                        result.final_text = bounded.text;
                        result.diff_summary = None;
                    }
                }
                emit_foreground(
                    events,
                    SubAgentEvent::completed(
                        child_session_id.clone(),
                        Some(result.final_text.clone()),
                    ),
                );
                Ok(SubagentOutcome {
                    child_session_id,
                    result,
                })
            }
            Err(mut error) => {
                let bounded = bound_failure_with_diff(
                    &error.to_string(),
                    finalizer_diff.as_deref(),
                    &child_session_id,
                    "delegate",
                    return_budget.max_chars,
                    return_budget.blob_store.as_deref(),
                )
                .await;
                let event_error = if bounded.truncated {
                    bounded.text.clone()
                } else {
                    error.to_string()
                };
                emit_foreground(events, SubAgentEvent::failed(child_session_id, event_error));
                if bounded.truncated {
                    error.message = bounded.text;
                }
                Err(error)
            }
        };
        drop(permit);
        outcome
    }

    /// Start a delegation that runs on the configured task spawner and
    /// returns as soon as the child session has been launched and `Started`
    /// emitted. Only background children are tracked in the registry and
    /// controllable through [`Self::send_input`], [`Self::stop_child`], and
    /// [`Self::child_status`]; foreground delegations are not registered.
    ///
    /// The child holds a concurrency permit until its terminal state. The
    /// detached task uses its own cancellation token so parent-turn
    /// cancellation does not stop background children; use
    /// [`Self::stop_child`], [`Self::cancel_all_background`], or
    /// [`Self::shutdown`].
    #[allow(clippy::too_many_arguments)]
    pub async fn delegate_background(
        &self,
        launcher: Arc<dyn ChildSessionLauncher>,
        runner: Arc<dyn ChildAgentRunner>,
        mut spec: ChildSessionSpec,
        prompt: &str,
        definition: &SubagentDefinition,
        depth: usize,
        progress: Option<SubagentProgress>,
        events: Option<SubAgentEventSink>,
        notification_sink: ChildNotificationSink,
    ) -> Result<BackgroundHandle, LoomError> {
        validate_limits(&self.inner.limits)?;
        validate_background_cap(self.max_background_children())?;
        if prompt.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "delegation prompt must not be empty",
            ));
        }
        definition.validate()?;
        validate_depth(&self.inner.limits, depth)?;
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let spawner = self
            .inner
            .spawner
            .clone()
            .ok_or_else(spawner_missing_error)?;
        self.inner.check_background_capacity()?;
        let max_turns = definition.max_turns.unwrap_or(self.inner.limits.max_turns);
        let timeout_ms = definition.timeout_ms;
        let permit = acquire_cancellable(&self.inner.semaphore, &self.inner.shutdown_cancel)
            .await
            .map_err(|_| shutdown_error())?;
        if self.inner.shutdown.load(Ordering::SeqCst) {
            drop(permit);
            return Err(shutdown_error());
        }
        spec.definition = definition.clone();
        spec.depth = depth;
        let handle = match AssertUnwindSafe(launcher.spawn_child(spec.clone()))
            .catch_unwind()
            .await
        {
            Ok(result) => result?,
            Err(_) => {
                drop(permit);
                return Err(LoomError::new(
                    ErrorKind::Internal,
                    "subagent launcher panicked",
                ));
            }
        };
        let child_session_id = handle.child_session_id.clone();
        let setup = BackgroundChildRun {
            spec,
            runner,
            _launcher: launcher.clone(),
            sink: notification_sink,
            events,
            progress,
            max_turns,
            timeout_ms,
        };
        let cancel = CancellationToken::new();
        let rollback = {
            let mut children = self.inner.lock_children();
            if self.inner.shutdown.load(Ordering::SeqCst) {
                Some(shutdown_error())
            } else if children.contains_key(&child_session_id) {
                Some(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("background child session `{child_session_id}` is already tracked"),
                ))
            } else {
                let cap = self.inner.max_background_children.load(Ordering::SeqCst);
                match RuntimeInner::reserve_child_slot(&mut children, cap) {
                    Err(error) => Some(error),
                    Ok(()) => {
                        children.insert(
                            child_session_id.clone(),
                            BackgroundChild {
                                state: ChildState::Running,
                                run_id: 1,
                                run_seq: 1,
                                stop_requested: false,
                                finishing: false,
                                cancel: Some(cancel.clone()),
                                setup: setup.clone(),
                                pending_resumes: VecDeque::new(),
                                resumable: false,
                            },
                        );
                        None
                    }
                }
            }
        };
        if let Some(error) = rollback {
            drop(permit);
            if let Some(jobs) = self.inner.extension_jobs() {
                let guard = ChildJobGuard::new(child_session_id.clone(), Some(jobs));
                let _ = guard.cancel_child_jobs().await;
            }
            let _ = AssertUnwindSafe(launcher.abort_child(&child_session_id))
                .catch_unwind()
                .await;
            return Err(error);
        }
        emit_background(
            &setup.events,
            SubAgentEvent::started(child_session_id.clone(), handle.mode),
        );
        let run = BackgroundRun::new(
            self.inner.clone(),
            child_session_id.clone(),
            1,
            setup,
            Some(permit),
        );
        let task_prompt = prompt.to_string();
        let spawned = std::panic::catch_unwind(AssertUnwindSafe(move || {
            spawner.spawn(Box::pin(async move {
                run_background_attempt(run, task_prompt, cancel, BackgroundAttempt::Initial).await;
            }));
        }));
        if spawned.is_err() {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "subagent task spawner panicked",
            ));
        }
        Ok(BackgroundHandle {
            child_session_id,
            state: ChildState::Running,
        })
    }

    /// Register an existing finished child session so a later
    /// [`Self::send_input`] cold-resumes it without spawning a new session.
    ///
    /// The entry starts in `Stopped` with no cancellation token and zeroed run
    /// ids; the first `send_input` starts a resume run via
    /// [`ChildAgentRunner::resume_child`]. Duplicate ids are rejected.
    #[allow(clippy::too_many_arguments)]
    pub fn register_resumable_child(
        &self,
        child_session_id: &str,
        spec: ChildSessionSpec,
        launcher: Arc<dyn ChildSessionLauncher>,
        runner: Arc<dyn ChildAgentRunner>,
        progress: Option<SubagentProgress>,
        events: Option<SubAgentEventSink>,
        notification_sink: ChildNotificationSink,
    ) -> Result<(), LoomError> {
        validate_limits(&self.inner.limits)?;
        validate_background_cap(self.max_background_children())?;
        if child_session_id.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child session id must not be empty",
            ));
        }
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        spec.definition.validate()?;
        let depth = spec.depth;
        validate_depth(&self.inner.limits, depth)?;
        let max_turns = spec
            .definition
            .max_turns
            .unwrap_or(self.inner.limits.max_turns);
        let timeout_ms = spec.definition.timeout_ms;
        let setup = BackgroundChildRun {
            spec,
            runner,
            _launcher: launcher,
            sink: notification_sink,
            events,
            progress,
            max_turns,
            timeout_ms,
        };
        self.insert_resumable_child(child_session_id, setup)
    }

    /// Rechecks shutdown and duplicate ids under the children lock after all
    /// fallible pre-admission work so a concurrent shutdown cannot admit an
    /// entry that will never be scheduled.
    fn insert_resumable_child(
        &self,
        child_session_id: &str,
        setup: BackgroundChildRun,
    ) -> Result<(), LoomError> {
        let mut children = self.inner.lock_children();
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        if children.contains_key(child_session_id) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("background child session `{child_session_id}` is already tracked"),
            ));
        }
        let cap = self.inner.max_background_children.load(Ordering::SeqCst);
        RuntimeInner::reserve_child_slot(&mut children, cap)?;
        children.insert(
            child_session_id.to_string(),
            BackgroundChild {
                state: ChildState::Stopped,
                run_id: 0,
                run_seq: 0,
                stop_requested: false,
                finishing: false,
                cancel: None,
                setup,
                pending_resumes: VecDeque::new(),
                resumable: true,
            },
        );
        Ok(())
    }

    /// Send input to a tracked background child, discarding whether the input
    /// was steered into a running child or started a resume run.
    pub fn send_input(&self, child_session_id: &str, text: &str) -> Result<(), LoomError> {
        self.send_input_with_outcome(child_session_id, text)
            .map(|_| ())
    }

    /// Send input to a tracked background child and report how it was
    /// consumed.
    ///
    /// A running child receives the input through [`ChildAgentRunner::steer_child`]
    /// and returns [`SendInputOutcome::Steered`]. A finished child (completed,
    /// failed, or stopped) starts a new background run for the same child
    /// session via [`ChildAgentRunner::resume_child`] without launching a new
    /// session and returns [`SendInputOutcome::Resumed`]; `Started` is emitted
    /// again for each resumed run. When `steer_child` returns `false` the state
    /// is rechecked under the children lock: a finished child resumes
    /// immediately, while a child whose active run is still unwinding queues a
    /// resume that starts after the active run publishes its terminal state,
    /// and also reports [`SendInputOutcome::Resumed`].
    pub fn send_input_with_outcome(
        &self,
        child_session_id: &str,
        text: &str,
    ) -> Result<SendInputOutcome, LoomError> {
        validate_limits(&self.inner.limits)?;
        if text.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "child input must not be empty",
            ));
        }
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let mut action = self.prepare_send_action(child_session_id)?;
        if let SendAction::Steer(runner) = &action {
            let runner = runner.clone();
            let steered = std::panic::catch_unwind(AssertUnwindSafe(|| {
                runner.steer_child(child_session_id, text)
            }));
            match steered {
                Ok(Ok(true)) => return Ok(SendInputOutcome::Steered),
                Ok(Err(error)) => return Err(error),
                Err(_) => {
                    return Err(LoomError::new(
                        ErrorKind::Internal,
                        "subagent runner panicked while steering child",
                    ));
                }
                Ok(Ok(false)) => {
                    // The run may have finished or still be unwinding; recheck
                    // under the lock before choosing resume or queueing.
                    action = self.prepare_resend_action(child_session_id, text)?;
                }
            }
        }
        let (setup, run_id, cancel) = match action {
            SendAction::Resume {
                setup,
                run_id,
                cancel,
            } => (setup, run_id, cancel),
            SendAction::QueuedPending => return Ok(SendInputOutcome::Resumed),
            SendAction::Steer(_) => unreachable!("steer action handled above"),
        };
        let spawner = self
            .inner
            .spawner
            .clone()
            .ok_or_else(spawner_missing_error)?;
        emit_background(
            &setup.events,
            SubAgentEvent::started(child_session_id.to_string(), setup.spec.mode),
        );
        let run = BackgroundRun::new(
            self.inner.clone(),
            child_session_id.to_string(),
            run_id,
            *setup,
            None,
        );
        let task_text = text.to_string();
        let spawned = std::panic::catch_unwind(AssertUnwindSafe(move || {
            spawner.spawn(Box::pin(async move {
                run_background_attempt(run, task_text, cancel, BackgroundAttempt::Resume).await;
            }));
        }));
        if spawned.is_err() {
            return Err(LoomError::new(
                ErrorKind::Internal,
                "subagent task spawner panicked",
            ));
        }
        Ok(SendInputOutcome::Resumed)
    }

    fn prepare_send_action(&self, child_session_id: &str) -> Result<SendAction, LoomError> {
        let mut children = self.inner.lock_children();
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let child = children.get_mut(child_session_id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown child session `{child_session_id}`"),
            )
        })?;
        if child.finishing {
            return Err(still_stopping_error(child_session_id));
        }
        if child.state == ChildState::Running {
            return Ok(SendAction::Steer(child.setup.runner.clone()));
        }
        if child.cancel.is_some() {
            // A stopped run has not finished unwinding yet; resuming now would
            // write the same child session concurrently.
            return Err(still_stopping_error(child_session_id));
        }
        self.prepare_resume_locked(child)
    }

    fn prepare_resend_action(
        &self,
        child_session_id: &str,
        text: &str,
    ) -> Result<SendAction, LoomError> {
        let mut children = self.inner.lock_children();
        if self.inner.shutdown.load(Ordering::SeqCst) {
            return Err(shutdown_error());
        }
        let child = children.get_mut(child_session_id).ok_or_else(|| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown child session `{child_session_id}`"),
            )
        })?;
        if child.finishing {
            return Err(still_stopping_error(child_session_id));
        }
        if child.state == ChildState::Running {
            if self.inner.spawner.is_none() {
                return Err(spawner_missing_error());
            }
            child.pending_resumes.push_back(text.to_string());
            return Ok(SendAction::QueuedPending);
        }
        if child.cancel.is_some() {
            return Err(still_stopping_error(child_session_id));
        }
        self.prepare_resume_locked(child)
    }

    fn prepare_resume_locked(&self, child: &mut BackgroundChild) -> Result<SendAction, LoomError> {
        if self.inner.spawner.is_none() {
            return Err(spawner_missing_error());
        }
        child.run_seq = child.run_seq.wrapping_add(1);
        let run_id = child.run_seq;
        child.run_id = run_id;
        let cancel = CancellationToken::new();
        child.state = ChildState::Running;
        child.stop_requested = false;
        child.cancel = Some(cancel.clone());
        child.resumable = false;
        Ok(SendAction::Resume {
            setup: Box::new(child.setup.clone()),
            run_id,
            cancel,
        })
    }

    /// Stop a running background child by cancelling its token and marking the
    /// terminal result silent: state becomes `Stopped` and no parent
    /// notification is emitted. Returns immediately without waiting for the
    /// child task to unwind.
    pub fn stop_child(&self, child_session_id: &str) -> Result<(), LoomError> {
        let token = {
            let mut children = self.inner.lock_children();
            let child = children.get_mut(child_session_id).ok_or_else(|| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("unknown child session `{child_session_id}`"),
                )
            })?;
            if child.state != ChildState::Running {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!("child session `{child_session_id}` is not running"),
                ));
            }
            child.stop_requested = true;
            child.state = ChildState::Stopped;
            child.pending_resumes.clear();
            child.cancel.clone()
        };
        if let Some(token) = token {
            token.cancel();
        }
        if let Some(jobs) = self.inner.extension_jobs() {
            let guard = ChildJobGuard::new(child_session_id, Some(jobs));
            let _ = guard.cancel_child_jobs_sync();
        }
        Ok(())
    }

    /// Current state of a tracked background child, or `None` for an unknown id.
    pub fn child_status(&self, child_session_id: &str) -> Option<ChildStatus> {
        let children = self.inner.lock_children();
        children.get(child_session_id).map(|child| ChildStatus {
            child_session_id: child_session_id.to_string(),
            state: child.state,
        })
    }

    /// Cancel every running background child silently and refuse future
    /// background launches and sends.
    pub fn shutdown(&self) {
        self.inner.shutdown.store(true, Ordering::SeqCst);
        self.inner.shutdown_cancel.cancel();
        self.inner.cancel_all_background();
    }

    /// Cancel every running background child without shutting the runtime down.
    pub fn cancel_all_background(&self) {
        self.inner.cancel_all_background();
    }
}

impl Drop for SubagentRuntime {
    fn drop(&mut self) {
        self.inner.cancel_all_background();
    }
}

impl RuntimeInner {
    fn extension_jobs(&self) -> Option<Arc<ScopedJobService>> {
        self.extension_jobs.get().cloned()
    }

    pub(super) fn return_budget(&self) -> ReturnBudget {
        self.return_budget
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn lock_children(&self) -> std::sync::MutexGuard<'_, HashMap<String, BackgroundChild>> {
        self.children.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn check_background_capacity(&self) -> Result<(), LoomError> {
        let cap = self.max_background_children.load(Ordering::SeqCst);
        validate_background_cap(cap)?;
        let mut children = self.lock_children();
        Self::reserve_child_slot(&mut children, cap)
    }

    /// Make room under the children lock only when the cap is reached, so
    /// finished children stay resumable until space is actually needed.
    fn reserve_child_slot(
        children: &mut HashMap<String, BackgroundChild>,
        cap: usize,
    ) -> Result<(), LoomError> {
        if children.len() < cap {
            return Ok(());
        }
        Self::prune_children_locked(children);
        if children.len() >= cap {
            return Err(background_limit_error(cap));
        }
        Ok(())
    }

    fn prune_children_locked(children: &mut HashMap<String, BackgroundChild>) -> usize {
        let before = children.len();
        children.retain(|_, child| !is_prunable(child));
        before - children.len()
    }

    fn cancel_all_background(&self) {
        let jobs = self.extension_jobs();
        let (tokens, child_ids) = {
            let mut children = self.lock_children();
            let mut tokens = Vec::new();
            let mut child_ids = Vec::new();
            for (child_id, child) in children.iter_mut() {
                child.pending_resumes.clear();
                if child.finishing {
                    continue;
                }
                if let Some(token) = child.cancel.clone() {
                    child.stop_requested = true;
                    child.state = ChildState::Stopped;
                    tokens.push(token);
                    if jobs.is_some() {
                        child_ids.push(child_id.clone());
                    }
                }
            }
            (tokens, child_ids)
        };
        for token in tokens {
            token.cancel();
        }
        if let Some(jobs) = jobs {
            for child_id in child_ids {
                let guard = ChildJobGuard::new(child_id, Some(jobs.clone()));
                let _ = guard.cancel_child_jobs_sync();
            }
        }
    }
}

fn is_prunable(child: &BackgroundChild) -> bool {
    !child.resumable
        && matches!(
            child.state,
            ChildState::Completed | ChildState::Failed | ChildState::Stopped
        )
        && child.cancel.is_none()
        && !child.finishing
        && child.pending_resumes.is_empty()
}

fn validate_limits(limits: &SubagentLimits) -> Result<(), LoomError> {
    for (name, value) in [
        ("max_concurrent", limits.max_concurrent),
        ("max_turns", limits.max_turns),
        ("max_depth", limits.max_depth),
    ] {
        if value == 0 {
            return Err(LoomError::new(
                ErrorKind::Config,
                format!("subagent {name} must be at least 1"),
            ));
        }
    }
    Ok(())
}

fn validate_background_cap(cap: usize) -> Result<(), LoomError> {
    if cap == 0 {
        return Err(LoomError::new(
            ErrorKind::Config,
            "subagent max_background_children must be at least 1",
        ));
    }
    Ok(())
}

fn background_limit_error(cap: usize) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("background child limit {cap} reached"),
    )
}

fn validate_depth(limits: &SubagentLimits, depth: usize) -> Result<(), LoomError> {
    if depth == 0 {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "subagent depth must be at least 1",
        ));
    }
    if depth > limits.max_depth {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent depth {depth} exceeds max_depth {}",
                limits.max_depth
            ),
        ));
    }
    Ok(())
}

fn still_stopping_error(child_session_id: &str) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("child session `{child_session_id}` is still stopping"),
    )
}

fn shutdown_error() -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, "subagent runtime is shut down")
}

fn spawner_missing_error() -> LoomError {
    LoomError::new(
        ErrorKind::Internal,
        "background delegation requires a task spawner; construct SubagentRuntime::with_spawner",
    )
}

#[cfg(test)]
mod tests;
