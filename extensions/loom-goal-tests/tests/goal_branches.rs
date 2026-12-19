mod goal_support;

use std::sync::atomic::Ordering;

use goal_support::{
    all_entries, assistant_text_with_usage, call_tool, command, context_messages, extension_inputs,
    goal, goal_config, goal_status, goal_tokens, message_text, path_entries, provider,
    request_text, result_text, run_turn, session_with_config, usage, verification_records,
    wait_goal, wait_status, wait_until, workspace,
};
use loom_coding_agent::session::CodingSession;
use loom_core::{AgentEndReason, LoomError};
use serde_json::{Value, json};

fn parse_tool_json(result: &loom_core::ToolResult) -> Value {
    assert!(
        !result.is_error,
        "tool returned error: {}",
        result_text(result)
    );
    serde_json::from_str(&result_text(result)).expect("tool returned JSON")
}

async fn create_goal(session: &CodingSession, args: Value) -> Value {
    parse_tool_json(&call_tool(session, "create_goal", args).await)
}

async fn complete_goal(session: &CodingSession) {
    let result = call_tool(session, "update_goal", json!({"action": "complete"})).await;
    assert!(!result.is_error, "{}", result_text(&result));
    assert!(
        result_text(&result).starts_with("verification started: v-"),
        "{}",
        result_text(&result)
    );
}

fn find_goal(session: &CodingSession, extra: impl FnOnce(&Value) -> bool) -> Value {
    let result = futures::executor::block_on(call_tool(session, "get_goal", json!({})));
    assert!(!result.is_error, "{}", result_text(&result));
    let summary: Value = serde_json::from_str(&result_text(&result)).expect("goal JSON");
    assert!(extra(&summary), "unexpected goal summary: {summary}");
    summary
}

#[tokio::test]
async fn active_goal_cold_resume_preserves_state_and_hydrates_request_context() {
    let (_dir, ws) = workspace();
    let first_provider = provider();
    let mut session = session_with_config(&ws, goal_config(json!({})), first_provider.clone());
    let created = create_goal(
        &session,
        json!({"objective": "survive cold resume", "token_budget": 500}),
    )
    .await;
    let goal_id = created["id"].as_str().unwrap().to_string();
    first_provider.push_turn(assistant_text_with_usage("worked", usage(6, 4)));
    assert_eq!(
        run_turn(&mut session, "work on it").await,
        AgentEndReason::Completed
    );
    assert_eq!(goal_tokens(&session), 10);
    assert_eq!(goal(&session).unwrap()["iterations"], 1);
    let session_id = session.session_id().to_string();
    drop(session);

    let resumed_provider = provider();
    let mut resumed = CodingSession::resume_with_provider(
        &ws,
        goal_config(json!({})),
        &session_id,
        resumed_provider.clone(),
    )
    .unwrap();
    assert!(resumed.take_extension_errors().is_empty());
    let value = wait_goal(&resumed, |value| value["status"] == "active").await;
    assert_eq!(value["id"], goal_id);
    assert_eq!(value["objective"], "survive cold resume");
    assert_eq!(value["token_budget"], 500);
    assert_eq!(value["tokens_used"], 10);
    assert_eq!(value["iterations"], 1);
    assert_eq!(value["pending_continuation"], false);
    assert!(extension_inputs(&resumed).is_empty());
    assert!(resumed.take_extension_wake_inputs().is_empty());
    assert!(resumed_provider.requests().is_empty());

    // The resumed plugin regenerates request context from durable state.
    resumed_provider.push_turn(assistant_text_with_usage("continued", usage(0, 0)));
    assert_eq!(
        run_turn(&mut resumed, "continue").await,
        AgentEndReason::Completed
    );
    let requests = resumed_provider.turn_requests();
    assert_eq!(requests.len(), 1);
    let context = context_messages(&requests[0]);
    assert_eq!(context.len(), 2);
    assert!(message_text(context[0]).contains("survive cold resume"));
    assert!(message_text(context[1]).contains("tokens used: 10"));
    assert!(request_text(&requests[0]).contains("continue"));
    assert!(resumed_provider.verifier_requests().is_empty());
}

