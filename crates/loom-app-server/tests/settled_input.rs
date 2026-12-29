mod common;
mod support;

use std::sync::Arc;
use std::time::Duration;

use common::{create_session, prompt_params};
use loom_app_server::WakeInput;
use loom_core::{AgentEndReason, AgentInput, Message, Role};
use loom_protocol::SessionEvent;
use loom_session::{EntryKind, ExtensionInputVisibility, SessionStore};
use serde_json::json;
use support::{
    Behavior, assistant_texts, collect_agent_ends, error_kind, history_texts, snapshot_texts,
    spawn_support_server, user_texts,
};
use tokio::sync::Notify;

#[tokio::test]
async fn queue_only_wake_input_queues_behind_active_turn_and_runs_after() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    env.hooks.push_behavior(Behavior::Gated {
        started: started.clone(),
        release: release.clone(),
        reply: "first reply".to_string(),
    });
    env.hooks
        .push_behavior(Behavior::Reply("queued reply".to_string()));
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("first turn started");

    env.hooks
        .queue_wake_input(WakeInput::new(AgentInput::text("queue-only")).queue_only());
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        env.hooks.steers.lock().unwrap().is_empty(),
        "queue_only wake input must not steer the active turn"
    );
    assert!(
        env.hooks.wake_runs.lock().unwrap().is_empty(),
        "queue_only wake input must wait for the active turn"
    );

    release.notify_one();
    let events = collect_agent_ends(&mut client, 2).await;
    assert_eq!(user_texts(&events), vec!["first", "queue-only"]);
    assert_eq!(
        assistant_texts(&events),
        vec!["first reply", "queued reply"]
    );
    let wake_runs = env.hooks.wake_runs.lock().unwrap().clone();
    assert_eq!(wake_runs.len(), 1);
    assert!(format!("{:?}", wake_runs[0]).contains("queue-only"));
    assert_eq!(env.hooks.run_inputs.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn pending_user_input_flag_tracks_follow_ups_and_pending_steers() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    env.hooks.wait_pending_flag(false).await;

    let list_started = Arc::new(Notify::new());
    let list_release = Arc::new(Notify::new());
    *env.hooks.list_commands_gate.lock().unwrap() =
        Some((list_started.clone(), list_release.clone()));
    let turn_started = Arc::new(Notify::new());
    let turn_release = Arc::new(Notify::new());
    env.hooks.push_behavior(Behavior::Gated {
        started: turn_started.clone(),
        release: turn_release.clone(),
        reply: "base reply".to_string(),
    });
    env.hooks
        .push_behavior(Behavior::Reply("queued reply".to_string()));

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "base", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(1), list_started.notified())
        .await
        .expect("turn task blocked before installing steer handle");

    // The active turn has no steer sink yet, so a steer becomes pending input.
    let steered = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "early steer", "steer"),
        )
        .await;
    assert_eq!(steered["queued"], true);
    env.hooks.wait_pending_flag(true).await;

    *env.hooks.list_commands_gate.lock().unwrap() = None;
    list_release.notify_one();
    tokio::time::timeout(Duration::from_secs(1), turn_started.notified())
        .await
        .expect("turn started after gate release");
    env.hooks.wait_pending_flag(false).await;
    assert_eq!(env.hooks.steers.lock().unwrap().len(), 1);

    // A busy follow-up is also pending user input until it is promoted.
    let queued = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "queued later", "follow_up"),
        )
        .await;
    assert_eq!(queued["queued"], true);
    env.hooks.wait_pending_flag(true).await;

    turn_release.notify_one();
    let events = collect_agent_ends(&mut client, 2).await;
    // Steers are no longer eagerly synthesized on submit; this mock backend
    // records delivered steers in `env.hooks.steers` without echoing MessageEnd.
    assert_eq!(user_texts(&events), vec!["base", "queued later"]);
    assert_eq!(assistant_texts(&events), vec!["base reply", "queued reply"]);
    env.hooks.wait_pending_flag(false).await;
}

