use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildNotification, ChildNotificationSink, ChildRunResult, ChildRunSpec,
    ChildSessionHandle, ChildSessionLauncher, ChildSessionMode, ChildSessionSpec, SubAgentEvent,
    SubAgentEventSink, SubagentDefinition, SubagentLimits, SubagentProgress, SubagentRuntime,
    TaskSpawner,
};

struct TokioSpawner;

impl TaskSpawner for TokioSpawner {
    fn spawn(&self, future: BoxFuture<'static, ()>) {
        tokio::spawn(future);
    }
}

struct StubLauncher {
    spawns: AtomicUsize,
}

impl StubLauncher {
    fn new() -> Self {
        Self {
            spawns: AtomicUsize::new(0),
        }
    }

    fn spawns(&self) -> usize {
        self.spawns.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ChildSessionLauncher for StubLauncher {
    async fn spawn_child(&self, spec: ChildSessionSpec) -> Result<ChildSessionHandle, LoomError> {
        let index = self.spawns.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(ChildSessionHandle {
            child_session_id: format!("child-{index}"),
            mode: spec.mode,
        })
    }
}

fn fresh_spec() -> ChildSessionSpec {
    ChildSessionSpec::new("parent-1", ChildSessionMode::Fresh).with_name("worker")
}

fn completed(text: &str) -> ChildRunResult {
    ChildRunResult::new(text)
}

fn notification_channel() -> (UnboundedReceiver<ChildNotification>, ChildNotificationSink) {
    let (tx, rx) = unbounded_channel();
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        let _ = tx.send(notification);
    });
    (rx, sink)
}

struct RecordingRunner {
    calls: AtomicUsize,
}

impl RecordingRunner {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }

    fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl ChildAgentRunner for RecordingRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(completed("ok"))
    }
}

fn assert_zero_limit_error(error: &LoomError, limit: &str) {
    assert_eq!(error.kind, ErrorKind::Config);
    assert!(error.message.contains(limit), "{}", error.message);
}

#[tokio::test(flavor = "current_thread")]
async fn zero_limits_fail_closed_before_spawning_or_acquiring() {
    let cases = [
        (SubagentLimits::new(0, 5), "max_concurrent"),
        (SubagentLimits::new(1, 0), "max_turns"),
        (SubagentLimits::new(1, 5).with_max_depth(0), "max_depth"),
    ];
    for (limits, field) in cases {
        let runtime = SubagentRuntime::with_spawner(limits, Arc::new(TokioSpawner));
        let launcher = StubLauncher::new();
        let runner = RecordingRunner::new();
        let error = runtime
            .delegate(
                &launcher,
                &runner,
                fresh_spec(),
                "foreground",
                CancellationToken::new(),
                loom_subagent::ForegroundCallbacks::default(),
            )
            .await
            .unwrap_err();
        assert_zero_limit_error(&error, field);
        assert_eq!(launcher.spawns(), 0);
        assert_eq!(runner.calls(), 0);

        let (mut notifications, sink) = notification_channel();
        let error = runtime
            .delegate_background(
                Arc::new(StubLauncher::new()),
                Arc::new(RecordingRunner::new()),
                fresh_spec(),
                "background",
                loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
                loom_subagent::BackgroundCallbacks::new(sink),
            )
            .await
            .unwrap_err();
        assert_zero_limit_error(&error, field);
        assert!(notifications.try_recv().is_err());

        let error = runtime
            .register_resumable_child(
                "child-1",
                fresh_spec(),
                Arc::new(StubLauncher::new()),
                Arc::new(RecordingRunner::new()),
                loom_subagent::BackgroundCallbacks::new(Arc::new(|_| {})),
            )
            .unwrap_err();
        assert_zero_limit_error(&error, field);
        assert!(runtime.child_status("child-1").is_none());

        let error = runtime.send_input("child-1", "input").unwrap_err();
        assert_zero_limit_error(&error, field);
    }
}

