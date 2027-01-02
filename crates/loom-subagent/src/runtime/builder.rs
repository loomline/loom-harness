use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, OnceLock};

use loom_artifacts::BlobStore;
use loom_core::cancellation::CancellationToken;
use loom_core::{ArtifactRef, HookRegistry};
use loom_ext_host::ScopedJobService;

use crate::budget::{ReturnBudget, RolloutBudget};
use crate::contracts::{ChildNotificationSink, SubAgentEvent, TaskSpawner};
use crate::definition::SubagentDefinition;
use crate::gate_hooks::SubagentGateHook;
use crate::runner::{ChildAgentRunner, SubagentProgress};
use crate::semaphore::Semaphore;
use crate::settings::DEFAULT_MAX_BACKGROUND_CHILDREN;

use super::{
    ChildResumeSetup, ChildSessionLauncher, ParentBlobStoreResolver, RuntimeInner,
    SubAgentEventSink, SubagentLimits, SubagentRuntime,
};

/// Cohesive lifecycle observer for a [`SubagentRuntime`].
///
/// Hosts implement only the events they care about instead of registering
/// separate ad-hoc callbacks for spawn, completion, kill, approval cleanup, and
/// parent spill grants. Every callback executes panic-isolated so an observer
/// fault never breaks child runs or suppresses sibling observers.
pub trait SubagentLifecycleObserver: Send + Sync {
    /// Called after a child session starts or resumes.
    fn on_spawned(&self, _child_session_id: &str) {}

    /// Called when a child run finishes with its terminal status string
    /// (`"idle"`, `"paused"`, `"failed"`, `"timed_out"`, `"interrupted"`,
    /// `"killed"`, or `"running"`).
    fn on_completed(&self, _child_session_id: &str, _status: &str) {}

    /// Called when a child transitions permanently to `Killed` (for example,
    /// diff capture and worktree cleanup).
    fn on_killed(&self, _child_session_id: &str) {}

    /// Called to clear pending approvals when a child is killed, interrupted,
    /// times out, fails, or shuts down.
    fn on_approval_cleanup(&self, _child_session_id: &str) {}

    /// Called whenever a descendant return or notification persists a spilled
    /// blob into a [`BlobStore`] for `parent_session_id`.
    fn on_parent_spill(&self, _parent_session_id: &str, _artifact: &ArtifactRef) {}
}

/// Borrowed event sink for foreground child runs.
pub type ForegroundEventSink<'a> = &'a (dyn Fn(SubAgentEvent) + Send + Sync);

/// Optional progress, lifecycle event, and resume setup sinks for a
/// foreground delegation.
#[derive(Default)]
pub struct ForegroundCallbacks<'a> {
    pub progress: Option<SubagentProgress>,
    pub events: Option<ForegroundEventSink<'a>>,
    pub resume_setup: Option<ChildResumeSetup>,
}

impl<'a> ForegroundCallbacks<'a> {
    pub fn new(
        progress: Option<SubagentProgress>,
        events: Option<ForegroundEventSink<'a>>,
    ) -> Self {
        Self {
            progress,
            events,
            resume_setup: None,
        }
    }

    pub fn with_progress(mut self, progress: SubagentProgress) -> Self {
        self.progress = Some(progress);
        self
    }

    pub fn with_events(mut self, events: ForegroundEventSink<'a>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_resume_setup(mut self, setup: ChildResumeSetup) -> Self {
        self.resume_setup = Some(setup);
        self
    }
}

/// Launcher and runner pair driving a foreground child delegation.
pub struct ChildExecution<'a> {
    pub launcher: &'a dyn ChildSessionLauncher,
    pub runner: &'a dyn ChildAgentRunner,
}

impl<'a> ChildExecution<'a> {
    pub fn new(launcher: &'a dyn ChildSessionLauncher, runner: &'a dyn ChildAgentRunner) -> Self {
        Self { launcher, runner }
    }
}

/// Resolved definition and depth target for a child delegation.
#[derive(Clone, Copy)]
pub struct ChildTarget<'a> {
    pub definition: &'a SubagentDefinition,
    pub depth: usize,
}

impl<'a> ChildTarget<'a> {
    pub fn new(definition: &'a SubagentDefinition, depth: usize) -> Self {
        Self { definition, depth }
    }
}

/// Progress, event, and parent notification sinks for background or resumable
/// child runs.
#[derive(Clone)]
pub struct BackgroundCallbacks {
    pub progress: Option<SubagentProgress>,
    pub events: Option<SubAgentEventSink>,
    pub notification_sink: ChildNotificationSink,
}

impl BackgroundCallbacks {
    pub fn new(notification_sink: ChildNotificationSink) -> Self {
        Self {
            progress: None,
            events: None,
            notification_sink,
        }
    }

    pub fn with_progress(mut self, progress: Option<SubagentProgress>) -> Self {
        self.progress = progress;
        self
    }

    pub fn with_events(mut self, events: Option<SubAgentEventSink>) -> Self {
        self.events = events;
        self
    }
}

/// Metadata supplied when tracking an existing child session driven by an
/// external single-owner session host.
pub struct TrackedChildMeta<'a> {
    pub parent_session_id: &'a str,
    pub definition: Option<&'a SubagentDefinition>,
    pub depth: usize,
    pub name: Option<String>,
}