#[tokio::test]
async fn paused_goal_cold_resume_requires_explicit_resume() {
    let (_dir, ws) = workspace();
    let first_provider = provider();
    let mut session = session_with_config(&ws, goal_config(json!({})), first_provider.clone());
    let created = create_goal(&session, json!({"objective": "paused goal"})).await;
    let goal_id = created["id"].as_str().unwrap().to_string();
    first_provider.push_turn(assistant_text_with_usage("worked", usage(3, 2)));
    assert_eq!(
        run_turn(&mut session, "work").await,
        AgentEndReason::Completed
    );
    assert_eq!(command(&mut session, "pause").await, "Goal paused.");
    let session_id = session.session_id().to_string();
    drop(session);

    let resumed_provider = provider();
    let mut resumed = CodingSession::resume_with_provider(
        &ws,
        goal_config(json!({})),
        &session_id,
        resumed_provider.clone(),
    )
    .unwrap();
    assert!(resumed.take_extension_errors().is_empty());
    let value = wait_goal(&resumed, |value| value["status"] == "paused").await;
    assert_eq!(value["id"], goal_id);
    assert_eq!(value["pause_reason"], "user");
    assert_eq!(value["tokens_used"], 5);
    assert_eq!(value["pending_continuation"], false);
    assert!(extension_inputs(&resumed).is_empty());
    assert!(resumed.take_extension_wake_inputs().is_empty());
    assert!(resumed_provider.requests().is_empty());

    assert_eq!(command(&mut resumed, "resume").await, "Goal resumed.");
    let value = goal(&resumed).unwrap();
    assert_eq!(value["status"], "active");
    assert!(value.get("pause_reason").is_none_or(Value::is_null));
    assert_eq!(value["pending_continuation"], true);
    assert_eq!(value["tokens_used"], 5);
    let inputs = extension_inputs(&resumed);
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].key, format!("goal:{goal_id}:cont:1"));
    assert_eq!(resumed.take_extension_wake_inputs().len(), 1);
    assert!(resumed_provider.requests().is_empty());
}

#[tokio::test]
async fn blocked_goal_cold_resume_resets_blocker_audit_on_explicit_resume() {
    let (_dir, ws) = workspace();
    let first_provider = provider();
    let session = session_with_config(&ws, goal_config(json!({})), first_provider.clone());
    let created = create_goal(&session, json!({"objective": "blocked goal"})).await;
    let goal_id = created["id"].as_str().unwrap().to_string();
    for _ in 0..3 {
        let result = call_tool(
            &session,
            "update_goal",
            json!({"action": "blocked", "reason": "waiting on CI"}),
        )
        .await;
        assert!(!result.is_error, "{}", result_text(&result));
    }
    let value = wait_status(&session, "blocked").await;
    assert_eq!(value["blocker_reason"], "waiting on CI");
    assert_eq!(value["blocker_turns"], 3);
    let session_id = session.session_id().to_string();
    drop(session);

    let resumed_provider = provider();
    let mut resumed = CodingSession::resume_with_provider(
        &ws,
        goal_config(json!({})),
        &session_id,
        resumed_provider.clone(),
    )
    .unwrap();
    assert!(resumed.take_extension_errors().is_empty());
    let value = wait_status(&resumed, "blocked").await;
    assert_eq!(value["id"], goal_id);
    assert_eq!(value["blocker_reason"], "waiting on CI");
    assert_eq!(value["blocker_turns"], 3);
    assert_eq!(value["pending_continuation"], false);
    assert!(extension_inputs(&resumed).is_empty());
    assert!(resumed.take_extension_wake_inputs().is_empty());
    assert!(resumed_provider.requests().is_empty());

    assert_eq!(command(&mut resumed, "resume").await, "Goal resumed.");
    let value = goal(&resumed).unwrap();
    assert_eq!(value["status"], "active");
    assert!(value.get("blocker_reason").is_none_or(Value::is_null));
    assert_eq!(value["blocker_turns"], 0);
    assert_eq!(value["pending_continuation"], true);
    let inputs = extension_inputs(&resumed);
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].key, format!("goal:{goal_id}:cont:1"));
    assert_eq!(resumed.take_extension_wake_inputs().len(), 1);
    assert!(resumed_provider.requests().is_empty());
}

