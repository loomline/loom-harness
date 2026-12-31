use std::sync::Arc;

use futures::channel::oneshot;
use tokio::sync::mpsc::unbounded_channel;

use loom_core::{CancellationToken, LoomError};
use loom_subagent::{
    ChildNotification, ChildNotificationKind, ChildSessionMode, ChildState, ChildStatus,
    SubAgentEvent, SubagentDefinition, SubagentLimits,
};

use super::support::{
    ControlledRunner, IdLauncher, completed, event_channel, event_recorder, fresh_spec,
    notification_channel, recv_event, recv_notification, runtime_with,
};

#[test]
fn notification_contract_serde_uses_snake_case() {
    let notification = ChildNotification {
        child_session_id: "child-1".to_string(),
        kind: ChildNotificationKind::Completed,
        text: "done".to_string(),
        definition: Some("worker".to_string()),
        diff_summary: Some("1 file changed".to_string()),
    };
    let value = serde_json::to_value(&notification).unwrap();
    assert_eq!(value["child_session_id"], "child-1");
    assert_eq!(value["kind"], "completed");
    assert_eq!(value["definition"], "worker");
    assert_eq!(value["diff_summary"], "1 file changed");
    let decoded: ChildNotification = serde_json::from_value(value).unwrap();
    assert_eq!(decoded, notification);

    for (state, expected) in [
        (ChildState::Running, "running"),
        (ChildState::Idle, "idle"),
        (ChildState::Failed, "failed"),
        (ChildState::TimedOut, "timed_out"),
        (ChildState::Interrupted, "interrupted"),
        (ChildState::Killed, "killed"),
    ] {
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            serde_json::json!(expected)
        );
    }
    assert_eq!(
        serde_json::to_value(ChildState::Paused {
            reason: loom_subagent::PauseReason::QuotaExhausted
        })
        .unwrap(),
        serde_json::json!({"paused": {"reason": "quota_exhausted"}})
    );
    assert_eq!(
        serde_json::to_value(ChildNotificationKind::Message).unwrap(),
        serde_json::json!("message")
    );
    let status = ChildStatus {
        child_session_id: "child-1".to_string(),
        state: ChildState::Running,
        phase: loom_subagent::ChildPhase::Running,
    };
    assert_eq!(
        serde_json::to_value(&status).unwrap(),
        serde_json::json!({"child_session_id": "child-1", "state": "running", "phase": "running"})
    );
}

#[tokio::test(flavor = "current_thread")]
async fn background_delegate_returns_handle_and_completes_with_events_and_notification() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let runner = Arc::new(
        ControlledRunner::new()
            .child_result(Ok(completed("background done", Some("1 file changed"))))
            .gate(release_rx)
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();
    let definition = SubagentDefinition::named("worker").with_timeout_ms(5_000);

    let handle = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "do work",
            loom_subagent::ChildTarget::new(&definition, 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    assert_eq!(handle.child_session_id, "child-1");
    assert_eq!(handle.state, ChildState::Running);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![SubAgentEvent::started("child-1", ChildSessionMode::Fresh)]
    );

    // The child is still blocked on its gate when the handle was returned.
    let call = entered_rx.recv().await.unwrap();
    assert_eq!(call.child_session_id, "child-1");
    assert_eq!(call.prompt, "do work");
    assert_eq!(call.definition, definition);
    assert_eq!(call.depth, 1);
    assert_eq!(call.max_turns, 5);
    assert_eq!(call.timeout_ms, Some(5_000));
    assert_eq!(launcher.spawns(), 1);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );

    release_tx.send(()).unwrap();
    let notification = recv_notification(&mut notifications).await;
    assert_eq!(
        notification,
        ChildNotification {
            child_session_id: "child-1".to_string(),
            kind: ChildNotificationKind::Completed,
            text: "background done".to_string(),
            definition: Some("worker".to_string()),
            diff_summary: Some("1 file changed".to_string()),
        }
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::completed("child-1", Some("background done".to_string())),
        ]
    );
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Idle
    );
}

