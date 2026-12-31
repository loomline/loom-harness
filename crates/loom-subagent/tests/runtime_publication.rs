mod support;

use std::sync::{Arc, Mutex};

use futures::channel::oneshot;
use tokio::sync::mpsc::unbounded_channel;

use loom_core::{CancellationToken, LoomError};
use loom_subagent::{
    ChildNotificationKind, ChildNotificationSink, ChildSessionMode, ChildState, SendInputOutcome,
    SubAgentEvent, SubAgentEventSink, SubagentDefinition, SubagentLimits, SubagentRuntime,
};

use support::*;

#[tokio::test(flavor = "current_thread")]
async fn shutdown_from_completed_event_sink_keeps_state_event_and_notification_coherent() {
    let runtime = Arc::new(runtime_with(SubagentLimits::new(1, 5)));
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(
        RecordingRunner::new(FinalizerControl::new()).run_result(Ok(completed("done", None))),
    );
    let (mut notifications, sink) = notification_channel();
    let events = Arc::new(Mutex::new(Vec::new()));
    let recorded = events.clone();
    let sink_runtime = runtime.clone();
    let event_sink: SubAgentEventSink = Arc::new(move |event| {
        if matches!(event, SubAgentEvent::Completed { .. }) {
            sink_runtime.shutdown();
        }
        recorded.lock().unwrap().push(event);
    });

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);
    assert_eq!(notification.text, "done");
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("done".to_string())),
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn background_started_event_sink_panic_does_not_strand_child() {
    let control = FinalizerControl::new();
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let runner =
        Arc::new(RecordingRunner::new(control.clone()).run_result(Ok(completed("done", None))));
    let (mut notifications, sink) = notification_channel();
    let event_sink: SubAgentEventSink = Arc::new(|event| {
        if matches!(event, SubAgentEvent::Started { .. }) {
            panic!("started sink exploded");
        }
    });

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );
}

#[tokio::test(flavor = "current_thread")]
async fn background_terminal_event_sink_panic_still_notifies_and_clears_finishing() {
    for panic_completed in [true, false] {
        let control = FinalizerControl::new();
        let runtime = runtime_with(SubagentLimits::new(1, 5));
        let launcher = Arc::new(IdLauncher::new());
        let first = if panic_completed {
            Ok(completed("first", None))
        } else {
            Err(LoomError::tool("boom"))
        };
        let runner = Arc::new(
            RecordingRunner::new(control.clone())
                .run_result(first)
                .resume_result(Ok(completed("resumed", None))),
        );
        let (mut notifications, sink) = notification_channel();
        let (events_tx, mut events_rx) = unbounded_channel();
        let panicking: SubAgentEventSink = Arc::new(move |event| {
            let should_panic = if panic_completed {
                matches!(event, SubAgentEvent::Completed { .. })
            } else {
                matches!(event, SubAgentEvent::Failed { .. })
            };
            let _ = events_tx.send(event);
            if should_panic {
                panic!("terminal sink exploded");
            }
        });

        runtime
            .delegate_background(
                launcher,
                runner,
                fresh_spec(),
                "work",
                loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
                loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(panicking)),
            )
            .await
            .unwrap();
        assert!(matches!(
            recv_event(&mut events_rx).await,
            SubAgentEvent::Started { .. }
        ));
        let notification = recv_notification(&mut notifications).await;
        let expected = if panic_completed {
            ChildNotificationKind::Completed
        } else {
            ChildNotificationKind::Failed
        };
        assert_eq!(notification.kind, expected);
        let expected_state = if panic_completed {
            ChildState::Idle
        } else {
            ChildState::Failed
        };
        assert_eq!(
            runtime.child_status("child-1").unwrap().state,
            expected_state
        );
        assert_eq!(
            runtime.send_input_with_outcome("child-1", "resume"),
            Ok(SendInputOutcome::Resumed),
            "finishing state must be cleared after a panicking terminal sink"
        );
        let resumed = recv_notification(&mut notifications).await;
        assert_eq!(resumed.text, "resumed");
        assert_eq!(control.records().len(), 2);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn notification_sink_panic_does_not_leave_child_finishing() {
    let control = FinalizerControl::new();
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(
        RecordingRunner::new(control.clone())
            .run_result(Ok(completed("first", None)))
            .resume_result(Ok(completed("second", None))),
    );
    let (mut events_rx, event_sink) = event_channel();
    let panicking_sink: ChildNotificationSink = Arc::new(|_| panic!("notification sink exploded"));

    runtime
        .delegate_background(
            launcher,
            runner,
            fresh_spec(),
            "first",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(panicking_sink.clone())
                .with_events(Some(event_sink.clone())),
        )
        .await
        .unwrap();
    assert!(matches!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::Started { .. }
    ));
    assert!(matches!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::Completed { .. }
    ));
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );
    assert_eq!(
        runtime.send_input_with_outcome("child-1", "second"),
        Ok(SendInputOutcome::Resumed)
    );
    tokio::task::yield_now().await;
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );
    assert_eq!(control.records().len(), 2);
}

