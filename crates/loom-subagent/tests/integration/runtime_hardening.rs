use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::Context;
use std::time::Duration;

use futures::task::noop_waker;
use tokio::sync::mpsc::unbounded_channel;

use loom_core::{CancellationToken, ErrorKind, LoomError};
use loom_subagent::{
    ChildNotificationKind, ChildNotificationSink, ChildRunEndKind, ChildSessionMode, ChildState,
    SendInputOutcome, SubAgentEvent, SubagentDefinition, SubagentLimits, SubagentRuntime,
};

use crate::support::*;

#[tokio::test(flavor = "current_thread")]
async fn finalizer_runs_once_on_success_with_completed_context() {
    let control = FinalizerControl::new();
    control.set_diff("finalizer diff");
    let runtime = runtime_with(SubagentLimits::new(1, 5).with_max_depth(2));
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(
        RecordingRunner::new(control.clone())
            .run_result(Ok(completed("done", Some("runner diff")))),
    );
    let (notif_tx, mut notifications) = unbounded_channel();
    let finalized_before_notify = Arc::new(AtomicBool::new(false));
    let observed = finalized_before_notify.clone();
    let observed_control = control.clone();
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        let ready = observed_control.records.lock().unwrap().len() == 1;
        observed.store(ready, Ordering::SeqCst);
        let _ = notif_tx.send(notification);
    });

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("worker"), 2),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);
    assert_eq!(notification.diff_summary.as_deref(), Some("runner diff"));
    assert!(
        finalized_before_notify.load(Ordering::SeqCst),
        "finalizer must run before the terminal notification"
    );
    assert_eq!(
        control.records(),
        vec![FinalizeRecord {
            child_session_id: "child-1".to_string(),
            definition: "worker".to_string(),
            depth: 2,
            kind: ChildRunEndKind::Completed,
            has_result: true,
            final_text: Some("done".to_string()),
        }]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn finalizer_diff_fills_missing_success_diff_and_failure_notification() {
    let control = FinalizerControl::new();
    control.set_diff("finalizer diff");
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(
        RecordingRunner::new(control.clone())
            .run_result(Ok(completed("ok", None)))
            .run_result(Err(LoomError::tool("boom"))),
    );
    let (mut notifications, sink) = notification_channel();
    let definition = SubagentDefinition::named("worker");

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "first",
            loom_subagent::ChildTarget::new(&definition, 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone()),
        )
        .await
        .unwrap();
    let first = recv_notification(&mut notifications).await;
    assert_eq!(first.kind, ChildNotificationKind::Completed);
    assert_eq!(first.diff_summary.as_deref(), Some("finalizer diff"));

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "second",
            loom_subagent::ChildTarget::new(&definition, 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    let second = recv_notification(&mut notifications).await;
    assert_eq!(second.kind, ChildNotificationKind::Failed);
    assert_eq!(second.text, "boom");
    assert_eq!(second.diff_summary.as_deref(), Some("finalizer diff"));
    let records = control.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].kind, ChildRunEndKind::Completed);
    assert_eq!(records[1].kind, ChildRunEndKind::Failed);
    assert!(!records[1].has_result);
}