#[test]
fn limits_store_zero_values_as_given() {
    let zeros = SubagentLimits::new(0, 0);
    assert_eq!(zeros.max_concurrent, 0);
    assert_eq!(zeros.max_turns, 0);
    assert_eq!(zeros.max_depth, 10);
    assert_eq!(SubagentLimits::new(2, 3).with_max_depth(0).max_depth, 0);
    let runtime = SubagentRuntime::new(SubagentLimits {
        max_concurrent: 0,
        max_turns: 0,
        max_depth: 0,
    });
    assert_eq!(
        *runtime.limits(),
        SubagentLimits {
            max_concurrent: 0,
            max_turns: 0,
            max_depth: 0,
        }
    );
}

#[tokio::test(flavor = "current_thread")]
async fn depth_zero_is_rejected_everywhere_before_work() {
    let runtime = SubagentRuntime::with_spawner(
        SubagentLimits::new(2, 5).with_max_depth(2),
        Arc::new(TokioSpawner),
    );

    let launcher = StubLauncher::new();
    let runner = RecordingRunner::new();
    let error = runtime
        .delegate_with_definition(
            loom_subagent::ChildExecution::new(&launcher, &runner),
            fresh_spec(),
            "foreground",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 0),
            CancellationToken::new(),
            loom_subagent::ForegroundCallbacks::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("depth"), "{}", error.message);
    assert_eq!(launcher.spawns(), 0);
    assert_eq!(runner.calls(), 0);

    let error = runtime
        .delegate_with_depth(
            loom_subagent::ChildExecution::new(&launcher, &runner),
            fresh_spec(),
            "foreground",
            0,
            CancellationToken::new(),
            loom_subagent::ForegroundCallbacks::default(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("depth"), "{}", error.message);
    assert_eq!(launcher.spawns(), 0);

    let bg_launcher = Arc::new(StubLauncher::new());
    let (mut notifications, sink) = notification_channel();
    let error = runtime
        .delegate_background(
            bg_launcher.clone(),
            Arc::new(RecordingRunner::new()),
            fresh_spec(),
            "background",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 0),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("depth"), "{}", error.message);
    assert_eq!(bg_launcher.spawns(), 0);
    assert!(notifications.try_recv().is_err());

    let error = runtime
        .register_resumable_child(
            "child-zero",
            fresh_spec().with_depth(0),
            Arc::new(StubLauncher::new()),
            Arc::new(RecordingRunner::new()),
            loom_subagent::BackgroundCallbacks::new(Arc::new(|_| {})),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("depth"), "{}", error.message);
    assert!(runtime.child_status("child-zero").is_none());
}

struct PendingDropRunner {
    dropped: Arc<AtomicBool>,
    entered: Mutex<Option<UnboundedSender<()>>>,
}

#[async_trait]
impl ChildAgentRunner for PendingDropRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        struct DropGuard(Arc<AtomicBool>);
        impl Drop for DropGuard {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _guard = DropGuard(self.dropped.clone());
        if let Some(tx) = self.entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        futures::future::pending::<()>().await;
        unreachable!()
    }
}

struct ProbeRunner {
    dropped: Arc<AtomicBool>,
    observed: Option<UnboundedSender<bool>>,
}