#[tokio::test]
async fn budget_limited_goal_cold_resume_requires_budget_increase_then_resume() {
    let (_dir, ws) = workspace();
    let first_provider = provider();
    let mut session = session_with_config(&ws, goal_config(json!({})), first_provider.clone());
    let created = create_goal(
        &session,
        json!({"objective": "bounded goal", "token_budget": 20}),
    )
    .await;
    let goal_id = created["id"].as_str().unwrap().to_string();
    first_provider.push_turn(assistant_text_with_usage("costly work", usage(15, 10)));
    assert_eq!(
        run_turn(&mut session, "work").await,
        AgentEndReason::Completed
    );
    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
    let value = wait_status(&session, "budget_limited").await;
    assert_eq!(value["pause_reason"], "budget");
    assert_eq!(value["tokens_used"], 25);
    let session_id = session.session_id().to_string();
    drop(session);

    let resumed_provider = provider();
    let mut resumed = CodingSession::resume_with_provider(
        &ws,
        goal_config(json!({})),
        &session_id,
        resumed_provider.clone(),
    )
    .unwrap();
    assert!(resumed.take_extension_errors().is_empty());
    let value = wait_status(&resumed, "budget_limited").await;
    assert_eq!(value["id"], goal_id);
    assert_eq!(value["pause_reason"], "budget");
    assert_eq!(value["token_budget"], 20);
    assert_eq!(value["tokens_used"], 25);
    assert_eq!(value["pending_continuation"], false);
    assert!(extension_inputs(&resumed).is_empty());
    assert!(resumed.take_extension_wake_inputs().is_empty());
    assert!(resumed_provider.requests().is_empty());

    assert_eq!(
        command(&mut resumed, "resume").await,
        "Goal is budget limited; increase the budget first with /goal budget <n>."
    );
    assert_eq!(goal_status(&resumed).as_deref(), Some("budget_limited"));
    assert!(extension_inputs(&resumed).is_empty());
    assert!(resumed.take_extension_wake_inputs().is_empty());

    let output = command(&mut resumed, "budget 100").await;
    assert!(output.starts_with("Goal budget set to 100;"), "{output}");
    let value = goal(&resumed).unwrap();
    assert_eq!(value["token_budget"], 100);
    assert_eq!(value["status"], "budget_limited");
    assert_eq!(command(&mut resumed, "resume").await, "Goal resumed.");
    let value = goal(&resumed).unwrap();
    assert_eq!(value["status"], "active");
    assert!(value.get("pause_reason").is_none_or(Value::is_null));
    assert_eq!(value["tokens_used"], 25);
    assert_eq!(value["pending_continuation"], true);
    let inputs = extension_inputs(&resumed);
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].key, format!("goal:{goal_id}:cont:1"));
    assert_eq!(resumed.take_extension_wake_inputs().len(), 1);
    assert!(resumed_provider.requests().is_empty());
}

#[tokio::test]
async fn usage_limited_and_complete_goals_have_correct_cold_resume_rules() {
    // usage_limited: explicit resume returns to active and admits a fresh input.
    let (_dir, ws) = workspace();
    let first_provider = provider();
    let mut session = session_with_config(&ws, goal_config(json!({})), first_provider.clone());
    let created = create_goal(&session, json!({"objective": "limit goal"})).await;
    let goal_id = created["id"].as_str().unwrap().to_string();
    session
        .dispatch_settled(
            "user",
            Some(AgentEndReason::Error),
            Some(LoomError::provider("limit reached").with_provider_code("usage_limit")),
        )
        .await
        .unwrap();
    let value = wait_status(&session, "usage_limited").await;
    assert_eq!(value["pause_reason"], "provider usage limit");
    assert_eq!(value["pending_continuation"], false);
    let session_id = session.session_id().to_string();
    drop(session);

    let resumed_provider = provider();
    let mut resumed = CodingSession::resume_with_provider(
        &ws,
        goal_config(json!({})),
        &session_id,
        resumed_provider.clone(),
    )
    .unwrap();
    assert!(resumed.take_extension_errors().is_empty());
    let value = wait_status(&resumed, "usage_limited").await;
    assert_eq!(value["id"], goal_id);
    assert_eq!(value["pause_reason"], "provider usage limit");
    assert!(extension_inputs(&resumed).is_empty());
    assert!(resumed.take_extension_wake_inputs().is_empty());
    assert!(resumed_provider.requests().is_empty());

    assert_eq!(command(&mut resumed, "resume").await, "Goal resumed.");
    let value = goal(&resumed).unwrap();
    assert_eq!(value["status"], "active");
    assert!(value.get("pause_reason").is_none_or(Value::is_null));
    assert_eq!(value["pending_continuation"], true);
    let inputs = extension_inputs(&resumed);
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].key, format!("goal:{goal_id}:cont:1"));
    assert_eq!(resumed.take_extension_wake_inputs().len(), 1);
    assert!(resumed_provider.requests().is_empty());

    // complete: cold resume keeps completion final; resume is refused.
    let (_dir2, ws2) = workspace();
    let second_provider = provider();
    let completed = session_with_config(&ws2, goal_config(json!({})), second_provider.clone());
    let created = create_goal(&completed, json!({"objective": "complete goal"})).await;
    let completed_id = created["id"].as_str().unwrap().to_string();
    second_provider.push_verifier_text(r#"{"passed":true}"#);
    complete_goal(&completed).await;
    let value = wait_status(&completed, "complete").await;
    assert_eq!(value["pending_continuation"], false);
    let session_id = completed.session_id().to_string();
    drop(completed);

    let resumed_provider = provider();
    let mut resumed = CodingSession::resume_with_provider(
        &ws2,
        goal_config(json!({})),
        &session_id,
        resumed_provider.clone(),
    )
    .unwrap();
    assert!(resumed.take_extension_errors().is_empty());
    let value = wait_status(&resumed, "complete").await;
    assert_eq!(value["id"], completed_id);
    assert_eq!(value["pending_continuation"], false);
    assert_eq!(
        command(&mut resumed, "resume").await,
        "Goal is complete; use /goal set or /goal replace to start a new goal."
    );
    assert_eq!(goal_status(&resumed).as_deref(), Some("complete"));
    assert!(extension_inputs(&resumed).is_empty());
    assert!(resumed.take_extension_wake_inputs().is_empty());
    assert!(resumed_provider.requests().is_empty());
}

