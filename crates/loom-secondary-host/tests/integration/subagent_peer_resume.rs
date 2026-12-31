//! Secondary-host regression tests for Slice 2 peer messaging authorization:
//! peers with `peer_grants` and equal capabilities may not resume a target
//! from `Failed`, `TimedOut`, or `Interrupted` states; only the direct parent may.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError, PermissionMode};
use loom_subagent::{
    BackgroundCallbacks, ChildAgentRunner, ChildRunResult, ChildRunSpec, ChildSessionHandle,
    ChildSessionLauncher, ChildSessionMode, ChildSessionSpec, ChildState, ChildTarget, StopMode,
    SubagentDefinition, SubagentLimits, SubagentProgress, SubagentRuntime, TaskSpawner,
};

struct TokioSpawner;
impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: futures::future::BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

struct SeqLauncher(AtomicUsize);

#[async_trait]
impl ChildSessionLauncher for SeqLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let n = self.0.fetch_add(1, Ordering::SeqCst) + 1;
        let prefix = spec.name.as_deref().unwrap_or("child");
        Ok(ChildSessionHandle {
            child_session_id: format!("{prefix}-{n}"),
            mode: spec.mode,
        })
    }
}

struct ControllableRunner {
    fail_first: AtomicBool,
}

#[async_trait]
impl ChildAgentRunner for ControllableRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if self.fail_first.load(Ordering::SeqCst) {
            return Err(LoomError::new(ErrorKind::ToolError, "boom"));
        }
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }
}

#[tokio::test]
async fn peer_cannot_resume_interrupted_or_failed_child_but_direct_parent_can() {
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(4, 5).with_max_depth(2),
        Arc::new(TokioSpawner),
    ));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let sink = Arc::new(move |n| {
        let _ = tx.send(n);
    });
    let launcher = Arc::new(SeqLauncher(AtomicUsize::new(0)));
    let def = SubagentDefinition::named("worker")
        .with_read_only(false)
        .with_permission_mode(PermissionMode::new("default"));

    let sender = runtime
        .delegate_background(
            launcher.clone(),
            Arc::new(ControllableRunner {
                fail_first: AtomicBool::new(false),
            }),
            ChildSessionSpec::new("root", ChildSessionMode::Fresh).with_name("sender"),
            "run",
            ChildTarget::new(&def, 1),
            BackgroundCallbacks::new(sink.clone()),
        )
        .await
        .unwrap();
    let interrupted_target = runtime
        .delegate_background(
            launcher.clone(),
            Arc::new(ControllableRunner {
                fail_first: AtomicBool::new(false),
            }),
            ChildSessionSpec::new("root", ChildSessionMode::Fresh).with_name("interrupted"),
            "run",
            ChildTarget::new(&def, 1),
            BackgroundCallbacks::new(sink.clone()),
        )
        .await
        .unwrap();
    let failed_target = runtime
        .delegate_background(
            launcher,
            Arc::new(ControllableRunner {
                fail_first: AtomicBool::new(true),
            }),
            ChildSessionSpec::new("root", ChildSessionMode::Fresh).with_name("failed"),
            "run",
            ChildTarget::new(&def, 1),
            BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        runtime
            .child_status(&failed_target.child_session_id)
            .unwrap()
            .state,
        ChildState::Failed
    );

    runtime
        .stop_subtree_with_mode(&interrupted_target.child_session_id, StopMode::Interrupt)
        .unwrap();
    assert_eq!(
        runtime
            .child_status(&interrupted_target.child_session_id)
            .unwrap()
            .state,
        ChildState::Interrupted
    );

    runtime
        .grant_peer_messaging(
            "root",
            &sender.child_session_id,
            &interrupted_target.child_session_id,
        )
        .unwrap();
    runtime
        .grant_peer_messaging(
            "root",
            &sender.child_session_id,
            &failed_target.child_session_id,
        )
        .unwrap();

    let err_interrupted = runtime
        .authorize_message(
            &sender.child_session_id,
            &interrupted_target.child_session_id,
        )
        .unwrap_err();
    assert_eq!(err_interrupted.kind, ErrorKind::Permission);
    assert!(
        err_interrupted
            .message
            .contains("only the direct parent may resume child"),
        "{}",
        err_interrupted.message
    );
    let err_failed = runtime
        .authorize_message(&sender.child_session_id, &failed_target.child_session_id)
        .unwrap_err();
    assert_eq!(err_failed.kind, ErrorKind::Permission);
    assert!(
        err_failed
            .message
            .contains("only the direct parent may resume child"),
        "{}",
        err_failed.message
    );

    // Direct parent remains allowed to resume both Interrupted and Failed children.
    assert!(
        runtime
            .authorize_message("root", &interrupted_target.child_session_id)
            .is_ok()
    );
    assert!(
        runtime
            .authorize_message("root", &failed_target.child_session_id)
            .is_ok()
    );
    runtime.shutdown();
}
