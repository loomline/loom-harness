use std::sync::Arc;
use std::time::Duration;

use futures::channel::oneshot;

use loom_core::ErrorKind;
use loom_subagent::{
    ChildSessionMode, ChildState, SubAgentEvent, SubagentDefinition, SubagentLimits,
};

use crate::support::{
    TestLauncher, WaitingRunner, event_recorder, fresh_spec, notification_channel, runtime_with,
};

#[tokio::test(flavor = "current_thread")]
async fn duplicate_background_child_id_aborts_launch_and_keeps_existing_entry() {
    let runtime = runtime_with(SubagentLimits::new(2, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(WaitingRunner);
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "first",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone())
                .with_events(Some(event_sink.clone())),
        )
        .await
        .unwrap();
    let error = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "second",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
        )
        .await
        .unwrap_err();

    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(
        error.message.contains("already tracked"),
        "{}",
        error.message
    );
    assert_eq!(launcher.spawns(), 2);
    assert_eq!(launcher.aborts(), vec!["child-1".to_string()]);
    assert_eq!(
        runtime.child_status("child-1").unwrap().state,
        ChildState::Running
    );
    let recorded = events.lock().unwrap();
    assert_eq!(
        *recorded,
        vec![SubAgentEvent::started("child-1", ChildSessionMode::Fresh)]
    );
    assert!(notifications.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_after_background_launch_aborts_child_and_publishes_nothing() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let (entered_tx, entered_rx) = oneshot::channel();
    let (gate_tx, gate_rx) = oneshot::channel();
    let launcher = Arc::new(TestLauncher::with_gate("child-race", gate_rx, entered_tx));
    let runner = Arc::new(WaitingRunner);
    let (mut notifications, sink) = notification_channel();
    let (events, event_sink) = event_recorder();

    let definition = SubagentDefinition::named("subagent");
    let delegate = runtime.delegate_background(
        launcher.clone(),
        runner,
        fresh_spec(),
        "work",
        loom_subagent::ChildTarget::new(&definition, 1),
        loom_subagent::BackgroundCallbacks::new(sink).with_events(Some(event_sink)),
    );
    let driver = async {
        entered_rx.await.unwrap();
        runtime.shutdown();
        let _ = gate_tx.send(());
    };
    let (result, ()) = futures::join!(delegate, driver);
    let error = result.unwrap_err();

    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert_eq!(launcher.aborts(), vec!["child-race".to_string()]);
    assert!(runtime.child_status("child-race").is_none());
    assert!(events.lock().unwrap().is_empty());
    assert!(notifications.try_recv().is_err());
}

#[tokio::test(flavor = "current_thread")]
async fn shutdown_wakes_background_delegate_waiting_on_semaphore() {
    let runtime = runtime_with(SubagentLimits::new(1, 5));
    let launcher = Arc::new(TestLauncher::new("child-1"));
    let runner = Arc::new(WaitingRunner);
    let (mut notifications, sink) = notification_channel();

    let handle = runtime
        .delegate_background(
            launcher.clone(),
            runner.clone(),
            fresh_spec(),
            "first",
            loom_subagent::ChildTarget::new(&SubagentDefinition::named("subagent"), 1),
            loom_subagent::BackgroundCallbacks::new(sink.clone()),
        )
        .await
        .unwrap();
    assert_eq!(handle.child_session_id, "child-1");

    let definition = SubagentDefinition::named("subagent");
    let delegate = runtime.delegate_background(
        launcher.clone(),
        runner.clone(),
        fresh_spec(),
        "second",
        loom_subagent::ChildTarget::new(&definition, 1),
        loom_subagent::BackgroundCallbacks::new(sink),
    );
    let driver = async {
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(launcher.spawns(), 1);
        runtime.shutdown();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        futures::join!(delegate, driver)
    })
    .await
    .expect("shutdown must wake the semaphore waiter");
    let error = result.unwrap_err();
    assert_eq!(error.kind, ErrorKind::InvalidRequest);
    assert!(error.message.contains("shut down"), "{}", error.message);
    assert_eq!(launcher.spawns(), 1);
    assert!(notifications.try_recv().is_err());
}