#[tokio::test]
async fn fork_and_branch_switches_hydrate_branch_scoped_goal_state() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with_config(&ws, goal_config(json!({})), provider.clone());
    provider.push_turn(assistant_text_with_usage("base reply", usage(0, 0)));
    assert_eq!(
        run_turn(&mut session, "base turn").await,
        AgentEndReason::Completed
    );
    let branch_point = session
        .load_session()
        .unwrap()
        .leaf
        .expect("leaf after base turn");

    assert_eq!(
        command(&mut session, "set A objective").await,
        "Goal set: A objective"
    );
    assert_eq!(session.take_extension_wake_inputs().len(), 1);
    let goal_a_id = goal(&session).unwrap()["id"].as_str().unwrap().to_string();
    provider.push_verifier_text(r#"{"passed":false,"next_action":"A next"}"#);
    complete_goal(&session).await;
    let value = wait_goal(&session, |value| {
        value.get("next_action").and_then(Value::as_str) == Some("A next")
    })
    .await;
    assert_eq!(value["status"], "active");
    assert_eq!(value["pending_continuation"], true);
    wait_until(|| extension_inputs(&session).len() == 2).await;
    assert_eq!(session.take_extension_wake_inputs().len(), 1);
    let leaf_a = session
        .load_session()
        .unwrap()
        .leaf
        .expect("leaf on goal A");
    let requests_before = provider.requests().len();
    assert_eq!(requests_before, 2, "base turn plus verifier only");

    // Forking at the current leaf is a no-op and never calls the summarizer.
    assert!(session.fork(&leaf_a).await.unwrap().is_none());
    assert_eq!(
        session.load_session().unwrap().leaf.as_deref(),
        Some(leaf_a.as_str())
    );
    assert_eq!(provider.requests().len(), requests_before);
    assert_eq!(goal(&session).unwrap()["id"], goal_a_id);

    // Forking at the pre-goal ancestor summarizes the abandoned tail and
    // starts a branch without goal A; the extension entries are not projected
    // onto the new branch.
    provider.push_verifier_text("summary of branch A");
    let summary = session.fork(&branch_point).await.unwrap();
    assert_eq!(summary.as_deref(), Some("summary of branch A"));
    assert_ne!(
        session.load_session().unwrap().leaf.as_deref(),
        Some(branch_point.as_str())
    );
    assert_eq!(provider.requests().len(), requests_before + 1);
    assert!(goal(&session).is_none());
    assert!(extension_inputs(&session).is_empty());
    assert!(verification_records(&session).is_empty());
    find_goal(&session, |summary| summary["goal"].is_null());

    // A new goal on the forked branch is isolated from branch A.
    assert_eq!(
        command(&mut session, "set B objective").await,
        "Goal set: B objective"
    );
    let goal_b = goal(&session).unwrap();
    let goal_b_id = goal_b["id"].as_str().unwrap().to_string();
    assert_ne!(goal_b_id, goal_a_id);
    assert_eq!(goal_b["objective"], "B objective");
    assert_eq!(session.take_extension_wake_inputs().len(), 1);
    let inputs = extension_inputs(&session);
    assert_eq!(inputs.len(), 1);
    assert!(
        inputs[0]
            .key
            .starts_with(&format!("goal:{goal_b_id}:cont:"))
    );
    assert!(!inputs[0].key.contains(&goal_a_id));
    assert!(verification_records(&session).is_empty());

    // Switching back to branch A restores its goal, inputs, and verification
    // timeline without a provider request.
    assert!(session.switch_leaf(&leaf_a, false).await.unwrap().is_none());
    assert_eq!(provider.requests().len(), requests_before + 1);
    find_goal(&session, |summary| {
        summary["id"] == goal_a_id
            && summary["objective"] == "A objective"
            && summary["status"] == "active"
            && summary["next_action"] == "A next"
            && summary["pending_continuation"] == true
    });
    let value = goal(&session).unwrap();
    assert_eq!(value["id"], goal_a_id);
    let inputs = extension_inputs(&session);
    assert_eq!(inputs.len(), 2);
    assert!(
        inputs
            .iter()
            .all(|input| input.key.starts_with(&format!("goal:{goal_a_id}:")))
    );
    assert_eq!(inputs[0].key, format!("goal:{goal_a_id}:cont:1"));
    assert_eq!(inputs[1].key, format!("goal:{goal_a_id}:cont:2"));
    let records = verification_records(&session);
    assert_eq!(records.len(), 2);
    assert_eq!(records[0]["status"], "started");
    assert_eq!(records[1]["status"], "failed");
    assert_eq!(records[1]["next_action"], "A next");
    assert!(session.take_extension_wake_inputs().is_empty());
    // Branch B entries remain in the append-only log but not on the active path.
    assert!(all_entries(&session).len() > path_entries(&session).len());
}

