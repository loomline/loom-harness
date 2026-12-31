mod goal_support;
#[path = "../../../crates/loom-coding-agent/tests/subagent_support/mod.rs"]
mod subagent_support;

use std::sync::Arc;

use goal_support::{
    assistant_text_with_usage, assistant_tool_call_with_usage, call_tool, extension_inputs, goal,
    goal_config, goal_status, goal_tokens, message_text, result_text, run_turn, usage, wait_goal,
    wait_until, workspace,
};
use loom_coding_agent::session::{CodingSession, SessionOptions};
use loom_core::{AgentEndReason, ContentBlock, ModelRequest, ToolResult};
use loom_session::SubagentNotificationKind;
use serde_json::{Value, json};
use subagent_support::RoutingProvider;

fn session_with_worker(ws: &std::path::Path, provider: Arc<RoutingProvider>) -> CodingSession {
    let mut config = goal_config(json!({}));
    subagent_support::add_model(&mut config, "child-model");
    config.subagents.insert(
        "worker".to_string(),
        subagent_support::worker_definition("child-model"),
    );
    let options = SessionOptions::new().with_config_dir(goal_support::config_dir_for(ws));
    CodingSession::builder(ws)
        .config(config)
        .provider(provider)
        .options(options)
        .build()
        .unwrap()
}

fn parse_tool_json(result: &ToolResult) -> Value {
    assert!(
        !result.is_error,
        "tool returned error: {}",
        result_text(result)
    );
    serde_json::from_str(&result_text(result)).expect("tool returned JSON")
}

fn tool_result_texts(request: &ModelRequest) -> Vec<String> {
    let mut texts = Vec::new();
    for message in &request.messages {
        for block in &message.content {
            if let ContentBlock::ToolResult { content, .. } = block {
                for nested in content {
                    if let ContentBlock::Text { text } = nested {
                        texts.push(text.clone());
                    }
                }
            }
        }
    }
    texts
}

fn request_text_with_tool_results(request: &ModelRequest) -> String {
    let mut parts = Vec::new();
    for message in &request.messages {
        parts.push(message_text(message));
    }
    parts.extend(tool_result_texts(request));
    parts.join("\n")
}

