use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use async_trait::async_trait;
use loom_ext_host::ScopedJobService;
use serde::{Deserialize, Serialize};

use loom_artifacts::BlobStore;
use loom_core::ArtifactRef;
use loom_core::ModelSwitchSlot;
use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};
use loom_core::{HookEvent, HookRegistry};

use crate::approval::{ChildApprovalCleanupHook, ChildKillCleanupHook};
use crate::budget::{ReturnBudget, RolloutBudget};
use crate::contracts::{
    ChildNotificationSink, ChildPhase, ChildSessionLauncher, ChildSessionSpec, ChildState,
    PauseReason, StopMode, SubAgentEvent, TaskSpawner,
};
use crate::gate_hooks::SubagentGateHook;
use crate::isolation::ChildJobGuard;
use crate::messaging::ChildCapabilityProfile;
use crate::runner::{ChildAgentRunner, ChildRunResult, SubagentProgress};
use crate::semaphore::{ActivePermitSlot, Semaphore};
use crate::settings::DEFAULT_SUBAGENT_MAX_DEPTH;
use crate::settings::HARD_MAX_SUBAGENT_DEPTH;
use loom_core::AgentInput;

mod background;
mod builder;
mod control;
mod control_auth;
mod foreground;

pub use builder::{
    BackgroundCallbacks, ChildExecution, ChildTarget, ForegroundCallbacks, ForegroundEventSink,
    SubagentLifecycleObserver, SubagentRuntimeBuilder, TrackedChildMeta,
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

/// Resolver selecting a per-parent [`BlobStore`] (for example, a child's
/// worktree blob store wrapped with parent-handle grant persistence) when
/// spilling oversized descendant returns or notifications.
pub type ParentBlobStoreResolver = Arc<dyn Fn(&str) -> Option<Arc<dyn BlobStore>> + Send + Sync>;

/// Observer invoked whenever a descendant return or notification spills an
/// oversized payload into a [`BlobStore`] for `parent_session_id`.
pub type ParentSpillObserver = Arc<dyn Fn(&str, &ArtifactRef) + Send + Sync>;

struct SpillObservingBlobStore {
    inner: Arc<dyn BlobStore>,
    parent_session_id: String,
    legacy_observers: Vec<ParentSpillObserver>,
    lifecycle_observers: Vec<Arc<dyn SubagentLifecycleObserver>>,
}

#[async_trait]
impl BlobStore for SpillObservingBlobStore {
    async fn put(&self, bytes: Vec<u8>) -> Result<ArtifactRef, LoomError> {
        let stored = self.inner.put(bytes).await?;
        let parent_id = self.parent_session_id.as_str();
        for observer in &self.legacy_observers {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer(parent_id, &stored);
            }));
        }
        for observer in &self.lifecycle_observers {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_parent_spill(parent_id, &stored);
            }));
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

/// Sink receiving lifecycle events for background child runs.
pub type SubAgentEventSink = Arc<dyn Fn(SubAgentEvent) + Send + Sync>;

/// Whether a message sent to a child was queued for the next boundary,
/// steered into a running child, or started a resume run for a non-running child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendInputOutcome {
    Queued,
    Steered,
    Resumed,
}

/// Result of [`SubagentRuntime::request_model_switch`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelSwitchOutcome {
    /// Child was running; switch queued for the next turn boundary.
    Queued,
    /// Child was idle or stopped in a resumable state; switch applied immediately.
    Applied,
    /// Child was paused due to quota exhaustion; switch applied and child woken.
    AppliedAndWoke,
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
    pub phase: ChildPhase,
}

/// Coordinates child-session spawning, bounded concurrent agent runs, and
/// lifecycle event emission for sub-agent delegation.
pub struct SubagentRuntime {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    limits: SubagentLimits,
    semaphore: Semaphore,
    active_permits: Mutex<HashMap<String, ActivePermitSlot>>,
    permit_seq: AtomicU64,
    spawner: Option<Arc<dyn TaskSpawner>>,
    budget: Option<Arc<RolloutBudget>>,
    extension_jobs: OnceLock<Arc<ScopedJobService>>,
    hooks: Mutex<Option<HookRegistry>>,
    gate_hooks: Mutex<Vec<Arc<dyn SubagentGateHook>>>,
    gate_generation: AtomicU64,
    approval_cleanup_hooks: Mutex<Vec<ChildApprovalCleanupHook>>,
    kill_cleanup_hooks: Mutex<Vec<ChildKillCleanupHook>>,
    observers: Mutex<Vec<Arc<dyn SubagentLifecycleObserver>>>,
    peer_grants: Mutex<HashSet<(String, String)>>,
    model_switch_slots: Mutex<HashMap<String, ModelSwitchSlot>>,
    return_budget: Mutex<ReturnBudget>,
    parent_blob_store_resolver: Mutex<Option<ParentBlobStoreResolver>>,
    parent_spill_observers: Mutex<Vec<ParentSpillObserver>>,
    children: Mutex<HashMap<String, TrackedChild>>,
    max_background_children: AtomicUsize,
    shutdown: AtomicBool,
    shutdown_cancel: CancellationToken,
}