#[tokio::test]
async fn settled_notifies_only_after_last_queued_follow_up() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    env.hooks.push_behavior(Behavior::Gated {
        started: started.clone(),
        release: release.clone(),
        reply: "first reply".to_string(),
    });
    env.hooks
        .push_behavior(Behavior::Reply("second reply".to_string()));

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("first turn started");
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "second", "follow_up"),
        )
        .await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert!(
        env.hooks.settled_calls().is_empty(),
        "active turn with queued follow-up is not settled"
    );

    release.notify_one();
    let events = collect_agent_ends(&mut client, 2).await;
    assert_eq!(user_texts(&events), vec!["first", "second"]);
    assert_eq!(
        assistant_texts(&events),
        vec!["first reply", "second reply"]
    );

    let calls = env.hooks.wait_settled_calls(1).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    let calls_after = env.hooks.settled_calls();
    assert_eq!(
        calls_after.len(),
        1,
        "first turn must not settle between follow-ups: {calls_after:?}"
    );
    assert_eq!(calls[0].reason, Some(AgentEndReason::Completed));
    assert!(calls[0].error.is_none());
}

#[tokio::test]
async fn settled_reports_error_reason_and_error() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    env.hooks.push_behavior(Behavior::Fail(error_kind()));
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "fail", "follow_up"),
        )
        .await;
    let _ = collect_agent_ends(&mut client, 1).await;

    let calls = env.hooks.wait_settled_calls(1).await;
    assert_eq!(calls[0].reason, Some(AgentEndReason::Error));
    assert_eq!(calls[0].error, Some(error_kind()));
}

#[tokio::test]
async fn deleted_runtime_does_not_notify_settled() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    env.hooks.push_behavior(Behavior::Gated {
        started: started.clone(),
        release: release.clone(),
        reply: "never".to_string(),
    });
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "delete me", "follow_up"),
        )
        .await;
    tokio::time::timeout(Duration::from_secs(1), started.notified())
        .await
        .expect("turn started");

    client
        .call("session/delete", json!({"session_id": session_id}))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        env.hooks.settled_calls().is_empty(),
        "deleted runtime must not dispatch settled: {:?}",
        env.hooks.settled_calls()
    );
}

#[tokio::test]
async fn settled_admitted_wake_input_starts_a_wake_turn() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    env.hooks
        .push_behavior(Behavior::Reply("first reply".to_string()));
    env.hooks
        .push_behavior(Behavior::Reply("continued reply".to_string()));
    env.hooks
        .queue_settled_wake(WakeInput::new(AgentInput::text("continue")));

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "start", "follow_up"),
        )
        .await;
    let events = collect_agent_ends(&mut client, 2).await;
    assert_eq!(user_texts(&events), vec!["start", "continue"]);
    assert_eq!(
        assistant_texts(&events),
        vec!["first reply", "continued reply"]
    );
    let wake_runs = env.hooks.wake_runs.lock().unwrap().clone();
    assert_eq!(wake_runs.len(), 1);
    assert!(format!("{:?}", wake_runs[0]).contains("continue"));
    assert_eq!(env.hooks.run_inputs.lock().unwrap().len(), 1);

    let calls = env.hooks.wait_settled_calls(2).await;
    assert_eq!(calls[0].reason, Some(AgentEndReason::Completed));
    assert!(calls[0].error.is_none());
    assert_eq!(calls[1].reason, Some(AgentEndReason::Completed));
}

#[tokio::test]
async fn model_only_entry_backed_wake_input_emits_no_user_message() {
    let (mut client, _handle, env) = spawn_support_server();
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    env.store()
        .append(
            &session_id,
            EntryKind::ExtensionInput {
                extension: "loom-goal".to_string(),
                source: "extension:loom-goal".to_string(),
                trigger: "auto_continue".to_string(),
                visibility: ExtensionInputVisibility::ModelOnly,
                idempotency_key: "hidden-wake".to_string(),
                message: Message::user("hidden continuation"),
            },
        )
        .unwrap();
    env.hooks
        .push_behavior(Behavior::Reply("model-only reply".to_string()));
    env.hooks
        .queue_wake_input(WakeInput::entry_backed(AgentInput::default()));

    let events = collect_agent_ends(&mut client, 1).await;
    assert_eq!(user_texts(&events), Vec::<String>::new());
    assert!(
        !events.iter().any(|params| matches!(
            params.event,
            SessionEvent::MessageStart {
                role: Role::User,
                ..
            }
        )),
        "model-only entry-backed wake input must not emit a user message start"
    );
    assert_eq!(assistant_texts(&events), vec!["model-only reply"]);
    let wake_runs = env.hooks.wake_runs.lock().unwrap().clone();
    assert_eq!(wake_runs.len(), 1);
    assert!(wake_runs[0].is_empty());

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(snapshot_texts(&loaded), vec!["model-only reply"]);
    let history = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 100}),
        )
        .await;
    assert_eq!(history_texts(&history), vec!["model-only reply"]);
}