async fn wait_pending_goal_saves(session: &CodingSession, min: usize) {
    let deadline = tokio::time::Instant::now() + goal_support::TIMEOUT;
    let mut count = 0;
    loop {
        for update in session.take_extension_state_updates() {
            if update.extension == "loom-goal"
                && update.key == "goal"
                && update
                    .value
                    .get("pending_continuation")
                    .and_then(Value::as_bool)
                    == Some(true)
            {
                count += 1;
            }
        }
        if count >= min {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("expected {min} pending continuation state saves, saw {count}");
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn subagent_usage_attributes_to_goal_and_main_only_goal_tools_are_hidden_from_child() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        assistant_tool_call_with_usage(
            "call-parent",
            "delegate",
            json!({"prompt": "child task", "subagent": "worker"}),
            usage(5, 2),
        ),
    );
    provider.push(
        "test-model",
        assistant_text_with_usage("parent done", usage(1, 1)),
    );
    provider.push(
        "child-model",
        assistant_tool_call_with_usage(
            "call-child",
            "update_goal",
            json!({"action": "complete"}),
            usage(2, 1),
        ),
    );
    provider.push(
        "child-model",
        assistant_text_with_usage("child done", usage(7, 3)),
    );

    let mut session = session_with_worker(&ws, provider.clone());
    assert!(session.take_extension_errors().is_empty());
    let created = parse_tool_json(
        &call_tool(
            &session,
            "create_goal",
            json!({"objective": "delegate objective"}),
        )
        .await,
    );
    let goal_id = created["id"].as_str().unwrap().to_string();
    assert_eq!(goal_tokens(&session), 0);

    assert_eq!(
        run_turn(&mut session, "delegate the work").await,
        AgentEndReason::Completed
    );

    let parent_requests = provider.requests_for("test-model");
    assert_eq!(parent_requests.len(), 2, "parent tool call plus follow-up");
    let child_requests = provider.requests_for("child-model");
    assert_eq!(child_requests.len(), 2, "child tool attempt plus follow-up");
    for goal_tool in ["get_goal", "create_goal", "update_goal"] {
        assert!(
            subagent_support::tool_names(&parent_requests[0]).contains(&goal_tool),
            "parent request should expose `{goal_tool}`"
        );
        for request in &child_requests {
            assert!(
                !subagent_support::tool_names(request).contains(&goal_tool),
                "child request must not expose main-only `{goal_tool}`"
            );
        }
    }

    // The child tried to complete the goal; the tool was unknown and the goal
    // mutation was rejected.
    let child_results = tool_result_texts(&child_requests[1]);
    assert!(
        child_results
            .iter()
            .any(|text| text.contains("unknown tool: update_goal")),
        "child tool result: {child_results:?}"
    );
    assert!(
        request_text_with_tool_results(&child_requests[1]).contains("unknown tool: update_goal")
    );

    let value = goal(&session).unwrap();
    assert_eq!(value["id"], goal_id);
    assert_eq!(value["objective"], "delegate objective");
    assert_eq!(goal_status(&session).as_deref(), Some("active"));
    assert!(value.get("verification").is_none_or(Value::is_null));
    assert!(goal_support::verification_records(&session).is_empty());
    // Parent (9) plus child (13) model usage is charged to the root goal.
    assert_eq!(goal_tokens(&session), 22);
    assert_eq!(value["tokens_used"], 22);
    assert!(
        provider
            .requests()
            .iter()
            .all(|request| !request.tools.is_empty()),
        "no verifier/auxiliary request should run"
    );
}

#[tokio::test]
async fn background_child_defers_verifier_and_continuation_until_completion() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        goal_support::assistant_tool_call_with_usage(
            "call-bg",
            "delegate",
            json!({
                "prompt": "background task",
                "subagent": "worker",
                "run_in_background": true
            }),
            usage(1, 1),
        ),
    );
    provider.push(
        "test-model",
        assistant_text_with_usage("parent started", usage(1, 0)),
    );
    provider.gate_next("child-model");
    provider.push(
        "child-model",
        assistant_text_with_usage("child done", usage(2, 3)),
    );

    let mut session = session_with_worker(&ws, provider.clone());
    let created = parse_tool_json(
        &call_tool(
            &session,
            "create_goal",
            json!({"objective": "background objective"}),
        )
        .await,
    );
    let goal_id = created["id"].as_str().unwrap().to_string();

    assert_eq!(
        run_turn(&mut session, "start background child").await,
        AgentEndReason::Completed
    );
    wait_until(|| provider.request_count("child-model") == 1).await;
    let _ = session.take_extension_state_updates();
    let _ = session.take_all_wake_inputs();

    // A settled main turn while background child work is active records turn
    // accounting but defers verifier start.
    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
    assert!(
        provider
            .requests()
            .iter()
            .all(|request| !request.tools.is_empty()),
        "verifier must be deferred while background child is active"
    );
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "active");
    assert!(value.get("verification").is_none_or(Value::is_null));
    assert!(extension_inputs(&session).is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());

    // A verifier failure requests continuation, which is refused with
    // background_work while the child is still running.
    provider.push_text(
        "test-model",
        r#"{"passed":false,"next_action":"continue after bg"}"#,
    );
    let result = call_tool(&session, "update_goal", json!({"action": "complete"})).await;
    assert!(!result.is_error, "{}", result_text(&result));
    assert!(result_text(&result).starts_with("verification started: v-"));
    wait_pending_goal_saves(&session, 2).await;
    let value = wait_goal(&session, |value| {
        value.get("next_action").and_then(Value::as_str) == Some("continue after bg")
    })
    .await;
    assert_eq!(value["status"], "active");
    assert_eq!(value["pending_continuation"], true);
    assert_eq!(value["verification"]["status"], "failed");
    assert!(extension_inputs(&session).is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());

    // A further settled event still defers the pending continuation.
    let admitted = session
        .dispatch_settled("background", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
    assert!(extension_inputs(&session).is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());

    provider.release_gate("child-model");
    subagent_support::wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Completed,
        goal_support::TIMEOUT,
    )
    .await;
    let notification_wake = session.take_all_wake_inputs();
    assert_eq!(
        notification_wake.len(),
        1,
        "background completion wake drained"
    );

    let admitted = session
        .dispatch_settled("background", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 1);
    let inputs = extension_inputs(&session);
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].key, format!("goal:{goal_id}:cont:2"));
    assert!(message_text(&inputs[0].message).contains("continue after bg"));
    assert_eq!(session.take_extension_wake_inputs().len(), 1);
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "active");
    assert_eq!(value["pending_continuation"], true);
    assert_eq!(
        value["tokens_used"], 8,
        "parent and child usage attributed to goal"
    );
}