/// Unified launcher, runner, and notification setup enabling
/// [`SubagentRuntime`] to resume both foreground and background children
/// through a single managed lifecycle state machine.
#[derive(Clone)]
pub struct ChildResumeSetup {
    pub spec: ChildSessionSpec,
    pub runner: Arc<dyn ChildAgentRunner>,
    pub launcher: Arc<dyn ChildSessionLauncher>,
    pub notification_sink: ChildNotificationSink,
    pub events: Option<SubAgentEventSink>,
    pub progress: Option<SubagentProgress>,
    pub max_turns: usize,
    pub timeout_ms: Option<u64>,
}

impl ChildResumeSetup {
    pub fn new(
        spec: ChildSessionSpec,
        launcher: Arc<dyn ChildSessionLauncher>,
        runner: Arc<dyn ChildAgentRunner>,
        notification_sink: ChildNotificationSink,
    ) -> Self {
        let max_turns = spec.definition.max_turns.unwrap_or(20);
        let timeout_ms = spec.definition.timeout_ms.filter(|&ms| ms > 0);
        Self {
            spec,
            runner,
            launcher,
            notification_sink,
            events: None,
            progress: None,
            max_turns,
            timeout_ms,
        }
    }

    pub fn with_events(mut self, events: Option<SubAgentEventSink>) -> Self {
        self.events = events;
        self
    }

    pub fn with_progress(mut self, progress: Option<SubagentProgress>) -> Self {
        self.progress = progress;
        self
    }

    pub fn with_max_turns(mut self, max_turns: usize) -> Self {
        self.max_turns = max_turns;
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: Option<u64>) -> Self {
        self.timeout_ms = timeout_ms;
        self
    }
}

struct TrackedChild {
    state: ChildState,
    phase: ChildPhase,
    parent_session_id: String,
    definition_name: Option<String>,
    depth: usize,
    name: Option<String>,
    capability: ChildCapabilityProfile,
    run_id: u64,
    run_seq: u64,
    stop_requested: bool,
    stop_mode: Option<StopMode>,
    finishing: bool,
    cancel: Option<CancellationToken>,
    setup: Option<ChildResumeSetup>,
    pending_resumes: VecDeque<AgentInput>,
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
        setup: Box<ChildResumeSetup>,
        run_id: u64,
        cancel: CancellationToken,
    },
    QueuedPending,
}

impl SubagentRuntime {
    /// Start configuring a [`SubagentRuntime`] with consolidated static host
    /// options (limits, spawner, budget, blob store, extension jobs, hooks, and
    /// lifecycle observers).
    pub fn builder(limits: SubagentLimits) -> SubagentRuntimeBuilder {
        SubagentRuntimeBuilder::new(limits)
    }

    pub fn new(limits: SubagentLimits) -> Self {
        Self::builder(limits).build()
    }

    /// Build a runtime that can run background delegations through `spawner`.
    pub fn with_spawner(limits: SubagentLimits, spawner: Arc<dyn TaskSpawner>) -> Self {
        Self::builder(limits).spawner(spawner).build()
    }

