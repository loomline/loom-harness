mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::channel::oneshot;
use tokio::sync::mpsc::unbounded_channel;

use loom_core::{CancellationToken, LoomError};
use loom_subagent::{
    ChildAgentRunner, ChildRunResult, ChildRunSpec, ChildState, SendInputOutcome, SubAgentEvent,
    SubagentDefinition, SubagentLimits, SubagentProgress, SubagentRuntime,
};

use support::*;

struct CompletionRaceRunner {
    gate_tx: Mutex<Option<oneshot::Sender<()>>>,
    gate_rx: Mutex<Option<oneshot::Receiver<()>>>,
    entered_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    done: Arc<DoneSignal>,
    steers: AtomicUsize,
}

#[async_trait]
impl ChildAgentRunner for CompletionRaceRunner {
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
        Ok(completed("first", None))
    }

    async fn resume_child(
        &self,
        _spec: ChildRunSpec,
        _cancel: CancellationToken,
        _progress: Option<SubagentProgress>,
    ) -> Result<ChildRunResult, LoomError> {
        Ok(completed("resumed", None))
    }

    fn steer_child(&self, _child_session_id: &str, _input: &str) -> Result<bool, LoomError> {
        self.steers.fetch_add(1, Ordering::SeqCst);
        if let Some(tx) = self.gate_tx.lock().unwrap().take() {
            let _ = tx.send(());
        }
        self.done.wait_for(1);
        Ok(false)
    }
}

#[test]
fn false_steer_after_terminal_state_resumes_and_reports_resumed() {
    let done = DoneSignal::new();
    let runtime = SubagentRuntime::with_spawner(
        SubagentLimits::new(1, 5),
        Arc::new(SignalingSpawner { done: done.clone() }),
    );
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let runner = Arc::new(CompletionRaceRunner {
        gate_tx: Mutex::new(Some(gate_tx)),
        gate_rx: Mutex::new(Some(gate_rx)),
        entered_tx: Mutex::new(Some(entered_tx)),
        done: done.clone(),
        steers: AtomicUsize::new(0),
    });
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    futures::executor::block_on(runtime.delegate_background(
        launcher,
        runner.clone(),
        fresh_spec(),
        "first",
        loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
        loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
    ))
    .unwrap();
    entered_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("run must start");

    let outcome = runtime.send_input_with_outcome("child-1", "late").unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    assert_eq!(runner.steers.load(Ordering::SeqCst), 1);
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
        "resumed"
    );
    done.wait_for(2);
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", loom_subagent::ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("first".to_string())),
            SubAgentEvent::started("child-1", loom_subagent::ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("resumed".to_string())),
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn false_steer_while_run_unwinding_queues_single_resume_in_order() {
    let control = FinalizerControl::new();
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        RecordingRunner::new(control)
            .run_result(Ok(completed("first", None)))
            .resume_result(Ok(completed("resumed", None)))
            .gate(release_rx)
            .with_entered(entered_tx)
            .steer_returns(false),
    );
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
    let _ = entered_rx.recv().await.unwrap();

    let outcome = runtime
        .send_input_with_outcome("child-1", "follow up")
        .unwrap();
    assert_eq!(outcome, SendInputOutcome::Resumed);
    assert_eq!(
        runner.calls().len(),
        1,
        "resume must not start while the first run is still active"
    );
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );

    release_tx.send(()).unwrap();
    let first = recv_notification(&mut notifications).await;
    assert_eq!(first.text, "first");
    let second = recv_notification(&mut notifications).await;
    assert_eq!(second.text, "resumed");
    let calls = runner.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].0);
    assert_eq!(calls[1].1, "follow up");
    assert_eq!(
        runner.steer_calls(),
        vec![("child-1".to_string(), "follow up".to_string())]
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", loom_subagent::ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("first".to_string())),
            SubAgentEvent::started("child-1", loom_subagent::ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("resumed".to_string())),
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn multiple_false_steers_queue_resumes_in_fifo_order() {
    let control = FinalizerControl::new();
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        RecordingRunner::new(control)
            .run_result(Ok(completed("first", None)))
            .resume_result(Ok(completed("resumed-one", None)))
            .resume_result(Ok(completed("resumed-two", None)))
            .gate(release_rx)
            .with_entered(entered_tx)
            .steer_returns(false),
    );
    let (mut notifications, sink) = notification_channel();

    runtime
        .delegate_background(
            launcher,
            runner.clone(),
            fresh_spec(),
            "first",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();

    assert_eq!(
        runtime.send_input_with_outcome("child-1", "one"),
        Ok(SendInputOutcome::Resumed)
    );
    assert_eq!(
        runtime.send_input_with_outcome("child-1", "two"),
        Ok(SendInputOutcome::Resumed)
    );
    assert_eq!(runner.calls().len(), 1);

    release_tx.send(()).unwrap();
    assert_eq!(recv_notification(&mut notifications).await.text, "first");
    assert_eq!(
        recv_notification(&mut notifications).await.text,
        "resumed-one"
    );
    assert_eq!(
        recv_notification(&mut notifications).await.text,
        "resumed-two"
    );
    let calls = runner.calls();
    assert_eq!(calls.len(), 3);
    assert_eq!((calls[1].0, calls[1].1.as_str()), (true, "one"));
    assert_eq!((calls[2].0, calls[2].1.as_str()), (true, "two"));
}

#[tokio::test(flavor = "current_thread")]
async fn stop_child_clears_queued_resume() {
    let control = FinalizerControl::new();
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        RecordingRunner::new(control)
            .waiting_cancel()
            .with_entered(entered_tx)
            .steer_returns(false)
            .resume_result(Ok(completed("must not run", None))),
    );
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
    let _ = entered_rx.recv().await.unwrap();

    assert_eq!(
        runtime.send_input_with_outcome("child-1", "queued"),
        Ok(SendInputOutcome::Resumed)
    );
    runtime.stop_child("child-1").unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if events.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("stopped run must publish a terminal event");
    tokio::task::yield_now().await;

    assert!(notifications.try_recv().is_err());
    assert_eq!(runner.calls().len(), 1);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_clears_queued_resume() {
    let control = FinalizerControl::new();
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        RecordingRunner::new(control)
            .waiting_cancel()
            .with_entered(entered_tx)
            .steer_returns(false)
            .resume_result(Ok(completed("must not run", None))),
    );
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
    let _ = entered_rx.recv().await.unwrap();

    assert_eq!(
        runtime.send_input_with_outcome("child-1", "queued"),
        Ok(SendInputOutcome::Resumed)
    );
    runtime.shutdown();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if events.lock().unwrap().len() >= 2 {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("shutdown must finish the running child");
    tokio::task::yield_now().await;

    assert!(notifications.try_recv().is_err());
    assert_eq!(runner.calls().len(), 1);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
}
