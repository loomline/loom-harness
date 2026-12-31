use crate::goal_support;
use std::sync::Arc;

use crate::goal_support::{
    MockUiBroker, call_tool, command, extension_inputs, goal, goal_config, goal_snapshot,
    goal_status, goal_tokens, provider, result_text, session_with, session_with_config,
    verification_records, wait_status, wait_until, workspace,
};
use loom_app_server::ExtensionUiBroker;
use loom_session::ExtensionInputVisibility;
use serde_json::{Value, json};

fn parse_tool_json(result: &loom_core::ToolResult) -> Value {
    assert!(
        !result.is_error,
        "tool returned error: {}",
        result_text(result)
    );
    serde_json::from_str(&result_text(result)).expect("tool returned JSON")
}

fn assert_model_only_wake(session: &mut loom_coding_agent::session::CodingSession, trigger: &str) {
    let wake = session.take_extension_wake_inputs();
    assert_eq!(wake.len(), 1, "expected one admitted extension wake input");
    assert!(wake[0].entry_backed);
    assert!(wake[0].reserved_slot);
    assert!(!wake[0].queue_only);
    assert!(
        wake[0].input.is_empty(),
        "model_only wake inputs hide their content from the user"
    );
    let inputs = extension_inputs(session);
    let last = inputs.last().expect("persisted extension input");
    assert_eq!(last.extension, "loom-goal");
    assert_eq!(last.source, "extension:loom-goal");
    assert_eq!(last.trigger, trigger);
    assert_eq!(last.visibility, ExtensionInputVisibility::ModelOnly);
    assert!(last.key.starts_with("goal:"));
}

#[tokio::test]
async fn create_get_goal_and_unfinished_guard() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let session = session_with(&ws, provider);

    let created = parse_tool_json(
        &call_tool(
            &session,
            "create_goal",
            json!({"objective": "Ship the goal plugin", "token_budget": 500}),
        )
        .await,
    );
    assert_eq!(created["objective"], "Ship the goal plugin");
    assert_eq!(created["status"], "active");
    assert_eq!(created["token_budget"], 500);
    assert_eq!(created["tokens_used"], 0);
    assert_eq!(created["iterations"], 0);
    assert_eq!(created["pending_continuation"], false);
    let id = created["id"].as_str().unwrap().to_string();

    let snapshot = goal_snapshot(&session).expect("goal state snapshot");
    assert_eq!(snapshot.extension, "loom-goal");
    assert_eq!(snapshot.key, "goal");
    let status = snapshot.status.expect("state status line");
    assert!(
        status.text.starts_with("active 0/500 tok 0t"),
        "{}",
        status.text
    );
    assert_eq!(status.level, loom_session::ExtensionStateLevel::Info);

    let fetched = parse_tool_json(&call_tool(&session, "get_goal", json!({})).await);
    assert_eq!(fetched["id"], id);
    assert_eq!(fetched["objective"], "Ship the goal plugin");
    assert_eq!(fetched["status"], "active");
    assert_eq!(fetched["tokens_used"], 0);
    assert_eq!(fetched["iterations"], 0);
    assert_eq!(fetched["verification_status"], "none");
    assert_eq!(fetched["verifications"], json!({}));
    assert_eq!(fetched["verification"], Value::Null);

    let duplicate = call_tool(&session, "create_goal", json!({"objective": "another"})).await;
    assert!(duplicate.is_error);
    assert!(result_text(&duplicate).contains("unfinished goal already exists"));
    assert_eq!(goal(&session).unwrap()["objective"], "Ship the goal plugin");

    // Invalid arguments are rejected with tool errors and no state change.
    let empty = call_tool(&session, "create_goal", json!({"objective": "   "})).await;
    assert!(empty.is_error);
    let bad_budget = call_tool(
        &session,
        "create_goal",
        json!({"objective": "x", "token_budget": 0}),
    )
    .await;
    assert!(bad_budget.is_error);
    assert_eq!(goal(&session).unwrap()["id"], id);
}