    /// Build a runtime with a task spawner and a shared rollout budget handle.
    /// The runtime exposes the handle but does not itself cancel siblings or
    /// block spawns when the budget is exhausted.
    pub fn with_spawner_and_budget(
        limits: SubagentLimits,
        spawner: Arc<dyn TaskSpawner>,
        budget: Arc<RolloutBudget>,
    ) -> Self {
        Self::builder(limits)
            .spawner(spawner)
            .budget(budget)
            .build()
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

    /// Number of tracked children (foreground and background), including
    /// finished entries not yet pruned.
    pub fn background_child_count(&self) -> usize {
        self.inner.lock_children().len()
    }

    /// Remove finished, non-resumable children that are not active or waiting
    /// to resume. Returns how many entries were removed.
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

    /// Register a `before_spawn` / `before_resume` gate hook.
    pub fn add_gate_hook(&self, hook: Arc<dyn SubagentGateHook>) {
        self.inner
            .gate_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(hook);
    }

    /// Update the active gate-hook generation used to skip stale hooks.
    pub fn set_gate_generation(&self, generation: u64) {
        self.inner
            .gate_generation
            .store(generation, Ordering::SeqCst);
    }

    pub fn gate_generation(&self) -> u64 {
        self.inner.gate_generation.load(Ordering::SeqCst)
    }

    /// Register a callback invoked to resolve/clear pending approvals when a
    /// child is killed, interrupted, times out, fails, or shuts down.
    pub fn add_approval_cleanup_hook(&self, hook: ChildApprovalCleanupHook) {
        self.inner
            .approval_cleanup_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(hook);
    }

    /// Register a callback invoked when a child transitions permanently to
    /// `Killed` (for diff capture and worktree cleanup).
    pub fn add_kill_cleanup_hook(&self, hook: ChildKillCleanupHook) {
        self.inner
            .kill_cleanup_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(hook);
    }

    /// Register a cohesive [`SubagentLifecycleObserver`] after construction.
    pub fn add_observer(&self, observer: Arc<dyn SubagentLifecycleObserver>) {
        self.inner
            .observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(observer);
    }

    /// Register a turn-boundary [`ModelSwitchSlot`] for `child_session_id`.
    pub fn register_model_switch_slot(&self, child_session_id: &str, slot: ModelSwitchSlot) {
        self.inner
            .model_switch_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(child_session_id.to_string(), slot);
    }

    /// Return the currently registered [`ModelSwitchSlot`] for
    /// `child_session_id`, if any, so resumed runs reuse the existing slot
    /// instead of overwriting pending switches.
    pub fn model_switch_slot(&self, child_session_id: &str) -> Option<ModelSwitchSlot> {
        self.inner
            .model_switch_slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(child_session_id)
            .cloned()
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

    /// Resolve the effective [`ReturnBudget`] for spills delivered to
    /// `parent_session_id`, applying any installed [`ParentBlobStoreResolver`]
    /// and wrapping its [`BlobStore`] with registered [`ParentSpillObserver`]s.
    pub fn return_budget_for_parent(&self, parent_session_id: &str) -> ReturnBudget {
        self.inner.return_budget_for_parent(parent_session_id)
    }

    /// Register an observer notified whenever a spill for `parent_session_id`
    /// persists a new blob via [`BlobStore::put`].
    pub fn add_parent_spill_observer(&self, observer: ParentSpillObserver) {
        self.inner
            .parent_spill_observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(observer);
    }

    /// Install an optional resolver providing a parent-scoped [`BlobStore`]
    /// when spilling oversized returns or notifications for a given
    /// `parent_session_id`. Falls back to `return_budget.blob_store` when
    /// unset or returning `None`.
    pub fn set_parent_blob_store_resolver(&self, resolver: Option<ParentBlobStoreResolver>) {
        *self
            .inner
            .parent_blob_store_resolver
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = resolver;
    }

    pub fn with_parent_blob_store_resolver(self, resolver: ParentBlobStoreResolver) -> Self {
        self.set_parent_blob_store_resolver(Some(resolver));
        self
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

    pub(super) fn gate_hooks_snapshot(&self) -> (Vec<Arc<dyn SubagentGateHook>>, u64) {
        let hooks = self
            .gate_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let generation = self.gate_generation.load(Ordering::SeqCst);
        (hooks, generation)
    }

    fn observers_snapshot(&self) -> Vec<Arc<dyn SubagentLifecycleObserver>> {
        self.observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub(super) fn notify_spawned(&self, child_session_id: &str) {
        for observer in self.observers_snapshot() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_spawned(child_session_id);
            }));
        }
    }