#[tokio::test(flavor = "current_thread")]
async fn finalizer_runs_once_on_timeout_with_timed_out_kind() {
    let control = FinalizerControl::new();
    control.set_diff("timeout diff");
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        RecordingRunner::new(control.clone())
            .waiting_cancel()
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();
    let definition = SubagentDefinition::named("slow").with_timeout_ms(20);

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "slow",
            loom_subagent::ChildTarget::new(&definition, 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Failed);
    assert!(
        notification.text.contains("timed out"),
        "{}",
        notification.text
    );
    assert_eq!(notification.diff_summary.as_deref(), Some("timeout diff"));
    assert_eq!(
        control.records(),
        vec![FinalizeRecord {
            child_session_id: "child-1".to_string(),
            definition: "slow".to_string(),
            depth: 1,
            kind: ChildRunEndKind::TimedOut,
            has_result: false,
            final_text: None,
        }]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn finalizer_runs_once_on_background_stop_with_cancelled_kind() {
    let control = FinalizerControl::new();
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        RecordingRunner::new(control.clone())
            .waiting_cancel()
            .with_entered(entered_tx),
    );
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
    let _ = entered_rx.recv().await.unwrap();
    runtime.stop_child("child-1").unwrap();
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Started { .. } => {}
        other => panic!("expected started event, got {other:?}"),
    }
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { error, .. } => assert!(error.contains("cancel"), "{error}"),
        other => panic!("expected failed event, got {other:?}"),
    }
    tokio::task::yield_now().await;
    assert!(notifications.try_recv().is_err());
    let records = control.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, ChildRunEndKind::Cancelled);
    assert!(!records[0].has_result);
}

#[test]
fn foreground_timeout_and_cancel_finalize_once_before_terminal_event() {
    let control = FinalizerControl::new();
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let launcher = IdLauncher::new();
    let slow_runner = RecordingRunner::new(control.clone()).waiting_cancel();
    let slow_definition = SubagentDefinition::named("slow").with_timeout_ms(20);
    let drop_observed = Arc::new(AtomicBool::new(false));
    let observed = drop_observed.clone();
    let observed_control = control.clone();
    let sink = move |event: SubAgentEvent| {
        if matches!(event, SubAgentEvent::Failed { .. }) {
            observed.store(
                observed_control.records.lock().unwrap().len() == 1,
                Ordering::SeqCst,
            );
        }
    };
    let error = futures::executor::block_on(runtime.delegate_with_definition(
        loom_subagent::ChildExecution::new(&launcher, &slow_runner),
        fresh_spec(),
        "slow",
        loom_subagent::ChildTarget::new(&slow_definition, 1),
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::new(None, Some(&sink)),
    ))
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::ToolTimeout);
    assert!(
        drop_observed.load(Ordering::SeqCst),
        "finalizer must run before the terminal timeout event"
    );
    assert_eq!(control.records().len(), 1);
    assert_eq!(control.records()[0].kind, ChildRunEndKind::TimedOut);

    let cancel = CancellationToken::new();
    let runner_cancel = cancel.clone();
    let cancel_runner = RecordingRunner::new(control.clone()).waiting_cancel();
    let cancel_thread = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(10));
        runner_cancel.cancel();
    });
    let error = futures::executor::block_on(runtime.delegate_with_definition(
        loom_subagent::ChildExecution::new(&launcher, &cancel_runner),
        fresh_spec(),
        "cancel",
        loom_subagent::ChildTarget::new(&SubagentDefinition::named("cancel"), 1),
        cancel,
        loom_subagent::ForegroundCallbacks::default(),
    ))
    .unwrap_err();
    cancel_thread.join().unwrap();
    assert_eq!(error.kind, ErrorKind::Cancelled);
    let records = control.records();
    assert_eq!(records.len(), 2);
    assert_eq!(records[1].kind, ChildRunEndKind::Cancelled);
}

#[tokio::test(flavor = "current_thread")]
async fn abandoned_background_future_dropped_before_poll_finalizes_and_cleans_state() {
    let control = FinalizerControl::new();
    control.set_diff("abandoned diff");
    let spawner = Arc::new(CapturingSpawner::new());
    let runtime = SubagentRuntime::with_spawner(SubagentLimits::new(1, 5), spawner.clone());
    let launcher = Arc::new(IdLauncher::new());
    let runner =
        Arc::new(RecordingRunner::new(control.clone()).run_result(Ok(completed("never", None))));
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "abandoned",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    drop(spawner.take());

    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Failed);
    assert!(
        notification.text.contains("abandoned"),
        "{}",
        notification.text
    );
    assert_eq!(notification.diff_summary.as_deref(), Some("abandoned diff"));
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Failed
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::failed("child-1", "subagent run was abandoned"),
        ]
    );
    assert_eq!(control.records().len(), 1);
    assert_eq!(control.records()[0].kind, ChildRunEndKind::Abandoned);
    assert!(!control.records()[0].has_result);
    // Finishing state was cleared: the child can be resumed.
    let outcome = runtime.send_input_with_outcome("child-1", "retry");
    assert_eq!(outcome, Ok(SendInputOutcome::Resumed));
}