#[tokio::test]
async fn update_goal_complete_starts_verifier_and_rejects_paused_and_invalid_actions() {
    let (_dir, ws) = workspace();
    let provider = provider();
    provider.push_verifier_pending();
    let session = session_with(&ws, provider.clone());

    let no_goal = call_tool(&session, "update_goal", json!({"action": "complete"})).await;
    assert!(no_goal.is_error);
    assert!(result_text(&no_goal).contains("no goal exists"));

    parse_tool_json(&call_tool(&session, "create_goal", json!({"objective": "verify me"})).await);
    for (args, expected) in [
        (
            json!({"action": "paused"}),
            "paused requires explicit /goal pause",
        ),
        (
            json!({"action": "blocked"}),
            "blocked requires a non-empty reason",
        ),
        (
            json!({"action": "blocked", "reason": "  "}),
            "blocked requires a non-empty reason",
        ),
    ] {
        let result = call_tool(&session, "update_goal", args.clone()).await;
        assert!(result.is_error, "expected error for {args}");
        assert!(
            result_text(&result).contains(expected),
            "{}",
            result_text(&result)
        );
    }
    let unknown = call_tool(&session, "update_goal", json!({"action": "other"})).await;
    assert!(unknown.is_error);
    assert!(result_text(&unknown).contains("unknown action"));
    assert_eq!(goal_status(&session).as_deref(), Some("active"));

    let started = call_tool(&session, "update_goal", json!({"action": "complete"})).await;
    assert!(!started.is_error);
    assert!(
        result_text(&started).starts_with("verification started: v-"),
        "{}",
        result_text(&started)
    );
    wait_until(|| provider.verifier_request_count() == 1).await;
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "active");
    assert_eq!(value["verification"]["status"], "started");
    assert_eq!(value["verifications"][0]["status"], "started");

    let again = call_tool(&session, "update_goal", json!({"action": "complete"})).await;
    assert!(!again.is_error);
    assert!(result_text(&again).starts_with("verification already in progress: v-"));
    assert_eq!(provider.verifier_request_count(), 1);
}

#[tokio::test]
async fn create_goal_succeeds_after_clear_and_after_verified_completion() {
    let (_dir, ws) = workspace();
    let provider = provider();
    provider.push_verifier_text(r#"{"passed":true}"#);
    let mut session = session_with(&ws, provider.clone());

    let first =
        parse_tool_json(&call_tool(&session, "create_goal", json!({"objective": "first"})).await);
    assert_eq!(command(&mut session, "clear").await, "goal cleared");
    assert!(goal(&session).is_none());
    let snapshot = goal_snapshot(&session).expect("cleared state snapshot");
    assert_eq!(snapshot.value["cleared"], true);
    assert!(snapshot.status.is_none());

    let second =
        parse_tool_json(&call_tool(&session, "create_goal", json!({"objective": "second"})).await);
    assert_ne!(second["id"], first["id"]);
    assert_eq!(second["objective"], "second");

    let started = call_tool(&session, "update_goal", json!({"action": "complete"})).await;
    assert!(!started.is_error, "{}", result_text(&started));
    let completed = wait_status(&session, "complete").await;
    assert_eq!(completed["verification"]["status"], "passed");
    let records = verification_records(&session);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["status"], "started");
    assert_eq!(records[1]["status"], "passed");
    assert_eq!(records[1]["passed"], true);
    let summary = parse_tool_json(&call_tool(&session, "get_goal", json!({})).await);
    assert_eq!(summary["status"], "complete");
    assert_eq!(summary["verification"]["status"], "passed");
    assert_eq!(summary["verifications"][0]["status"], "passed");
    let snapshot = goal_snapshot(&session).unwrap();
    assert_eq!(
        snapshot.status.unwrap().level,
        loom_session::ExtensionStateLevel::Success
    );

    let third =
        parse_tool_json(&call_tool(&session, "create_goal", json!({"objective": "third"})).await);
    assert_eq!(third["objective"], "third");
    assert_ne!(third["id"], second["id"]);
    let message = command(&mut session, "status").await;
    assert!(message.contains("Objective: third"));
}

#[tokio::test]
async fn update_goal_blocked_audit_same_reason_blocks_and_different_reason_resets() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let session = session_with(&ws, provider);

    parse_tool_json(&call_tool(&session, "create_goal", json!({"objective": "audit"})).await);
    let first = call_tool(
        &session,
        "update_goal",
        json!({"action": "blocked", "reason": "waiting on CI"}),
    )
    .await;
    assert!(!first.is_error);
    assert!(result_text(&first).contains("(1/3)"));
    assert_eq!(goal(&session).unwrap()["blocker_turns"], 1);

    let other = call_tool(
        &session,
        "update_goal",
        json!({"action": "blocked", "reason": "missing access"}),
    )
    .await;
    assert!(!other.is_error);
    assert!(result_text(&other).contains("(1/3)"));
    let value = goal(&session).unwrap();
    assert_eq!(value["blocker_reason"], "missing access");
    assert_eq!(value["blocker_turns"], 1);

    let second = call_tool(
        &session,
        "update_goal",
        json!({"action": "blocked", "reason": "missing access"}),
    )
    .await;
    assert!(result_text(&second).contains("(2/3)"));
    assert_eq!(goal_status(&session).as_deref(), Some("active"));

    let third = call_tool(
        &session,
        "update_goal",
        json!({"action": "blocked", "reason": "missing access"}),
    )
    .await;
    assert_eq!(result_text(&third), "Goal blocked: missing access");
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "blocked");
    assert_eq!(value["blocker_reason"], "missing access");
    assert_eq!(
        goal_snapshot(&session).unwrap().status.unwrap().level,
        loom_session::ExtensionStateLevel::Error
    );

    let after = call_tool(&session, "update_goal", json!({"action": "complete"})).await;
    assert!(after.is_error);
    assert!(result_text(&after).contains("no active goal"));
}

