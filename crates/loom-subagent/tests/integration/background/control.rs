use std::sync::Arc;

use futures::channel::oneshot;
use tokio::sync::mpsc::unbounded_channel;

use loom_core::ErrorKind;
use loom_subagent::{
    ChildNotification, ChildNotificationKind, ChildSessionMode, ChildState, SubAgentEvent,
    SubagentDefinition, SubagentLimits,
};

use super::support::{
    ControlledRunner, IdLauncher, completed, event_channel, event_recorder, fresh_spec,
    notification_channel, recv_event, recv_notification, runtime_with,
};

#[tokio::test(flavor = "current_thread")]
async fn stop_child_cancels_silently_errors_on_unknown_and_finished() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .waiting_cancel()
            .resume_result(Ok(completed("resumed", None)))
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "run",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    let token = runner.token(0);
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );

    runtime.stop_child("child-1").unwrap();
    assert!(token.is_cancelled(), "stop must cancel the child token");
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { .. } => {}
        other => panic!("expected terminal failed event, got {other:?}"),
    }
    tokio::task::yield_now().await;
    assert!(
        notifications.try_recv().is_err(),
        "stopped child must not emit a parent notification"
    );

    // A stopped child is finished and can be resumed with input.
    runtime
        .send_input("child-1", "continue after stop")
        .unwrap();
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);
    assert_eq!(notification.text, "resumed");
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );

    let error = runtime.stop_child("child-1").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("not running"), "{}", error.message);

    let error = runtime.stop_child("missing-child").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("missing-child"), "{}", error.message);
}

#[tokio::test(flavor = "current_thread")]
async fn send_input_steers_running_child_and_queues_resume_when_not_steerable() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .child_result(Ok(completed("steered", None)))
            .gate(release_rx)
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "run",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone()),
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    runtime.send_input("child-1", "more detail").unwrap();
    assert_eq!(
        *runner.steers.lock().unwrap(),
        vec![("child-1".to_string(), "more detail".to_string())]
    );
    release_tx.send(()).unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);

    // Runner that refuses steering queues a resume after the active run ends.
    let (release_tx2, release_rx2) = oneshot::channel::<()>();
    let (entered_tx2, mut entered_rx2) = unbounded_channel();
    let refusing = Arc::new(
        ControlledRunner::new()
            .child_result(Ok(completed("done", None)))
            .resume_result(Ok(completed("resumed-after-refusal", None)))
            .gate(release_rx2)
            .steer_returns(false)
            .with_entered(entered_tx2),
    );
    runtime
        .delegate_background(
            launcher.clone(),
            refusing.clone(),
            fresh_spec(),
            "run",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    let _ = entered_rx2.recv().await.unwrap();
    runtime.send_input("child-2", "nope").unwrap();
    assert_eq!(
        *refusing.steers.lock().unwrap(),
        vec![("child-2".to_string(), "nope".to_string())]
    );
    assert_eq!(
        runtime.child_status("child-2").unwrap().state,
        ChildState::Running
    );
    assert!(refusing.resume_calls.lock().unwrap().is_empty());
    release_tx2.send(()).unwrap();
    let first = recv_notification(&mut notifications).await;
    assert_eq!(first.child_session_id, "child-2");
    let resumed = recv_notification(&mut notifications).await;
    assert_eq!(resumed.text, "resumed-after-refusal");
    assert_eq!(refusing.resume_calls.lock().unwrap()[0].prompt, "nope");

    let error = runtime.send_input("missing-child", "input").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("missing-child"), "{}", error.message);
}

#[tokio::test(flavor = "current_thread")]
async fn send_input_resumes_finished_child_without_relaunching() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(
        ControlledRunner::new()
            .resume_result(Ok(completed("resumed", None)))
            .child_result(Ok(completed("first", None))),
    );
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();
    let definition = SubagentDefinition::named("worker")
        .with_max_turns(3)
        .with_timeout_ms(5_000);

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "first task",
            loom_subagent::ChildTarget::new(&definition, 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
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
    assert_eq!(launcher.spawns(), 1);

    runtime.send_input("child-1", "second task").unwrap();
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );
    let second = recv_notification(&mut notifications).await;
    assert_eq!(
        second,
        ChildNotification {
            child_session_id: "child-1".to_string(),
            kind: ChildNotificationKind::Completed,
            text: "resumed".to_string(),
            definition: Some("worker".to_string()),
            diff_summary: None,
        }
    );
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );
    assert_eq!(launcher.spawns(), 1);

    let resume_calls = runner.resume_calls.lock().unwrap().clone();
    assert_eq!(resume_calls.len(), 1);
    let call = &resume_calls[0];
    assert!(call.resumed);
    assert_eq!(call.child_session_id, "child-1");
    assert_eq!(call.prompt, "second task");
    assert_eq!(call.definition, definition);
    assert_eq!(call.depth, 1);
    assert_eq!(call.max_turns, 3);
    assert_eq!(call.timeout_ms, Some(5_000));
    assert_eq!(runner.child_calls.lock().unwrap().len(), 1);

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

#[tokio::test(flavor = "current_thread")]
async fn send_input_rejects_resume_while_a_stopped_child_is_still_unwinding() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let runner = Arc::new(
        ControlledRunner::new()
            .gate(release_rx)
            .child_result(Ok(completed("initial", None)))
            .resume_result(Ok(completed("resumed", None))),
    );
    let (mut notifications, sink) = notification_channel();
    let (mut events_rx, event_sink) = event_channel();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "run",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );

    runtime.stop_child("child-1").unwrap();
    let error = runtime.send_input("child-1", "too early").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("still stopping"),
        "{}",
        error.message
    );

    let _ = release_tx.send(());
    let _ = recv_event(&mut events_rx).await;
    tokio::task::yield_now().await;
    assert!(notifications.try_recv().is_err());

    runtime.send_input("child-1", "after unwind").unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);
    assert_eq!(notification.text, "resumed");
}
