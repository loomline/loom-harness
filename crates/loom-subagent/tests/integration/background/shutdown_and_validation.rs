use std::sync::Arc;

use tokio::sync::mpsc::unbounded_channel;

use loom_core::ErrorKind;
use loom_subagent::{
    ChildNotificationKind, ChildState, SubAgentEvent, SubagentDefinition, SubagentLimits,
    SubagentRuntime,
};

use super::support::{
    ControlledRunner, IdLauncher, completed, event_channel, event_recorder, fresh_spec,
    notification_channel, recv_event, recv_notification, runtime_with,
};

#[tokio::test(flavor = "current_thread")]
async fn shutdown_cancels_running_children_and_rejects_new_work() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .waiting_cancel()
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
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone()).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    let token = runner.token(0);
    let _ = recv_event(&mut events_rx).await;

    runtime.shutdown();
    assert!(token.is_cancelled());
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { .. } => {}
        other => panic!("expected terminal failed event, got {other:?}"),
    }
    tokio::task::yield_now().await;
    assert!(notifications.try_recv().is_err());

    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "new work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert_eq!(launcher.spawns(), 1);

    let error = runtime.send_input("child-1", "more").unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_all_background_cancels_without_shutting_down() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .waiting_cancel()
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
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    let token = runner.token(0);
    let _ = recv_event(&mut events_rx).await;

    runtime.cancel_all_background();
    assert!(token.is_cancelled());
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { .. } => {}
        other => panic!("expected terminal failed event, got {other:?}"),
    }
    tokio::task::yield_now().await;
    assert!(notifications.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn background_delegate_without_spawner_errors_clearly() {
    let runtime = SubagentRuntime::new(SubagentLimits::default());
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(ControlledRunner::new().child_result(Ok(completed("unused", None))));
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert!(error.message.contains("spawner"), "{}", error.message);
    assert_eq!(launcher.spawns(), 0);
    assert!(runner.child_calls.lock().unwrap().is_empty());
    assert!(events.lock().unwrap().is_empty());
    assert!(notifications.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn background_delegate_validates_before_spawning() {
    let runtime = runtime_with(SubagentLimits::new(1, 5).with_max_depth(1));
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(ControlledRunner::new().child_result(Ok(completed("unused", None))));
    let (_notifications, sink) = notification_channel();

    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "   ",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone()),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);

    let mut bad = SubagentDefinition::named("bad");
    bad.permission_mode = Some(loom_core::PermissionMode::new("custom"));
    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "work",
            loom_subagent::ChildTarget::new(&bad, 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone()),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("permission_mode"),
        "{}",
        error.message
    );

    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 2),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("depth 2"), "{}", error.message);
    assert_eq!(launcher.spawns(), 0);
    assert!(runner.child_calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn registered_resumable_child_resumes_on_send_input() {
    let rt = runtime_with(SubagentLimits::default());
    let runner = Arc::new(ControlledRunner::new().resume_result(Ok(completed("ok", None))));
    let (mut rx, sink) = notification_channel();
    let spec = fresh_spec();
    let launch = Arc::new(IdLauncher::new());
    rt.register_resumable_child(
        "c1",
        spec,
        launch,
        runner.clone(),
        loom_subagent::BackgroundCallbacks::new(sink),
    )
    .unwrap();
    rt.send_input("c1", "next").unwrap();
    let note = recv_notification(&mut rx).await;
    assert_eq!(
        (note.kind, note.text.as_str()),
        (ChildNotificationKind::Completed, "ok")
    );
    assert_eq!(note.child_session_id, "c1");
    let calls = runner.resume_calls.lock().unwrap();
    assert_eq!((calls.len(), calls[0].prompt.as_str()), (1, "next"));
}
