use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use loom_ext_host::ScopedJobService;
use serde::{Deserialize, Serialize};

use loom_artifacts::BlobStore;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::{HookEvent, HookRegistry};

use crate::budget::{ReturnBudget, RolloutBudget};
use crate::contracts::{
    ChildNotificationSink, ChildSessionLauncher, ChildSessionSpec, ChildState, SubAgentEvent,
    TaskSpawner,
};
use crate::isolation::ChildJobGuard;
use crate::runner::{ChildAgentRunner, ChildRunResult, SubagentProgress};
use crate::semaphore::Semaphore;
use crate::settings::{
    DEFAULT_MAX_BACKGROUND_CHILDREN, DEFAULT_SUBAGENT_MAX_DEPTH, HARD_MAX_SUBAGENT_DEPTH,
};

mod background;
mod control;
mod foreground;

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
            max_depth: DEFAULT_SUBAGENT_MAX_DEPTH,
        }
    }
}

impl SubagentLimits {
    pub fn new(max_concurrent: usize, max_turns: usize) -> Self {
        Self {
            max_concurrent,
            max_turns,
            max_depth: DEFAULT_SUBAGENT_MAX_DEPTH,
        }
    }

    pub fn with_max_depth(mut self, max_depth: usize) -> Self {
        self.max_depth = max_depth;
        self
    }
}

/// Sink receiving lifecycle events for background child runs.
pub type SubAgentEventSink = Arc<dyn Fn(SubAgentEvent) + Send + Sync>;

/// Whether a message sent to a child was queued for the next boundary,
/// steered into a running child, or started a resume run for a finished child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendInputOutcome {
    Queued,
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
    hooks: Mutex<Option<HookRegistry>>,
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
    parent_session_id: String,
    definition_name: Option<String>,
    depth: usize,
    name: Option<String>,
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
                hooks: Mutex::new(None),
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

    /// Attach a [`HookRegistry`] so the runtime emits `subagent.spawned`,
    /// `subagent.progress`, and `subagent.ended` lifecycle notifications with
    /// error isolation.
    pub fn with_hooks(self, hooks: HookRegistry) -> Self {
        self.set_hooks(Some(hooks));
        self
    }

    pub fn set_hooks(&self, hooks: Option<HookRegistry>) {
        *self.inner.hooks.lock().unwrap_or_else(|e| e.into_inner()) = hooks;
    }

    pub fn hooks(&self) -> Option<HookRegistry> {
        self.inner.hooks()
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

    pub(super) fn hooks(&self) -> Option<HookRegistry> {
        self.hooks.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub(super) async fn emit_hook_async(&self, event: HookEvent) {
        let Some(hooks) = self.hooks() else {
            return;
        };
        // Notify hook errors/timeouts are recorded and swallowed by HookRegistry;
        // discarding any panic/cancel return guarantees observers never break runs.
        let _ = hooks.emit(&event).await;
    }

    pub(super) fn emit_hook_sync(&self, event: HookEvent) {
        let Some(hooks) = self.hooks() else {
            return;
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = futures::executor::block_on(hooks.emit(&event));
        }));
    }

    pub(super) fn wrap_progress(
        self: &Arc<Self>,
        child_session_id: String,
        progress: Option<SubagentProgress>,
    ) -> Option<SubagentProgress> {
        if self.hooks().is_none() {
            return progress;
        }
        let inner = Arc::clone(self);
        Some(Arc::new(move |detail: serde_json::Value| {
            inner.emit_hook_sync(HookEvent::SubagentProgress {
                child_session_id: child_session_id.clone(),
                detail: detail.clone(),
            });
            if let Some(sink) = &progress {
                let sink = Arc::clone(sink);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    sink(detail);
                }));
            }
        }))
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
            ChildState::Completed
                | ChildState::Failed
                | ChildState::Stopped
                | ChildState::Interrupted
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
    if limits.max_depth > HARD_MAX_SUBAGENT_DEPTH {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!("subagent max_depth must be between 1 and {HARD_MAX_SUBAGENT_DEPTH}"),
        ));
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
    if limits.max_depth > HARD_MAX_SUBAGENT_DEPTH {
        return Err(LoomError::new(
            ErrorKind::Config,
            format!("subagent max_depth must be between 1 and {HARD_MAX_SUBAGENT_DEPTH}"),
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