impl<'a> TrackedChildMeta<'a> {
    pub fn new(
        parent_session_id: &'a str,
        definition: Option<&'a SubagentDefinition>,
        depth: usize,
        name: Option<String>,
    ) -> Self {
        Self {
            parent_session_id,
            definition,
            depth,
            name,
        }
    }
}

/// Consolidates static host configuration for constructing a
/// [`SubagentRuntime`].
pub struct SubagentRuntimeBuilder {
    limits: SubagentLimits,
    spawner: Option<Arc<dyn TaskSpawner>>,
    budget: Option<Arc<RolloutBudget>>,
    max_background_children: usize,
    extension_jobs: Option<Arc<ScopedJobService>>,
    hooks: Option<HookRegistry>,
    gate_hooks: Vec<Arc<dyn SubagentGateHook>>,
    gate_generation: u64,
    return_budget: ReturnBudget,
    parent_blob_store_resolver: Option<ParentBlobStoreResolver>,
    observers: Vec<Arc<dyn SubagentLifecycleObserver>>,
}

impl SubagentRuntimeBuilder {
    pub fn new(limits: SubagentLimits) -> Self {
        Self {
            limits,
            spawner: None,
            budget: None,
            max_background_children: DEFAULT_MAX_BACKGROUND_CHILDREN,
            extension_jobs: None,
            hooks: None,
            gate_hooks: Vec::new(),
            gate_generation: 0,
            return_budget: ReturnBudget::default(),
            parent_blob_store_resolver: None,
            observers: Vec::new(),
        }
    }

    pub fn spawner(mut self, spawner: Arc<dyn TaskSpawner>) -> Self {
        self.spawner = Some(spawner);
        self
    }

    pub fn budget(mut self, budget: Arc<RolloutBudget>) -> Self {
        self.budget = Some(budget);
        self
    }

    pub fn optional_budget(mut self, budget: Option<Arc<RolloutBudget>>) -> Self {
        self.budget = budget;
        self
    }

    pub fn max_background_children(mut self, max: usize) -> Self {
        self.max_background_children = max;
        self
    }

    pub fn extension_jobs(mut self, jobs: Arc<ScopedJobService>) -> Self {
        self.extension_jobs = Some(jobs);
        self
    }

    pub fn hooks(mut self, hooks: HookRegistry) -> Self {
        self.hooks = Some(hooks);
        self
    }

    pub fn gate_hook(mut self, hook: Arc<dyn SubagentGateHook>) -> Self {
        self.gate_hooks.push(hook);
        self
    }

    pub fn gate_generation(mut self, generation: u64) -> Self {
        self.gate_generation = generation;
        self
    }

    pub fn return_budget(mut self, budget: ReturnBudget) -> Self {
        self.return_budget = budget;
        self
    }

    pub fn return_budget_chars(mut self, max_chars: usize) -> Self {
        self.return_budget.max_chars = max_chars;
        self
    }

    pub fn blob_store(mut self, store: Arc<dyn BlobStore>) -> Self {
        self.return_budget.blob_store = Some(store);
        self
    }

    pub fn parent_blob_store_resolver(mut self, resolver: ParentBlobStoreResolver) -> Self {
        self.parent_blob_store_resolver = Some(resolver);
        self
    }

    pub fn observer(mut self, observer: Arc<dyn SubagentLifecycleObserver>) -> Self {
        self.observers.push(observer);
        self
    }

    pub fn observers(
        mut self,
        observers: impl IntoIterator<Item = Arc<dyn SubagentLifecycleObserver>>,
    ) -> Self {
        self.observers.extend(observers);
        self
    }

    pub fn build(self) -> SubagentRuntime {
        let semaphore = Semaphore::new(self.limits.max_concurrent);
        let extension_jobs = OnceLock::new();
        if let Some(jobs) = self.extension_jobs {
            let _ = extension_jobs.set(jobs);
        }
        SubagentRuntime {
            inner: Arc::new(RuntimeInner {
                limits: self.limits,
                semaphore,
                active_permits: Mutex::new(HashMap::new()),
                permit_seq: AtomicU64::new(1),
                spawner: self.spawner,
                budget: self.budget,
                extension_jobs,
                hooks: Mutex::new(self.hooks),
                gate_hooks: Mutex::new(self.gate_hooks),
                gate_generation: AtomicU64::new(self.gate_generation),
                approval_cleanup_hooks: Mutex::new(Vec::new()),
                kill_cleanup_hooks: Mutex::new(Vec::new()),
                observers: Mutex::new(self.observers),
                peer_grants: Mutex::new(HashSet::new()),
                model_switch_slots: Mutex::new(HashMap::new()),
                return_budget: Mutex::new(self.return_budget),
                parent_blob_store_resolver: Mutex::new(self.parent_blob_store_resolver),
                parent_spill_observers: Mutex::new(Vec::new()),
                children: Mutex::new(HashMap::new()),
                max_background_children: AtomicUsize::new(self.max_background_children),
                shutdown: AtomicBool::new(false),
                shutdown_cancel: CancellationToken::new(),
            }),
        }
    }
}
