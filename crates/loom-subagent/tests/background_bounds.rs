mod support;

use std::sync::Arc;

use futures::channel::oneshot;

use loom_core::ErrorKind;
use loom_subagent::{
    ChildNotificationKind, ChildState, DEFAULT_MAX_BACKGROUND_CHILDREN, SubagentDefinition,
    SubagentLimits, SubagentRuntime,
};
use support::*;

#[test]
fn background_child_cap_defaults_and_validates() {
    let runtime = SubagentRuntime::new(SubagentLimits::default());
    assert_eq!(
        runtime.max_background_children(),
        DEFAULT_MAX_BACKGROUND_CHILDREN
    );
    let runtime = runtime_with(SubagentLimits::new(1, 5)).with_max_background_children(3);
    assert_eq!(runtime.max_background_children(), 3);
}

#[tokio::test(flavor = "current_thread")]
async fn zero_background_cap_fails_before_spawning() {
    let runtime = runtime_with(SubagentLimits::new(1, 5)).with_max_background_children(0);
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(
        RecordingRunner::new(FinalizerControl::new()).run_result(Ok(completed("unused", None))),
    );
    let (_notifications, sink) = notification_channel();
    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner,
            fresh_spec(),
            "work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Config);
    assert_eq!(
        error.message,
        "subagent max_background_children must be at least 1"
    );
    assert_eq!(launcher.spawns(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn cap_rejects_new_child_until_completed_entries_prune() {
    let runtime = runtime_with(SubagentLimits::new(2, 5)).with_max_background_children(1);
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let first_runner = Arc::new(
        RecordingRunner::new(FinalizerControl::new())
            .run_result(Ok(completed("first", None)))
            .gate(release_rx),
    );
    let (mut events_rx, event_sink) = event_channel();
    let (_notifications, sink) = notification_channel();

    let handle = runtime
        .delegate_background(
            launcher.clone(),
            first_runner,
            fresh_spec(),
            "first work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone()).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    assert_eq!(handle.child_session_id, "child-1");
    assert_eq!(runtime.background_child_count(), 1);

    let second_runner = Arc::new(
        RecordingRunner::new(FinalizerControl::new()).run_result(Ok(completed("second", None))),
    );
    let error = runtime
        .delegate_background(
            launcher.clone(),
            second_runner.clone(),
            fresh_spec(),
            "second work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone()),
        )
        .await
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("background child limit 1 reached"),
        "{}",
        error.message
    );
    assert_eq!(launcher.spawns(), 1);
    assert_eq!(runtime.background_child_count(), 1);

    runtime.stop_child("child-1").unwrap();
    release_tx.send(()).unwrap();
    let _ = recv_event(&mut events_rx).await;
    let _ = recv_event(&mut events_rx).await;
    tokio::task::yield_now().await;
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );
    assert_eq!(runtime.background_child_count(), 1);

    let (mut notifications, notification_sink) = notification_channel();
    let handle = runtime
        .delegate_background(
            launcher.clone(),
            second_runner,
            fresh_spec(),
            "second work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            loom_subagent::BackgroundCallbacks::new(notification_sink),
        )
        .await
        .unwrap();
    assert_eq!(handle.child_session_id, "child-2");
    assert_eq!(launcher.spawns(), 2);
    assert_eq!(runtime.background_child_count(), 1);
    assert!(runtime.child_status("child-1").is_none());
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.child_session_id, "child-2");
    assert_eq!(notification.kind, ChildNotificationKind::Completed);
}

#[tokio::test(flavor = "current_thread")]
async fn prune_removes_finished_children_and_keeps_active_or_unwinding_ones() {
    let runtime = runtime_with(SubagentLimits::new(2, 5)).with_max_background_children(4);
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let active_runner = Arc::new(
        RecordingRunner::new(FinalizerControl::new())
            .run_result(Ok(completed("active", None)))
            .gate(release_rx),
    );
    let (mut events_rx, event_sink) = event_channel();
    let (_notifications, sink) = notification_channel();

    runtime
        .delegate_background(
            launcher.clone(),
            active_runner,
            fresh_spec(),
            "active work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone()).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    assert_eq!(runtime.background_child_count(), 1);
    assert_eq!(runtime.prune_background_children(), 0);
    assert_eq!(runtime.background_child_count(), 1);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );

    runtime.stop_child("child-1").unwrap();
    assert_eq!(runtime.prune_background_children(), 0);
    assert_eq!(runtime.background_child_count(), 1);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Interrupted
    );

    release_tx.send(()).unwrap();
    let _ = recv_event(&mut events_rx).await;
    let _ = recv_event(&mut events_rx).await;
    tokio::task::yield_now().await;
    assert_eq!(runtime.prune_background_children(), 1);
    assert_eq!(runtime.background_child_count(), 0);
    assert!(runtime.child_status("child-1").is_none());
    assert_eq!(runtime.prune_background_children(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn pending_resume_entries_are_not_pruned() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let runner = Arc::new(
        RecordingRunner::new(FinalizerControl::new())
            .run_result(Ok(completed("done", None)))
            .resume_result(Ok(completed("resumed", None)))
            .gate(release_rx)
            .steer_returns(false),
    );
    let (mut notifications, sink) = notification_channel();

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
    runtime.send_input("child-1", "continue").unwrap();
    assert_eq!(runtime.prune_background_children(), 0);
    assert_eq!(runtime.background_child_count(), 1);

    release_tx.send(()).unwrap();
    let first = recv_notification(&mut notifications).await;
    assert_eq!(first.text, "done");
    let second = recv_notification(&mut notifications).await;
    assert_eq!(second.text, "resumed");
    assert_eq!(runtime.prune_background_children(), 1);
    assert_eq!(runtime.background_child_count(), 0);
}

#[tokio::test(flavor = "current_thread")]
async fn registered_resumable_children_survive_prune_and_cap() {
    let runtime = runtime_with(SubagentLimits::new(2, 5)).with_max_background_children(2);
    let launcher = Arc::new(IdLauncher::new());
    let runner = Arc::new(
        RecordingRunner::new(FinalizerControl::new()).resume_result(Ok(completed("resumed", None))),
    );
    let (mut notifications, sink) = notification_channel();

    for child in ["c1", "c2"] {
        runtime
            .register_resumable_child(
                child,
                fresh_spec(),
                launcher.clone(),
                runner.clone(),
                loom_subagent::BackgroundCallbacks::new(sink.clone()),
            )
            .unwrap();
    }
    assert_eq!(runtime.background_child_count(), 2);
    assert_eq!(runtime.prune_background_children(), 0);
    assert_eq!(runtime.background_child_count(), 2);

    let error = runtime
        .register_resumable_child(
            "c3",
            fresh_spec(),
            launcher.clone(),
            runner.clone(),
            loom_subagent::BackgroundCallbacks::new(sink.clone()),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("background child limit 2 reached"),
        "{}",
        error.message
    );
    assert_eq!(runtime.background_child_count(), 2);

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
    assert!(
        error.message.contains("background child limit 2 reached"),
        "{}",
        error.message
    );
    assert_eq!(launcher.spawns(), 0);

    runtime.send_input("c1", "go").unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.child_session_id, "c1");
    assert_eq!(runtime.background_child_count(), 2);
    assert_eq!(runtime.prune_background_children(), 1);
    assert_eq!(runtime.background_child_count(), 1);
    assert!(runtime.child_status("c1").is_none());
    assert_eq!(
        runtime.child_status("c2").unwrap().state,
        ChildState::Interrupted
    );
}

#[tokio::test(flavor = "current_thread")]
async fn sequential_background_children_stay_bounded_by_cap() {
    let cap = 3;
    let runtime = runtime_with(SubagentLimits::new(1, 5)).with_max_background_children(cap);
    let launcher = Arc::new(IdLauncher::new());
    let mut scripted = RecordingRunner::new(FinalizerControl::new());
    for _ in 0..10 {
        scripted = scripted.run_result(Ok(completed("done", None)));
    }
    let runner = Arc::new(scripted);
    let (mut notifications, sink) = notification_channel();

    for _ in 0..10 {
        runtime
            .delegate_background(
                launcher.clone(),
                runner.clone(),
                fresh_spec(),
                "work",
                loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
                loom_subagent::BackgroundCallbacks::new(sink.clone()),
            )
            .await
            .unwrap();
        assert!(runtime.background_child_count() <= cap);
        let notification = recv_notification(&mut notifications).await;
        assert_eq!(notification.kind, ChildNotificationKind::Completed);
        assert!(runtime.background_child_count() <= cap);
    }
    assert_eq!(launcher.spawns(), 10);
    assert_eq!(runtime.background_child_count(), 1);
    assert_eq!(runtime.prune_background_children(), 1);
    assert_eq!(runtime.background_child_count(), 0);
}
