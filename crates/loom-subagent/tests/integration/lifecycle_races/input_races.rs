use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::oneshot;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildNotification, ChildNotificationSink, ChildRunResult, ChildRunSpec,
    ChildSessionMode, ChildState, SendInputOutcome, SubAgentEvent, SubAgentEventSink,
    SubagentDefinition, SubagentLimits, SubagentProgress, SubagentRuntime,
};

use super::support::{
    DoneSignal, ScriptedRunner, SignalingSpawner, TestLauncher, completed, event_channel,
    event_recorder, fresh_spec, notification_channel, recv_event, runtime_with,
};

struct RaceRunner {
    gate_tx: Mutex<Option<oneshot::Sender<()>>>,
    gate_rx: Mutex<Option<oneshot::Receiver<()>>>,
    entered_tx: Mutex<Option<UnboundedSender<()>>>,
    done: Arc<DoneSignal>,
    steer_calls: AtomicUsize,
}

impl RaceRunner {
    fn new(done: Arc<DoneSignal>, entered_tx: UnboundedSender<()>) -> Self {
        let (gate_tx, gate_rx) = oneshot::channel();
        Self {
            gate_tx: Mutex::new(Some(gate_tx)),
            gate_rx: Mutex::new(Some(gate_rx)),
            entered_tx: Mutex::new(Some(entered_tx)),
            done,
            steer_calls: AtomicUsize::new(0),
        }
    }
}

#[async_trait]
impl ChildAgentRunner for RaceRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if let Some(tx) = self.entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let gate = self.gate_rx.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(completed("first"))
    }

    async fn resume_child(
        &self,
        spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        Ok(completed(&format!("resumed:{}", spec.prompt)))
    }

    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        self.steer_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(tx) = self.gate_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        self.done.wait_for(1);
        Ok(false)
    }
}

#[test]
fn send_input_falls_back_to_resume_when_steer_races_completion() {
    let done = DoneSignal::new();
    let runtime = SubagentRuntime::with_spawner(
        SubagentLimits::new(1, 5),
        Arc::new(SignalingSpawner { done: done.clone() }),
    );
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(RaceRunner::new(done.clone(), entered_tx));
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    futures::executor::block_on(runtime.delegate_background(
        launcher.clone(),
        runner.clone(),
        fresh_spec(),
        "first",
        loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
        loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
    ))
    .unwrap();
    futures::executor::block_on(entered_rx.recv()).unwrap();

    let outcome = runtime.send_input_with_outcome("child-1", "late").unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    assert_eq!(runner.steer_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        futures::executor::block_on(notifications.recv())
            .unwrap()
            .text,
        "first"
    );
    assert_eq!(
        futures::executor::block_on(notifications.recv())
            .unwrap()
            .text,
        "resumed:late"
    );
    done.wait_for(2);
    assert_eq!(launcher.spawns(), 1);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("first".to_string())),
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("resumed:late".to_string())),
        ]
    );
}

struct PanicSteerRunner;

#[async_trait]
impl ChildAgentRunner for PanicSteerRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }

    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        panic!("steer exploded");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn steer_child_panic_becomes_internal_error_without_unwinding() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(PanicSteerRunner);
    let (_notifications, sink) = notification_channel();

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "run",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    let error = runtime.send_input("child-1", "hi").unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert!(error.message.contains("panicked"), "{}", error.message);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );
}

#[test]
fn send_input_refuses_resume_while_finishing_until_notification_published() {
    let done = DoneSignal::new();
    let runtime = SubagentRuntime::with_spawner(
        SubagentLimits::new(1, 5),
        Arc::new(SignalingSpawner { done: done.clone() }),
    );
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("first")),
        Ok(completed("resumed")),
    ));
    let (events, event_sink) = event_recorder();
    let (notif_tx, mut notif_rx) = unbounded_channel::<ChildNotification>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let block_first = Arc::new(AtomicBool::new(true));
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        let first = block_first.swap(false, Ordering::SeqCst);
        let _ = notif_tx.send(notification);
        if first {
            let _ = release_rx.lock().unwrap().recv();
        }
    });

    futures::executor::block_on(runtime.delegate_background(
        launcher,
        runner.clone(),
        fresh_spec(),
        "first",
        loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
        loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
    ))
    .unwrap();
    let first = futures::executor::block_on(notif_rx.recv()).unwrap();
    assert_eq!(first.text, "first");

    let error = runtime.send_input("child-1", "too early").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("still stopping"),
        "{}",
        error.message
    );

    release_tx.send(()).unwrap();
    done.wait_for(1);

    let outcome = runtime
        .send_input_with_outcome("child-1", "resume now")
        .unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    let second = futures::executor::block_on(notif_rx.recv()).unwrap();
    assert_eq!(second.text, "resumed");
    done.wait_for(2);
    assert_eq!(runner.resume_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("first".to_string())),
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("resumed".to_string())),
        ]
    );
}

struct IgnoresCancelRunner {
    entered_tx: Mutex<Option<UnboundedSender<()>>>,
    gate: Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait]