#[test]
fn foreground_event_sink_panics_do_not_escape_or_leak_permit() {
    let runtime = SubagentRuntime::new(SubagentLimits::new(1, 5));
    let launcher = IdLauncher::new();

    let ok_runner =
        RecordingRunner::new(FinalizerControl::new()).run_result(Ok(completed("ok", None)));
    let started_panic = |event: SubAgentEvent| {
        if matches!(event, SubAgentEvent::Started { .. }) {
            panic!("started event exploded");
        }
    };
    let outcome = futures::executor::block_on(runtime.delegate(
        &launcher,
        &ok_runner,
        fresh_spec(),
        "started",
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::new(None, Some(&started_panic)),
    ))
    .unwrap();
    assert_eq!(outcome.result.final_text, "ok");

    let ok_runner2 =
        RecordingRunner::new(FinalizerControl::new()).run_result(Ok(completed("ok2", None)));
    let completed_panic = |event: SubAgentEvent| {
        if matches!(event, SubAgentEvent::Completed { .. }) {
            panic!("completed event exploded");
        }
    };
    let outcome = futures::executor::block_on(runtime.delegate(
        &launcher,
        &ok_runner2,
        fresh_spec(),
        "completed",
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::new(None, Some(&completed_panic)),
    ))
    .unwrap();
    assert_eq!(outcome.result.final_text, "ok2");

    let fail_runner = RecordingRunner::new(FinalizerControl::new())
        .run_result(Err(LoomError::tool("child failed")));
    let failed_panic = |event: SubAgentEvent| {
        if matches!(event, SubAgentEvent::Failed { .. }) {
            panic!("failed event exploded");
        }
    };
    let error = futures::executor::block_on(runtime.delegate(
        &launcher,
        &fail_runner,
        fresh_spec(),
        "failed",
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::new(None, Some(&failed_panic)),
    ))
    .unwrap_err();
    assert_eq!(error, LoomError::tool("child failed"));

    // The single permit was released on every panic path.
    let recovery =
        RecordingRunner::new(FinalizerControl::new()).run_result(Ok(completed("recover", None)));
    let outcome = futures::executor::block_on(runtime.delegate(
        &launcher,
        &recovery,
        fresh_spec(),
        "recover",
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::default(),
    ))
    .unwrap();
    assert_eq!(outcome.result.final_text, "recover");
}

#[tokio::test(flavor = "current_thread")]
async fn send_input_with_outcome_distinguishes_steered_and_resumed() {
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
            .with_entered(entered_tx),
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
        runtime.send_input_with_outcome("child-1", "steer me"),
        Ok(SendInputOutcome::Steered)
    );
    assert_eq!(
        runner.steer_calls(),
        vec![("child-1".to_string(), "steer me".to_string())]
    );
    release_tx.send(()).unwrap();
    let first = recv_notification(&mut notifications).await;
    assert_eq!(first.kind, ChildNotificationKind::Completed);

    assert_eq!(
        runtime.send_input_with_outcome("child-1", "resume me"),
        Ok(SendInputOutcome::Resumed)
    );
    let second = recv_notification(&mut notifications).await;
    assert_eq!(second.text, "resumed");
    let calls = runner.calls();
    assert_eq!(calls.len(), 2);
    assert!(calls[1].0);
    assert_eq!(calls[1].1, "resume me");
}

#[tokio::test(flavor = "current_thread")]
async fn send_input_with_outcome_queues_resume_when_steer_refuses_running_child() {
    let control = FinalizerControl::new();
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        RecordingRunner::new(control)
            .run_result(Ok(completed("done", None)))
            .resume_result(Ok(completed("resumed", None)))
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
            "work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    assert_eq!(
        runtime.send_input_with_outcome("child-1", "nope"),
        Ok(SendInputOutcome::Resumed)
    );
    assert_eq!(runner.calls().len(), 1);
    release_tx.send(()).unwrap();
    let first = recv_notification(&mut notifications).await;
    assert_eq!(first.text, "done");
    let second = recv_notification(&mut notifications).await;
    assert_eq!(second.text, "resumed");
    assert_eq!(
        runner.calls(),
        vec![(false, "work".to_string()), (true, "nope".to_string())]
    );
}
