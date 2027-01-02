use std::sync::Arc;
use std::sync::atomic::Ordering;

use async_trait::async_trait;

use loom_core::cancellation::CancellationToken;
use loom_core::error::{ErrorKind, LoomError};

use crate::contracts::{
    ChildNotification, ChildNotificationSink, ChildSessionHandle, ChildSessionLauncher,
    ChildSessionMode, ChildSessionSpec, ChildState,
};
use crate::runner::{ChildAgentRunner, ChildRunResult, ChildRunSpec, SubagentProgress};

use super::{ChildResumeSetup, SubagentLimits, SubagentRuntime};

struct DummyRunner;

#[async_trait]
impl ChildAgentRunner for DummyRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        unreachable!("unit tests never execute child runs")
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

fn setup() -> ChildResumeSetup {
    let sink: ChildNotificationSink = Arc::new(|_: ChildNotification| {});
    ChildResumeSetup {
        spec: ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh),
        runner: Arc::new(DummyRunner),
        launcher: Arc::new(DummyLauncher),
        notification_sink: sink,
        events: None,
        progress: None,
        max_turns: 5,
        timeout_ms: None,
    }
}

#[test]
fn insert_resumable_child_rechecks_shutdown_under_children_lock() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let setup = setup();
    runtime.inner.shutdown.store(true, Ordering::SeqCst);
    let error = runtime
        .insert_resumable_child("child-1", setup.clone())
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert!(runtime.child_status("child-1").is_none());

    runtime.inner.shutdown.store(false, Ordering::SeqCst);
    runtime
        .insert_resumable_child("child-1", setup.clone())
        .unwrap();
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
    let duplicate = runtime
        .insert_resumable_child("child-1", setup)
        .unwrap_err();
    assert_eq!(duplicate.kind, ErrorKind::InvalidRequest);
    assert!(duplicate.message.contains("already tracked"));
}

#[test]
fn prepare_send_action_rechecks_shutdown_under_children_lock() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    runtime.insert_resumable_child("child-1", setup()).unwrap();
    runtime.inner.shutdown.store(true, Ordering::SeqCst);
    let error = match runtime.prepare_send_action("child-1", "hi") {
        Ok(_) => panic!("expected shutdown rejection"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);

    runtime.inner.shutdown.store(false, Ordering::SeqCst);
    let error = match runtime.prepare_send_action("child-1", "hi") {
        Ok(_) => panic!("expected missing spawner rejection"),
        Err(error) => error,
    };
    assert_eq!(error.kind, ErrorKind::Internal);
    assert!(error.message.contains("task spawner"), "{}", error.message);
}
