use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildRunResult, ChildRunSpec, ChildSessionMode, ChildState, SendInputOutcome,
    SubAgentEvent, SubagentDefinition, SubagentLimits, SubagentProgress, SubagentRuntime,
};

use super::support::{
    ScriptedRunner, TestLauncher, WaitingRunner, completed, event_channel, event_recorder,
    fresh_spec, notification_channel, recv_event, runtime_with,
};

struct ResumeCancelRunner {
    resume_entered: Mutex<Option<UnboundedSender<()>>>,
    resume_calls: AtomicUsize,
}

#[async_trait]
impl ChildAgentRunner for ResumeCancelRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        Ok(completed("first"))
    }

    async fn resume_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        self.resume_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(tx) = self.resume_entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_during_resumed_run_cancels_it_silently() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(ResumeCancelRunner {
        resume_entered: Mutex::new(Some(entered_tx)),
        resume_calls: AtomicUsize::new(0),
    });
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    runtime
        .delegate_background(
            launcher,
            runner.clone(),
            fresh_spec(),
            "first",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    let first = notifications.recv().await.unwrap();
    assert_eq!(first.text, "first");

    let outcome = runtime
        .send_input_with_outcome("child-1", "resume")
        .unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
        .await
        .unwrap()
        .unwrap();
    runtime.shutdown();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if events.lock().unwrap().len() >= 4 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("shutdown must cancel the resumed run");
    assert_eq!(runner.resume_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
    assert!(notifications.try_recv().is_err());
    let recorded = events.lock().unwrap();
    assert_eq!(
        recorded[2],
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );
    match &recorded[3] {
        SubAgentEvent::Failed { error, .. } => assert!(error.contains("cancel"), "{error}"),
        other => panic!("expected failed event, got {other:?}"),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_wakes_resumed_run_waiting_on_semaphore() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher_one = Arc::new(TestLauncher::new("child-1"));
    let launcher_two = Arc::new(TestLauncher::new("child-2"));
    let launcher_three = Arc::new(TestLauncher::new("child-3"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("first")),
        Ok(completed("resumed")),
    ));
    let waiting = Arc::new(WaitingRunner);
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();

    runtime
        .delegate_background(
            launcher_one.clone(),
            runner.clone(),
            fresh_spec(),
            "first",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::completed("child-1", Some("first".to_string()))
    );
    assert_eq!(notifications.recv().await.unwrap().text, "first");

    let (_n2, sink2) = notification_channel();
    runtime
        .delegate_background(
            launcher_two,
            waiting.clone(),
            fresh_spec(),
            "hold one",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink2),
        )
        .await
        .unwrap();
    let (_n3, sink3) = notification_channel();
    runtime
        .delegate_background(
            launcher_three,
            waiting,
            fresh_spec(),
            "hold two",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink3),
        )
        .await
        .unwrap();

    let outcome = runtime
        .send_input_with_outcome("child-1", "resume")
        .unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );
    tokio::task::yield_now().await;
    assert_eq!(
        runner.resume_calls.load(Ordering::SeqCst),
        0,
        "resumed run must wait for a permit"
    );
    runtime.shutdown();
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { error, .. } => assert!(error.contains("cancel"), "{error}"),
        other => panic!("expected failed event, got {other:?}"),
    }
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
    assert!(notifications.try_recv().is_err());
    assert_eq!(runner.resume_calls.load(Ordering::SeqCst), 0);
    assert_eq!(launcher_one.spawns(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_rejects_resumed_send_and_resumable_registration() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("first")),
        Ok(completed("resumed")),
    ));
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();
    runtime
        .delegate_background(
            launcher,
            runner.clone(),
            fresh_spec(),
            "first",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    assert_eq!(notifications.recv().await.unwrap().text, "first");
    assert_eq!(events.lock().unwrap().len(), 2);
    runtime.shutdown();
    let error = runtime
        .send_input_with_outcome("child-1", "resume")
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert_eq!(runner.resume_calls.load(Ordering::SeqCst), 0);
    assert_eq!(events.lock().unwrap().len(), 2);
    assert!(notifications.try_recv().is_err());

    let other = runtime_with(SubagentLimits::new(1, 5));
    other.shutdown();
    let launcher = Arc::new(TestLauncher::new("child-9"));
    let runner = Arc::new(ScriptedRunner::new(
        Ok(completed("unused")),
        Ok(completed("unused")),
    ));
    let (_notifications, sink) = notification_channel();
    let error = other
        .register_resumable_child(
            "child-9",
            fresh_spec(),
            launcher,
            runner,
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert!(other.child_status("child-9").is_none());
}

struct ShutdownSteerRunner {
    runtime: Mutex<Option<Weak<SubagentRuntime>>>,
    entered: Mutex<Option<UnboundedSender<()>>>,
}

#[async_trait]
impl ChildAgentRunner for ShutdownSteerRunner {
    async fn run_child(
        &self,
        _spec: ChildRunSpec,
        cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        if let Some(tx) = self.entered.lock().unwrap().take() {
            let _ = tx.send(());
        }
        cancel.cancelled().await;
        Err(LoomError::cancel())
    }

    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        if let Some(runtime) = self
            .runtime
            .lock()
            .unwrap()
            .as_ref()
            .and_then(Weak::upgrade)
        {
            runtime.shutdown();
        }
        Ok(false)
    }
}

#[tokio::test(flavor = "current_thread")]
async fn steer_triggers_shutdown_and_under_lock_recheck_rejects_send() {
    let runtime = Arc::new(runtime_with(SubagentLimits::new(1, 5)));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(ShutdownSteerRunner {
        runtime: Mutex::new(Some(Arc::downgrade(&runtime))),
        entered: Mutex::new(Some(entered_tx)),
    });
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
    tokio::time::timeout(Duration::from_secs(2), entered_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let error = runtime
        .send_input_with_outcome("child-1", "hi")
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert!(
        !error.message.contains("not steerable"),
        "{}",
        error.message
    );
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
}