#[tokio::test(flavor = "current_thread")]
async fn abandoned_background_future_dropped_mid_run_finalizes_once() {
    let control = FinalizerControl::new();
    let spawner = Arc::new(CapturingSpawner::new());
    let runtime = SubagentRuntime::with_spawner(SubagentLimits::new(1, 5), spawner.clone());
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        RecordingRunner::new(control.clone())
            .pending()
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "abandoned",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    let mut future = spawner.take();
    let waker = noop_waker();
    let mut cx = Context::from_waker(&waker);
    assert!(future.as_mut().poll(&mut cx).is_pending());
    let _ = entered_rx.try_recv().expect("runner must have started");
    drop(future);

    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Failed);
    assert!(
        notification.text.contains("abandoned"),
        "{}",
        notification.text
    );
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Failed
    );
    assert_eq!(control.records().len(), 1);
    assert_eq!(control.records()[0].kind, ChildRunEndKind::Abandoned);
    assert_eq!(events.lock().unwrap().len(), 2);
}

#[test]
fn abandoned_foreground_future_dropped_finalizes_once_and_releases_permit() {
    let control = FinalizerControl::new();
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let launcher = IdLauncher::new();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = RecordingRunner::new(control.clone())
        .pending()
        .with_entered(entered_tx);
    let definition = SubagentDefinition::named("worker");
    {
        let mut delegation = Box::pin(runtime.delegate_with_definition(
            loom_subagent::ChildExecution::new(&launcher, &runner),
            fresh_spec(),
            "abandoned",
            loom_subagent::ChildTarget::new(&definition, 1),
            CancellationToken::new(),
            loom_subagent::ForegroundCallbacks::default(),
        ));
        let waker = noop_waker();
        let mut cx = Context::from_waker(&waker);
        assert!(delegation.as_mut().poll(&mut cx).is_pending());
        let _ = entered_rx.try_recv().expect("runner must have started");
    }
    let records = control.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, ChildRunEndKind::Abandoned);
    assert!(!records[0].has_result);

    let recovery_control = FinalizerControl::new();
    let recovery = RecordingRunner::new(recovery_control).run_result(Ok(completed("ok", None)));
    let outcome = futures::executor::block_on(runtime.delegate_with_definition(
        loom_subagent::ChildExecution::new(&launcher, &recovery),
        fresh_spec(),
        "recover",
        loom_subagent::ChildTarget::new(&definition, 1),
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::default(),
    ))
    .unwrap();
    assert_eq!(outcome.result.final_text, "ok");
}

#[tokio::test(flavor = "current_thread")]
async fn finalizer_panic_is_caught_and_state_is_cleaned() {
    let control = FinalizerControl::new();
    control.set_panic();
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(
        RecordingRunner::new(control.clone())
            .run_result(Ok(completed("first", None)))
            .resume_result(Ok(completed("second", None))),
    );
    let (mut notifications, sink) = notification_channel();

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "one",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    let first = recv_notification(&mut notifications).await;
    assert_eq!(first.kind, ChildNotificationKind::Completed);
    assert_eq!(first.text, "first");
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );
    assert_eq!(
        runtime.send_input_with_outcome("child-1", "two"),
        Ok(SendInputOutcome::Resumed)
    );
    let second = recv_notification(&mut notifications).await;
    assert_eq!(second.text, "second");
    assert_eq!(control.records().len(), 2);

    let foreground_control = FinalizerControl::new();
    foreground_control.set_panic();
    let foreground =
        RecordingRunner::new(foreground_control.clone()).run_result(Ok(completed("fg", None)));
    let foreground_runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let foreground_launcher = IdLauncher::new();
    let outcome = futures::executor::block_on(foreground_runtime.delegate_with_definition(
        loom_subagent::ChildExecution::new(&foreground_launcher, &foreground),
        fresh_spec(),
        "fg",
        loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::default(),
    ))
    .unwrap();
    assert_eq!(outcome.result.final_text, "fg");
    assert_eq!(foreground_control.records().len(), 1);
}