    pub(super) fn notify_completed(&self, child_session_id: &str, status: &str) {
        for observer in self.observers_snapshot() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_completed(child_session_id, status);
            }));
        }
    }

    pub(super) fn run_approval_cleanup(&self, child_session_id: &str) {
        let hooks = self
            .approval_cleanup_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for hook in hooks {
            let id = child_session_id.to_string();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || hook(&id)));
        }
        for observer in self.observers_snapshot() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_approval_cleanup(child_session_id);
            }));
        }
    }

    pub(super) fn run_kill_cleanup(&self, child_session_id: &str) {
        let hooks = self
            .kill_cleanup_hooks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for hook in hooks {
            let id = child_session_id.to_string();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || hook(&id)));
        }
        for observer in self.observers_snapshot() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                observer.on_killed(child_session_id);
            }));
        }
    }

    pub(super) fn register_active_permit(
        &self,
        child_session_id: &str,
        permit: crate::semaphore::Permit,
    ) -> ActivePermitSlot {
        let slot_id = self.permit_seq.fetch_add(1, Ordering::Relaxed);
        let slot = ActivePermitSlot::new(slot_id, permit);
        self.active_permits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(child_session_id.to_string(), slot.clone());
        slot
    }

    pub(super) fn take_active_permit_slot(
        &self,
        parent_session_id: &str,
    ) -> Option<ActivePermitSlot> {
        self.active_permits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(parent_session_id)
            .cloned()
    }

    pub(super) fn remove_active_permit(
        &self,
        child_session_id: &str,
        slot_id: u64,
    ) -> Option<crate::semaphore::Permit> {
        let slot = {
            let mut map = self
                .active_permits
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            match map.get(child_session_id) {
                Some(existing) if existing.slot_id == slot_id => map.remove(child_session_id),
                _ => None,
            }
        };
        slot.and_then(|s| s.take_permit())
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
        let ctx = loom_core::ReadonlyContext::default();
        let _ = hooks.emit(&ctx, &event).await;
    }

    pub(super) fn emit_hook_sync(&self, event: HookEvent) {
        let Some(hooks) = self.hooks() else {
            return;
        };
        let ctx = loom_core::ReadonlyContext::default();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = futures::executor::block_on(hooks.emit(&ctx, &event));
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

    pub(super) fn return_budget_for_parent(&self, parent_session_id: &str) -> ReturnBudget {
        let mut budget = self.return_budget();
        let resolver = self
            .parent_blob_store_resolver
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(resolver) = resolver
            && let Some(store) = resolver(parent_session_id)
        {
            budget.blob_store = Some(store);
        }
        let legacy_observers = self
            .parent_spill_observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let lifecycle_observers = self.observers_snapshot();
        if (!legacy_observers.is_empty() || !lifecycle_observers.is_empty())
            && let Some(store) = budget.blob_store
        {
            budget.blob_store = Some(Arc::new(SpillObservingBlobStore {
                inner: store,
                parent_session_id: parent_session_id.to_string(),
                legacy_observers,
                lifecycle_observers,
            }));
        }
        budget
    }

    fn lock_children(&self) -> std::sync::MutexGuard<'_, HashMap<String, TrackedChild>> {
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
        children: &mut HashMap<String, TrackedChild>,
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

    fn prune_children_locked(children: &mut HashMap<String, TrackedChild>) -> usize {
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
                    child.stop_mode = Some(StopMode::Interrupt);
                    child.state = ChildState::Interrupted;
                    child.phase = ChildPhase::Finished;
                    tokens.push(token);
                    child_ids.push(child_id.clone());
                }
            }
            (tokens, child_ids)
        };
        for token in tokens {
            token.cancel();
        }
        for child_id in &child_ids {
            self.run_approval_cleanup(child_id);
        }
        if let Some(jobs) = jobs {
            for child_id in child_ids {
                let guard = ChildJobGuard::new(child_id, Some(jobs.clone()));
                let _ = guard.cancel_child_jobs_sync();
            }
        }
    }

    pub(super) fn root_of_locked<'a>(
        children: &'a HashMap<String, TrackedChild>,
        session_id: &'a str,
    ) -> &'a str {
        let mut cursor = session_id;
        let mut visited = HashSet::new();
        while visited.insert(cursor) {
            match children.get(cursor) {
                Some(child) => cursor = child.parent_session_id.as_str(),
                None => return cursor,
            }
        }
        cursor
    }
}

fn is_prunable(child: &TrackedChild) -> bool {
    !child.resumable
        && matches!(
            child.state,
            ChildState::Idle
                | ChildState::Failed
                | ChildState::TimedOut
                | ChildState::Interrupted
                | ChildState::Killed
        )
        && child.cancel.is_none()
        && !child.finishing
        && child.pending_resumes.is_empty()
}

pub(super) fn state_for_result(
    result: &Result<ChildRunResult, LoomError>,
    stop_mode: Option<StopMode>,
) -> ChildState {
    if let Some(mode) = stop_mode {
        return match mode {
            StopMode::Kill => ChildState::Killed,
            StopMode::Interrupt => ChildState::Interrupted,
        };
    }
    match result {
        Ok(_) => ChildState::Idle,
        Err(error) if error.kind == ErrorKind::QuotaExhausted => ChildState::Paused {
            reason: PauseReason::QuotaExhausted,
        },
        Err(error) if error.kind == ErrorKind::ToolTimeout => ChildState::TimedOut,
        Err(error) if error.kind == ErrorKind::Cancelled => ChildState::Interrupted,
        Err(_) => ChildState::Failed,
    }
}

pub(super) fn session_killed_error(child_session_id: &str) -> LoomError {
    LoomError::new(
        ErrorKind::InvalidRequest,
        format!("child session `{child_session_id}` has been killed"),
    )
    .with_details(serde_json::json!({ "reason": "session_killed" }))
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