#[tokio::test]
async fn reload_cancels_in_flight_verifier_and_preserves_goal_state() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with_config(&ws, goal_config(json!({})), provider.clone());
    let created = create_goal(&session, json!({"objective": "reload objective"})).await;
    let goal_id = created["id"].as_str().unwrap().to_string();
    provider.push_turn(assistant_text_with_usage("work", usage(10, 5)));
    assert_eq!(
        run_turn(&mut session, "work").await,
        AgentEndReason::Completed
    );
    let dropped = provider.push_verifier_pending();
    complete_goal(&session).await;
    wait_until(|| provider.verifier_request_count() == 1).await;
    let records = verification_records(&session);
    assert_eq!(records.len(), 1);
    assert_eq!(records[0]["status"], "started");
    let requests_before = provider.requests().len();

    let extension_dir = ws.join(".loom/extensions");
    std::fs::create_dir_all(&extension_dir).unwrap();
    std::fs::write(
        extension_dir.join("probe.lua"),
        r#"
loom.register_command{
  name = "probe",
  description = "Probe reload",
  execute = function(args, ctx) return "probe" end,
}
"#,
    )
    .unwrap();
    assert!(session.try_reload_extensions().unwrap());
    wait_until(|| dropped.load(Ordering::SeqCst)).await;
    wait_until(|| verification_records(&session).len() == 2).await;
    let value = wait_goal(&session, |value| {
        value.get("verification").and_then(|v| v.get("status")) == Some(&json!("cancelled"))
    })
    .await;
    assert_eq!(value["id"], goal_id);
    assert_eq!(value["objective"], "reload objective");
    assert_eq!(value["status"], "active");
    assert_eq!(value["tokens_used"], 15);
    assert_eq!(value["pending_continuation"], false);
    let records = verification_records(&session);
    assert_eq!(records[0]["status"], "started");
    assert_eq!(records[1]["id"], records[0]["id"]);
    assert_eq!(records[1]["status"], "cancelled");
    assert_eq!(records[1]["reason"], "resumed after interruption");
    assert_eq!(provider.requests().len(), requests_before);
    assert_eq!(provider.verifier_request_count(), 1);
    assert!(extension_inputs(&session).is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());
    find_goal(&session, |summary| {
        summary["id"] == goal_id
            && summary["objective"] == "reload objective"
            && summary["tokens_used"] == 15
            && summary["verification_status"] == "cancelled"
    });
}