#[tokio::test]
async fn goal_commands_lifecycle_and_continuation_wake_inputs() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider);

    let empty = command(&mut session, "").await;
    assert_eq!(empty, "No active goal.");
    let status_empty = command(&mut session, "status").await;
    assert_eq!(status_empty, "No active goal.");

    let output = command(&mut session, "ship the release").await;
    assert_eq!(output, "Goal set: ship the release");
    assert_eq!(goal_status(&session).as_deref(), Some("active"));
    let first_id = goal(&session).unwrap()["id"].as_str().unwrap().to_string();
    // The ExtensionInput entry is persisted before the wake input is taken.
    let persisted = extension_inputs(&session);
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].key, format!("goal:{first_id}:cont:1"));
    assert!(goal_support::message_text(&persisted[0].message).contains("ship the release"));
    assert_model_only_wake(&mut session, "goal_start");

    let status = command(&mut session, "status").await;
    assert!(status.contains("Objective: ship the release"));
    assert!(status.contains("Status: active"));
    assert!(status.contains("Tokens: 0"));
    assert!(status.contains("Iterations: 0"));
    assert!(status.contains("Verification: none"));
    let bare = command(&mut session, "").await;
    assert!(bare.contains("Objective: ship the release"));

    for args in ["set another", "replace"] {
        let rejected = command(&mut session, args).await;
        if args == "set another" {
            assert!(rejected.contains("unfinished goal already exists"));
            assert!(rejected.contains("/goal replace"));
        } else {
            assert!(rejected.contains("must not be empty"));
        }
        assert_eq!(goal(&session).unwrap()["objective"], "ship the release");
    }

    let replaced = command(&mut session, "replace fix the release").await;
    assert_eq!(replaced, "Goal replaced: fix the release");
    let value = goal(&session).unwrap();
    assert_eq!(value["objective"], "fix the release");
    assert_ne!(value["id"], first_id.as_str());
    assert_eq!(extension_inputs(&session).len(), 2);
    assert_model_only_wake(&mut session, "goal_start");

    let paused = command(&mut session, "pause").await;
    assert_eq!(paused, "Goal paused.");
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "paused");
    assert_eq!(value["pause_reason"], "user");
    assert!(session.take_extension_wake_inputs().is_empty());
    let pause_again = command(&mut session, "pause").await;
    assert!(pause_again.contains("not active"));

    let resumed = command(&mut session, "resume").await;
    assert_eq!(resumed, "Goal resumed.");
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "active");
    assert!(value.get("pause_reason").is_none_or(Value::is_null));
    assert_model_only_wake(&mut session, "goal_continue");

    for invalid in ["budget", "budget 0", "budget abc", "budget -3"] {
        let output = command(&mut session, invalid).await;
        assert!(
            output.contains("Usage: /goal budget <positive integer>"),
            "{invalid}: {output}"
        );
    }
    let budget = command(&mut session, "budget 50").await;
    assert_eq!(budget, "Goal budget set to 50; active 0/50 tok 0t");
    assert_eq!(goal(&session).unwrap()["token_budget"], 50);
    let status = command(&mut session, "status").await;
    assert!(status.contains("Tokens: 0 / 50"));

    let cleared = command(&mut session, "clear").await;
    assert_eq!(cleared, "goal cleared");
    assert!(goal(&session).is_none());
    let cleared_again = command(&mut session, "clear").await;
    assert_eq!(cleared_again, "goal cleared");
    assert_eq!(command(&mut session, "pause").await, "No goal to pause.");
    assert_eq!(command(&mut session, "resume").await, "No goal to resume.");
    assert_eq!(
        command(&mut session, "budget 5").await,
        "No goal to set a budget for."
    );
}