#[test]
fn finalizer_runs_without_holding_children_lock_and_before_permit_release() {
    let control = FinalizerControl::new();
    let (reached_rx, release_tx) = control.set_block();
    let done = DoneSignal::new();
    let runtime = Arc::new(SubagentRuntime::with_spawner(
        SubagentLimits::new(1, 5),
        Arc::new(SignalingSpawner { done: done.clone() }),
    ));
    let launcher = Arc::new(IdLauncher::new());
    let first_runner =
        Arc::new(RecordingRunner::new(control.clone()).run_result(Ok(completed("first", None))));
    let (notif_tx, mut notif_rx) = unbounded_channel();
    let sink: ChildNotificationSink = Arc::new(move |notification| {
        let _ = notif_tx.send(notification);
    });

    futures::executor::block_on(runtime.delegate_background(
        launcher.clone(),
        first_runner,
        fresh_spec(),
        "first",
        loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
        loom_subagent::BackgroundCallbacks::new(sink.clone()),
    ))
    .unwrap();
    reached_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("finalizer must be reached");

    // The finalizer is blocked; state is already terminal, the children lock is
    // free, and the permit is still held.
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );
    let error = runtime.stop_child("child-1").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("not running"), "{}", error.message);

    let second_control = FinalizerControl::new();
    let second_runner =
        Arc::new(RecordingRunner::new(second_control).run_result(Ok(completed("second", None))));
    let runtime_for_thread = runtime.clone();
    let launcher_for_thread = launcher.clone();
    let sink_for_thread = sink.clone();
    let second = std::thread::spawn(move || {
        futures::executor::block_on(runtime_for_thread.delegate_background(
            launcher_for_thread,
            second_runner,
            fresh_spec(),
            "second",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink_for_thread),
        ))
    });
    std::thread::sleep(Duration::from_millis(50));
    assert_eq!(
        launcher.spawns(),
        1,
        "permit must not be released before the finalizer returns"
    );

    release_tx.send(()).unwrap();
    let first = futures::executor::block_on(notif_rx.recv()).unwrap();
    assert_eq!(first.child_session_id, "child-1");
    let handle = second.join().unwrap().unwrap();
    assert_eq!(handle.child_session_id, "child-2");
    let second_notification = futures::executor::block_on(notif_rx.recv()).unwrap();
    assert_eq!(second_notification.child_session_id, "child-2");
    done.wait_for(2);
    let records = control.records();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, ChildRunEndKind::Completed);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn foreground_stop_during_finalizer_preserves_interrupted_state() {
    let control = FinalizerControl::new();
    let (reached_rx, release_tx) = control.set_block();
    let runtime = Arc::new(runtime_with(SubagentLimits::new(1, 5)));
    let launcher = IdLauncher::new();
    let runner = RecordingRunner::new(control).run_result(Ok(completed("done", None)));

    let delegate_runtime = Arc::clone(&runtime);
    let handle = tokio::spawn(async move {
        delegate_runtime
            .delegate(
                &launcher,
                &runner,
                fresh_spec(),
                "work",
                CancellationToken::new(),
                loom_subagent::ForegroundCallbacks::default(),
            )
            .await
    });

    reached_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("foreground finalizer must be reached");
    runtime.stop_child("child-1").unwrap();
    release_tx.send(()).unwrap();

    let _ = handle.await.unwrap();
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
}