#[tokio::test(flavor = "current_thread")]
async fn background_and_foreground_runs_share_the_concurrency_limit() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let (release_tx, release_rx) = oneshot::channel::<()>();
    let (entered_tx, mut entered_rx) = unbounded_channel();
    let background_runner = Arc::new(
        ControlledRunner::new()
            .child_result(Ok(completed("bg done", None)))
            .gate(release_rx)
            .with_entered(entered_tx),
    );
    let (mut notifications, sink) = notification_channel();

    let handle = runtime
        .delegate_background(
            launcher.clone(),
            background_runner.clone(),
            fresh_spec(),
            "background",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink),
        )
        .await
        .unwrap();
    assert_eq!(handle.child_session_id, "child-1");
    let _ = entered_rx.recv().await.unwrap();

    let foreground_runner =
        Arc::new(ControlledRunner::new().child_result(Ok(completed("fg done", None))));
    let foreground_probe = foreground_runner.clone();
    let foreground = runtime.delegate(
        launcher.as_ref(),
        foreground_runner.as_ref(),
        fresh_spec(),
        "foreground",
        CancellationToken::new(),
        loom_subagent::ForegroundCallbacks::default(),
    );
    let driver = async {
        tokio::task::yield_now().await;
        assert!(
            foreground_probe.child_calls.lock().unwrap().is_empty(),
            "foreground delegation must wait while the background child holds the permit"
        );
        release_tx.send(()).unwrap();
    };
    let (foreground_outcome, ()) = futures::join!(foreground, driver);
    let foreground_outcome = foreground_outcome.unwrap();
    assert_eq!(foreground_outcome.result.final_text, "fg done");
    assert_eq!(foreground_runner.child_calls.lock().unwrap().len(), 1);

    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Completed);
    assert_eq!(notification.child_session_id, "child-1");
    assert_eq!(notification.text, "bg done");
    assert_eq!(background_runner.child_calls.lock().unwrap().len(), 1);
}

#[tokio::test(flavor = "current_thread")]
async fn failed_runner_emits_failed_notification_and_state() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(IdLauncher::new());
    let runner =
        Arc::new(ControlledRunner::new().child_result(Err(LoomError::tool("child crashed"))));
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "work",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("worker"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();

    let notification = recv_notification(&mut notifications).await;
    assert_eq!(
        notification,
        ChildNotification {
            child_session_id: "child-1".to_string(),
            kind: ChildNotificationKind::Failed,
            text: "child crashed".to_string(),
            definition: Some("worker".to_string()),
            diff_summary: None,
        }
    );
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Failed
    );
    assert_eq!(
        *events.lock().unwrap(),
        vec![
            SubAgentEvent::started("child-1", ChildSessionMode::Fresh),
            SubAgentEvent::failed("child-1", "child crashed"),
        ]
    );
}

#[tokio::test(flavor = "current_thread")]
async fn timeout_cancels_child_token_and_emits_failed_notification() {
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
    let definition = SubagentDefinition::named("slow").with_timeout_ms(50);

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "slow work",
            loom_subagent::ChildTarget::new(&definition, 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap();
    let _ = entered_rx.recv().await.unwrap();
    let token = runner.token(0);

    let notification = recv_notification(&mut notifications).await;
    assert_eq!(notification.kind, ChildNotificationKind::Failed);
    assert!(
        notification.text.contains("timed out"),
        "{}",
        notification.text
    );
    assert!(notification.text.contains("50ms"), "{}", notification.text);
    assert!(token.is_cancelled(), "timeout must cancel the child token");
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::TimedOut
    );
    assert_eq!(
        recv_event(&mut events_rx).await,
        SubAgentEvent::started("child-1", ChildSessionMode::Fresh)
    );
    match recv_event(&mut events_rx).await {
        SubAgentEvent::Failed { error, .. } => {
            assert!(error.contains("timed out"), "{error}");
        }
        other => panic!("expected failed event, got {other:?}"),
    }
}
