use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use async_trait::async_trait;

use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};

use crate::contracts::{
    ChildNotification, ChildNotificationSink, ChildPhase, ChildSessionHandle, ChildSessionLauncher,
    ChildSessionMode, ChildSessionSpec, ChildState, SubAgentEvent,
};
use crate::messaging::ChildCapabilityProfile;
use crate::runner::{
    ChildAgentRunner, ChildFinalizeContext, ChildRunEndKind, ChildRunResult, ChildRunSpec,
    SubagentProgress,
};
use crate::runtime::{
    ChildResumeSetup, SubAgentEventSink, SubagentLimits, SubagentRuntime, TrackedChild,
};

use super::BackgroundRun;

type FinalizeLog = Arc<Mutex<Vec<(String, ChildRunEndKind, bool)>>>;

struct FinalizeRecorder {
    log: FinalizeLog,
}

#[async_trait]
impl ChildAgentRunner for FinalizeRecorder {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        unreachable!("unit tests call finish directly")
    }

    fn finalize_child(&self, context: ChildFinalizeContext<'_>) -> Option<String> {
        self.log.lock().unwrap().push((
            context.child_session_id.to_string(),
            context.kind,
            context.result.is_some(),
        ));
        Some("stale diff".to_string())
    }
}

struct DummyLauncher;

#[async_trait]
impl ChildSessionLauncher for DummyLauncher {
    async fn spawn_child(&self, _spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        unreachable!("unit tests never launch child sessions")
    }

    async fn abort_child(&self, _child_session_id: &str) -> Result<(), LoomError> {
        Ok(())
    }
}

struct Counters {
    events: AtomicUsize,
    notifications: AtomicUsize,
}

fn setup(log: FinalizeLog, counters: Arc<Counters>) -> ChildResumeSetup {
    let event_counters = counters.clone();
    let events: SubAgentEventSink = Arc::new(move |_: SubAgentEvent| {
        event_counters.events.fetch_add(1, Ordering::SeqCst);
    });
    let notification_counters = counters;
    let sink: ChildNotificationSink = Arc::new(move |_: ChildNotification| {
        notification_counters
            .notifications
            .fetch_add(1, Ordering::SeqCst);
    });
    ChildResumeSetup {
        spec: ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh).with_name("worker"),
        runner: Arc::new(FinalizeRecorder { log }),
        launcher: Arc::new(DummyLauncher),
        notification_sink: sink,
        events: Some(events),
        progress: None,
        max_turns: 5,
        timeout_ms: None,
    }
}

#[test]
fn unknown_completion_is_silent_but_finalizes_once() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let log: FinalizeLog = Arc::new(Mutex::new(Vec::new()));
    let counters = Arc::new(Counters {
        events: AtomicUsize::new(0),
        notifications: AtomicUsize::new(0),
    });
    let setup = setup(log.clone(), counters.clone());
    let run = BackgroundRun::new(runtime.inner.clone(), "ghost".to_string(), 1, setup, None);
    run.finish(Ok(ChildRunResult::new("late")));

    assert_eq!(counters.events.load(Ordering::SeqCst), 0);
    assert_eq!(counters.notifications.load(Ordering::SeqCst), 0);
    assert!(runtime.child_status("ghost").is_none());
    assert_eq!(
        *log.lock().unwrap(),
        vec![("ghost".to_string(), ChildRunEndKind::Completed, true)]
    );
}

#[test]
fn stale_run_id_completion_is_silent_and_leaves_tracked_child_untouched() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let log: FinalizeLog = Arc::new(Mutex::new(Vec::new()));
    let counters = Arc::new(Counters {
        events: AtomicUsize::new(0),
        notifications: AtomicUsize::new(0),
    });
    let setup = setup(log.clone(), counters.clone());
    runtime.inner.lock_children().insert(
        "child-1".to_string(),
        TrackedChild {
            state: ChildState::Running,
            phase: ChildPhase::Running,
            parent_session_id: "parent".to_string(),
            definition_name: None,
            depth: 1,
            name: None,
            capability: ChildCapabilityProfile::default(),
            run_id: 2,
            run_seq: 2,
            stop_requested: false,
            stop_mode: None,
            finishing: false,
            cancel: None,
            setup: Some(setup.clone()),
            pending_resumes: Default::default(),
            resumable: false,
        },
    );
    let run = BackgroundRun::new(runtime.inner.clone(), "child-1".to_string(), 1, setup, None);
    run.finish(Err(LoomError::new(ErrorKind::ToolTimeout, "late timeout")));

    assert_eq!(counters.events.load(Ordering::SeqCst), 0);
    assert_eq!(counters.notifications.load(Ordering::SeqCst), 0);
    let status = runtime.child_status("child-1").unwrap();
    assert_eq!(status.state, ChildState::Running);
    let children = runtime.inner.lock_children();
    let child = children.get("child-1").unwrap();
    assert_eq!(child.run_id, 2);
    assert!(!child.finishing);
    drop(children);
    assert_eq!(
        *log.lock().unwrap(),
        vec![("child-1".to_string(), ChildRunEndKind::TimedOut, false)]
    );
}

struct LockProbeRunner {
    runtime: Weak<SubagentRuntime>,
    lock_free: Arc<AtomicBool>,
}

#[async_trait]
impl ChildAgentRunner for LockProbeRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        unreachable!("unit tests call finish directly")
    }

    fn finalize_child(&self, _context: ChildFinalizeContext<'_>) -> Option<String> {
        if let Some(runtime) = self.runtime.upgrade() {
            self.lock_free
                .store(runtime.inner.children.try_lock().is_ok(), Ordering::SeqCst);
        }
        None
    }
}

#[test]
fn stale_completion_runs_finalizer_outside_children_lock() {
    let runtime = Arc::new(SubagentRuntime::new(SubagentLimits::new(1, 5)));
    let lock_free = Arc::new(AtomicBool::new(false));
    let sink: ChildNotificationSink = Arc::new(|_: ChildNotification| {});
    let setup = ChildResumeSetup {
        spec: ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh).with_name("worker"),
        runner: Arc::new(LockProbeRunner {
            runtime: Arc::downgrade(&runtime),
            lock_free: lock_free.clone(),
        }),
        launcher: Arc::new(DummyLauncher),
        notification_sink: sink,
        events: None,
        progress: None,
        max_turns: 5,
        timeout_ms: None,
    };
    let run = BackgroundRun::new(runtime.inner.clone(), "ghost".to_string(), 1, setup, None);
    run.finish(Ok(ChildRunResult::new("late")));
    assert!(
        lock_free.load(Ordering::SeqCst),
        "finalizer must run outside the children lock"
    );
}