#[async_trait]
impl ChildAgentRunner for ProbeRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if let Some(tx) = &self.observed {
            let _ = tx.send(self.dropped.load(Ordering::SeqCst));
        }
        Ok(completed("next"))
    }

    async fn resume_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if let Some(tx) = &self.observed {
            let _ = tx.send(self.dropped.load(Ordering::SeqCst));
        }
        Ok(completed("next"))
    }

    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        Ok(false)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn foreground_timeout_drops_runner_future_before_events_and_permit_release() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let launcher = StubLauncher::new();
    let dropped = Arc::new(AtomicBool::new(false));
    let slow = PendingDropRunner {
        dropped: dropped.clone(),
        entered: Mutex::new(None),
    };
    let (probe_tx, mut probe_rx) = unbounded_channel();
    let probe = ProbeRunner {
        dropped: dropped.clone(),
        observed: Some(probe_tx),
    };
    let observations = Arc::new(Mutex::new(Vec::<(SubAgentEvent, bool)>::new()));
    let recorded = observations.clone();
    let sink = move |event: SubAgentEvent| {
        let dropped = dropped.load(Ordering::SeqCst);
        recorded.lock().unwrap().push((event, dropped));
    };
    let slow_definition = SubagentDefinition::named("slow").with_timeout_ms(20);

    let first = runtime.delegate_with_definition(
        loom_subagent::ChildExecution::new(&launcher, &slow),
        fresh_spec(),
        "slow",
        loom_subagent::ChildTarget::new(&slow_definition, 1),
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::new(None, Some(&sink)),
    );
    let second = runtime.delegate(
        &launcher,
        &probe,
        fresh_spec(),
        "next",
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::default(),
    );
    let (first_result, second_result) = tokio::time::timeout(Duration::from_secs(2), async {
        futures::join!(first, second)
    })
    .await
    .unwrap();
    let error = first_result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::ToolTimeout);
    assert_eq!(second_result.unwrap().result.final_text, "next");
    assert!(
        probe_rx.try_recv().unwrap_or(false),
        "second waiter must acquire the permit only after the timed-out future was dropped"
    );
    let observations = observations.lock().unwrap();
    let failed_dropped = observations
        .iter()
        .find_map(|(event, dropped)| match event {
            SubAgentEvent::Failed { .. } => Some(*dropped),
            _ => None,
        })
        .expect("missing failed event");
    assert!(
        failed_dropped,
        "terminal event must observe the dropped runner future"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn background_timeout_drops_runner_future_before_events_notification_and_permit() {
    let runtime = SubagentRuntime::with_spawner(SubagentLimits::new(1, 5), Arc::new(TokioSpawner));
    let launcher = Arc::new(StubLauncher::new());
    let dropped = Arc::new(AtomicBool::new(false));
    let slow = Arc::new(PendingDropRunner {
        dropped: dropped.clone(),
        entered: Mutex::new(None),
    });
    let (probe_tx, mut probe_rx) = unbounded_channel();
    let probe = Arc::new(ProbeRunner {
        dropped: dropped.clone(),
        observed: Some(probe_tx),
    });
    let (notif_tx, mut notif_rx) = unbounded_channel();
    let observed_dropped = dropped.clone();
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        let flag = observed_dropped.load(Ordering::SeqCst);
        let _ = notif_tx.send((notification, flag));
    });
    let observations = Arc::new(Mutex::new(Vec::<(SubAgentEvent, bool)>::new()));
    let recorded = observations.clone();
    let event_dropped = dropped.clone();
    let event_sink: SubAgentEventSink = Arc::new(move |event| {
        let flag = event_dropped.load(Ordering::SeqCst);
        recorded.lock().unwrap().push((event, flag));
    });
    let slow_definition = SubagentDefinition::named("slow").with_timeout_ms(20);

    let first = runtime
        .delegate_background(
            launcher.clone(),
            slow,
            fresh_spec(),
            "slow",
            loom_subagent::ChildTarget::new(&slow_definition, 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone()).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    assert_eq!(first.child_session_id, "child-1");

    let default_definition = SubagentDefinition::named("subagent");
    let second = runtime.delegate_background(
        launcher.clone(),
        probe,
        fresh_spec(),
        "next",
        loom_subagent::ChildTarget::new(&default_definition, 1),
        loom_subagent::BackgroundCallbacks::new(sink),
    );
    let second = tokio::time::timeout(Duration::from_secs(2), second)
        .await
        .expect("second delegation must acquire the permit after timeout")
        .unwrap();
    assert_eq!(second.child_session_id, "child-2");

    let (notification, notification_dropped) =
        tokio::time::timeout(Duration::from_secs(2), notif_rx.recv())
            .await
            .unwrap()
            .unwrap();
    assert_eq!(notification.child_session_id, "child-1");
    assert!(
        notification_dropped,
        "notification must observe the dropped runner future"
    );
    let probe_dropped = tokio::time::timeout(Duration::from_secs(2), probe_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        probe_dropped,
        "next child must acquire the permit only after the timed-out future was dropped"
    );
    let observations = observations.lock().unwrap();
    let failed_dropped = observations
        .iter()
        .find_map(|(event, dropped)| match event {
            SubAgentEvent::Failed {
                child_session_id, ..
            } if child_session_id == "child-1" => Some(*dropped),
            _ => None,
        })
        .expect("missing failed event");
    assert!(
        failed_dropped,
        "terminal event must observe the dropped runner future"
    );
}