#[tokio::test]
async fn goal_commands_reject_unfinished_set_and_allow_set_after_complete() {
    let (_dir, ws) = workspace();
    let provider = provider();
    provider.push_verifier_text(r#"{"passed":true}"#);
    let mut session = session_with(&ws, provider.clone());

    assert_eq!(command(&mut session, "alpha").await, "Goal set: alpha");
    assert_model_only_wake(&mut session, "goal_start");
    let rejected = command(&mut session, "set beta").await;
    assert!(rejected.contains("unfinished goal already exists"));
    assert_eq!(goal(&session).unwrap()["objective"], "alpha");

    let started = call_tool(&session, "update_goal", json!({"action": "complete"})).await;
    assert!(!started.is_error);
    wait_status(&session, "complete").await;
    let after_complete = command(&mut session, "set beta").await;
    assert_eq!(after_complete, "Goal set: beta");
    assert_eq!(goal_status(&session).as_deref(), Some("active"));
    assert_model_only_wake(&mut session, "goal_start");
}

#[tokio::test]
async fn plan_mode_rejects_mutating_commands_with_zero_side_effects() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider);

    assert_eq!(command(&mut session, "ship it").await, "Goal set: ship it");
    assert_model_only_wake(&mut session, "goal_start");
    let baseline = goal(&session).unwrap();
    let baseline_id = baseline["id"].as_str().unwrap().to_string();
    let baseline_inputs = extension_inputs(&session).len();
    let baseline_records = verification_records(&session).len();

    session.set_plan_mode(true);
    assert!(session.is_plan_mode());

    for args in [
        "new objective",
        "set new objective",
        "replace new objective",
        "budget 999",
        "resume",
    ] {
        let output = command(&mut session, args).await;
        assert!(
            output.contains("Cannot run /goal"),
            "plan mode should reject `{args}`, got `{output}`"
        );
        assert!(output.contains("plan mode"));
        assert_eq!(
            goal(&session).unwrap(),
            baseline,
            "no state side effect for `{args}`"
        );
        assert_eq!(extension_inputs(&session).len(), baseline_inputs);
        assert_eq!(verification_records(&session).len(), baseline_records);
        assert!(session.take_extension_wake_inputs().is_empty());
        assert!(session.take_extension_errors().is_empty());
    }

    // Bare `/goal` is a status read and must not be rejected in plan mode.
    let bare = command(&mut session, "").await;
    assert!(
        bare.contains("Objective: ship it"),
        "bare /goal output: {bare}"
    );
    assert_eq!(goal(&session).unwrap(), baseline);

    let status = command(&mut session, "status").await;
    assert!(status.contains("Objective: ship it"));
    assert!(status.contains("Status: active"));
    assert_eq!(goal(&session).unwrap()["id"], baseline_id);

    let paused = command(&mut session, "pause").await;
    assert_eq!(paused, "Goal paused.");
    assert_eq!(goal_status(&session).as_deref(), Some("paused"));

    let cleared = command(&mut session, "clear").await;
    assert_eq!(cleared, "goal cleared");
    assert!(goal(&session).is_none());
}

#[tokio::test]
async fn plan_mode_blocks_resume_and_edit_save_but_allows_edit_clear() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider);
    assert_eq!(command(&mut session, "ship it").await, "Goal set: ship it");
    assert_model_only_wake(&mut session, "goal_start");
    assert_eq!(command(&mut session, "pause").await, "Goal paused.");
    let paused = goal(&session).unwrap();
    let inputs_before = extension_inputs(&session).len();

    session.set_plan_mode(true);
    let rejected_resume = command(&mut session, "resume").await;
    assert!(rejected_resume.contains("Cannot run /goal resume in plan mode"));
    assert_eq!(goal(&session).unwrap(), paused);
    assert_eq!(extension_inputs(&session).len(), inputs_before);
    assert!(session.take_extension_wake_inputs().is_empty());

    let save_broker = MockUiBroker::submitted(json!({
        "objective": "replaced in plan mode",
        "token_budget": "42",
        "action": "save",
    }));
    session.set_extension_ui_broker(Some(save_broker.clone() as Arc<dyn ExtensionUiBroker>));
    let edit = command(&mut session, "edit").await;
    assert_eq!(edit, "Cannot save goal edits in plan mode.");
    assert_eq!(goal(&session).unwrap(), paused);
    assert_eq!(extension_inputs(&session).len(), inputs_before);
    assert!(session.take_extension_wake_inputs().is_empty());
    assert_eq!(save_broker.show_count(), 1);
    let (shown_extension, shown_title) = {
        let shows = save_broker.shows.lock().unwrap();
        (shows[0].extension.clone(), shows[0].document.title.clone())
    };
    assert_eq!(shown_extension.as_str(), "loom-goal");
    assert_eq!(shown_title.as_deref(), Some("Goal"));

    let clear_broker = MockUiBroker::submitted(json!({"action": "clear"}));
    session.set_extension_ui_broker(Some(clear_broker.clone() as Arc<dyn ExtensionUiBroker>));
    let cleared = command(&mut session, "edit").await;
    assert_eq!(cleared, "goal cleared");
    assert!(goal(&session).is_none());
    assert_eq!(clear_broker.show_count(), 1);
}