impl ChildAgentRunner for IgnoresCancelRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if let Some(tx) = self.entered_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        let gate = self.gate.lock().unwrap().take();
        if let Some(gate) = gate {
            let _ = gate.await;
        }
        Ok(completed("finished after stop"))
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stopped_run_returning_ok_emits_failed_and_suppresses_notification() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let (gate_tx, gate_rx) = oneshot::channel();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(IgnoresCancelRunner {
        entered_tx: Mutex::new(Some(entered_tx)),
        gate: Mutex::new(Some(gate_rx)),
    });
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "run",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );

    runtime.stop_child("child-1").unwrap();
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
    gate_tx.send(()).unwrap();

    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed {
            child_session_id,
            error,
        } => {
            assert_eq!(child_session_id, "child-1");
            assert!(error.contains("cancel"), "{error}");
        }
        other => panic!("expected failed event, got {other:?}"),
    }
    tokio::task::yield_now().await;
    assert!(notifications.try_recv().is_err());
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
}

#[tokio::test(flavor = "current_thread")]
async fn stop_from_completed_event_sink_is_rejected_and_completion_publishes() {
    let runtime = Arc::new(runtime_with(SubagentLimits::new(1, 5)));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("first")),
        Ok(completed("resumed")),
    ));
    let (mut notifications, sink) = notification_channel();
    let events = Arc::new(Mutex::new(Vec::new()));
    let stop_result = Arc::new(Mutex::new(None));
    let recorded = events.clone();
    let stop_slot = stop_result.clone();
    let sink_runtime = runtime.clone();
    let event_sink: SubAgentEventSink = Arc::new(move |event| {
        if matches!(event, SubAgentEvent::Completed { .. }) {
            *stop_slot.lock().unwrap() = Some(sink_runtime.stop_child("child-1"));
        }
        recorded.lock().unwrap().push(event);
    });
    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "first",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    let notification = notifications.recv().await.unwrap();
    assert_eq!(notification.text, "first");
    let error = stop_result
        .lock()
        .unwrap()
        .take()
        .unwrap()
        .expect_err("completion decision must make stop fail");
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("not running"), "{}", error.message);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("first".to_string())),
        ]
    );
}

#[test]
fn queue_input_during_finishing_queues_and_resumes_after_publication() {
    let done = DoneSignal::new();
    let runtime = SubagentRuntime::with_spawner(
        SubagentLimits::new(1, 5),
        Arc::new(SignalingSpawner { done: done.clone() }),
    );
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("first")),
        Ok(completed("woken-after-finish")),
    ));
    let (_events, event_sink) = event_recorder();
    let (notif_tx, mut notif_rx) = unbounded_channel::<ChildNotification>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Mutex::new(release_rx);
    let block_first = Arc::new(AtomicBool::new(true));
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        let first = block_first.swap(false, Ordering::SeqCst);
        let _ = notif_tx.send(notification);
        if first {
            let _ = release_rx.lock().unwrap().recv();
        }
    });

    futures::executor::block_on(runtime.delegate_background(
        launcher,
        runner,
        fresh_spec(),
        "first",
        loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
        loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
    ))
    .unwrap();
    let first = futures::executor::block_on(notif_rx.recv()).unwrap();
    assert_eq!(first.text, "first");

    let outcome = runtime
        .queue_input_with_outcome("child-1", "wake task")
        .expect("queue_input during finishing must queue instead of failing");
    assert_eq!(outcome, SendInputOutcome::Queued);

    release_tx.send(()).unwrap();
    let second = futures::executor::block_on(notif_rx.recv()).unwrap();
    assert_eq!(second.text, "woken-after-finish");
    done.wait_for(2);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );
}

#[tokio::test]
async fn dropping_delegate_background_during_spawned_hook_does_not_wedge_child_running() {
    struct PendingSpawnedHook {
        entered_tx: Mutex<Option<oneshot::Sender<()>>>,
        release_rx: Mutex<Option<oneshot::Receiver<()>>>,
    }

    #[async_trait]
    impl loom_core::Hook for PendingSpawnedHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &loom_core::HookEvent,
        ) -> Result<(), LoomError> {
            if matches!(event, loom_core::HookEvent::SubagentSpawned { .. }) {
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let rx = self.release_rx.lock().unwrap().take();
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
            }
            Ok(())
        }
    }

    let (entered_tx, entered_rx) = oneshot::channel();
    let (_release_tx, release_rx) = oneshot::channel();
    let mut hooks = loom_core::HookRegistry::new();
    hooks.add(Arc::new(PendingSpawnedHook {
        entered_tx: Mutex::new(Some(entered_tx)),
        release_rx: Mutex::new(Some(release_rx)),
    }));
    let done = DoneSignal::new();
    let runtime = SubagentRuntime::with_spawner(
        SubagentLimits::new(1, 5),
        Arc::new(SignalingSpawner { done }),
    )
    .with_hooks(hooks);
    let launcher = Arc::new(TestLauncher::new("child-hook"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("never")),
        Ok(completed("never")),
    ));
    let (_notifications, sink) = notification_channel();
    let target_def = SubagentDefinition::named("subagent");

    let mut delegate_fut = Box::pin(runtime.delegate_background(
        launcher,
        runner,
        fresh_spec(),
        "first",
        loom_subagent::ChildTarget::new(&target_def, 1),
        loom_subagent::BackgroundCallbacks::new(sink),
    ));
    tokio::select! {
        _ = &mut delegate_fut => panic!("delegate_background should wait on pending hook"),
        _ = entered_rx => {}
    }
    // Dropping delegate_fut while SubagentSpawned is pending must unwind cleanly.
    drop(delegate_fut);

    let status = runtime
        .child_status("child-hook")
        .expect("child should still be tracked after rollback");
    assert_ne!(
        status.state,
        ChildState::Running,
        "child must not stay wedged in Running after cancelling during SubagentSpawned hook"
    );
}