#[tokio::test]
async fn goal_edit_ui_submit_cancel_validation_and_missing_broker() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider);

    // No broker installed: the command reports unavailable UI instead of panicking.
    let unavailable = command(&mut session, "edit").await;
    assert!(
        unavailable.starts_with("Goal edit UI is unavailable:"),
        "{unavailable}"
    );
    assert!(goal(&session).is_none());

    let broker = MockUiBroker::submitted(json!({
        "objective": "edited objective",
        "token_budget": "120",
        "action": "save",
    }));
    session.set_extension_ui_broker(Some(broker.clone() as Arc<dyn ExtensionUiBroker>));
    let created = command(&mut session, "edit").await;
    assert_eq!(created, "Goal set: edited objective");
    let value = goal(&session).unwrap();
    assert_eq!(value["objective"], "edited objective");
    assert_eq!(value["token_budget"], 120);
    assert_model_only_wake(&mut session, "goal_start");
    assert_eq!(broker.show_count(), 1);

    let update_broker = MockUiBroker::submitted(json!({
        "objective": "edited again",
        "token_budget": "",
        "action": "save",
    }));
    session.set_extension_ui_broker(Some(update_broker.clone() as Arc<dyn ExtensionUiBroker>));
    let updated = command(&mut session, "edit").await;
    assert_eq!(updated, "Goal updated.");
    let value = goal(&session).unwrap();
    assert_eq!(value["objective"], "edited again");
    assert!(value.get("token_budget").is_none_or(Value::is_null));
    assert!(session.take_extension_wake_inputs().is_empty());

    let bad_broker = MockUiBroker::submitted(json!({
        "objective": "",
        "token_budget": "",
        "action": "save",
    }));
    session.set_extension_ui_broker(Some(bad_broker.clone() as Arc<dyn ExtensionUiBroker>));
    assert_eq!(
        command(&mut session, "edit").await,
        "Goal objective must not be empty."
    );

    let bad_budget = MockUiBroker::submitted(json!({
        "objective": "x",
        "token_budget": "seven",
        "action": "save",
    }));
    session.set_extension_ui_broker(Some(bad_budget.clone() as Arc<dyn ExtensionUiBroker>));
    assert_eq!(
        command(&mut session, "edit").await,
        "Token budget must be a positive integer."
    );
    assert_eq!(goal(&session).unwrap()["objective"], "edited again");

    let cancelled = MockUiBroker::cancelled();
    session.set_extension_ui_broker(Some(cancelled.clone() as Arc<dyn ExtensionUiBroker>));
    assert_eq!(command(&mut session, "edit").await, "Goal edit cancelled.");
    assert_eq!(goal(&session).unwrap()["objective"], "edited again");
    assert_eq!(cancelled.show_count(), 1);

    let clear_broker = MockUiBroker::submitted(json!({"action": "clear"}));
    session.set_extension_ui_broker(Some(clear_broker.clone() as Arc<dyn ExtensionUiBroker>));
    assert_eq!(command(&mut session, "edit").await, "goal cleared");
    assert!(goal(&session).is_none());
}

#[tokio::test]
async fn goal_config_schema_validates_integer_settings() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with_config(
        &ws,
        goal_config(json!({"blocker_audit_turns": 1})),
        provider,
    );
    assert!(session.take_extension_errors().is_empty());
    parse_tool_json(&call_tool(&session, "create_goal", json!({"objective": "audit one"})).await);
    let result = call_tool(
        &session,
        "update_goal",
        json!({"action": "blocked", "reason": "stuck"}),
    )
    .await;
    assert_eq!(result_text(&result), "Goal blocked: stuck");
    assert_eq!(goal_status(&session).as_deref(), Some("blocked"));
    assert_eq!(goal_tokens(&session), 0);
}
