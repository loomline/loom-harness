#[path = "../../../crates/loom-coding-agent/tests/app_server_support/mod.rs"]
mod app_server_support;
mod goal_support;

use std::sync::Arc;
use std::time::Duration;

use app_server_support::{Client, create_session, spawn_server, wait_idle};
use goal_support::{
    assistant_text_with_usage, assistant_tool_call_with_usage, context_messages, message_text,
    provider, request_text, usage,
};
use loom_core::{ContentBlock, ModelProvider, Role};
use loom_protocol::{ExtensionStateStatus, SessionEvent, SessionEventParams};
use serde_json::{Value, json};

fn message_plain_text(message: &loom_core::Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn agent_end_count(events: &[SessionEventParams]) -> usize {
    events
        .iter()
        .filter(|params| matches!(params.event, SessionEvent::AgentEnd { .. }))
        .count()
}

fn state_events(
    events: &[SessionEventParams],
) -> Vec<(String, String, u64, Value, Option<ExtensionStateStatus>)> {
    events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::ExtensionState {
                extension,
                key,
                revision,
                value,
                status,
            } => Some((
                extension.clone(),
                key.clone(),
                *revision,
                value.clone(),
                status.clone(),
            )),
            _ => None,
        })
        .collect()
}

fn user_message_texts(events: &[SessionEventParams]) -> Vec<String> {
    events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::User => {
                Some(message_plain_text(message))
            }
            _ => None,
        })
        .collect()
}

fn assistant_message_texts(events: &[SessionEventParams]) -> Vec<String> {
    events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                let text = message_plain_text(message);
                (!text.is_empty()).then_some(text)
            }
            _ => None,
        })
        .collect()
}

async fn collect_until(
    client: &mut Client,
    timeout: Duration,
    mut done: impl FnMut(&[SessionEventParams]) -> bool,
) -> Vec<SessionEventParams> {
    tokio::time::timeout(timeout, async {
        let mut events = Vec::new();
        loop {
            let params = client.next_event().await;
            events.push(params);
            if done(&events) {
                break;
            }
        }
        events
    })
    .await
    .unwrap_or_else(|_| panic!("session events did not satisfy predicate before timeout"))
}

fn goal_state_events(events: &[SessionEventParams]) -> Vec<Value> {
    state_events(events)
        .into_iter()
        .filter(|(extension, key, _, _, _)| extension == "loom-goal" && key == "goal")
        .map(|(_, _, _, value, _)| value)
        .collect()
}

#[tokio::test]
async fn goal_command_auto_continuation_and_verifier_completion_emit_state_events_and_snapshot() {
    let (_dir, ws) = goal_support::workspace();
    let provider = provider();
    provider.push_turn(assistant_tool_call_with_usage(
        "call-get-goal",
        "get_goal",
        json!({}),
        usage(4, 1),
    ));
    provider.push_turn(assistant_text_with_usage("working on release", usage(2, 1)));
    provider.push_turn(assistant_text_with_usage("release complete", usage(3, 1)));
    provider.push_verifier_text_with_usage(
        r#"{"passed":false,"next_action":"release it"}"#,
        usage(5, 2),
    );
    provider.push_verifier_text_with_usage(r#"{"passed":true}"#, usage(2, 1));

    let (mut client, _handle) = spawn_server(
        &ws,
        goal_support::goal_config(json!({})),
        Some(provider.clone() as Arc<dyn ModelProvider>),
    );
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let command = client
        .call(
            "command/run",
            json!({
                "session_id": session_id,
                "name": "goal",
                "arguments": "set ship the release"
            }),
        )
        .await;
    assert_eq!(command["output"], "Goal set: ship the release");

    let events = collect_until(&mut client, Duration::from_secs(10), |events| {
        agent_end_count(events) >= 2 && {
            let states = goal_state_events(events);
            states.iter().any(|value| value["status"] == "complete")
        }
    })
    .await;

    assert_eq!(
        agent_end_count(&events),
        2,
        "goal start plus continuation turn"
    );
    assert!(
        user_message_texts(&events).is_empty(),
        "entry-backed model_only wake inputs must not emit client-visible user messages"
    );
    assert_eq!(
        assistant_message_texts(&events),
        vec!["working on release", "release complete"]
    );

    let states = state_events(&events);
    let goal_states: Vec<_> = states
        .iter()
        .filter(|(extension, key, _, _, _)| extension == "loom-goal" && key == "goal")
        .collect();
    assert!(
        goal_states
            .iter()
            .any(|(_, _, _, value, _)| value["status"] == "active"),
        "active goal state should be emitted: {goal_states:?}"
    );
    let (_, _, revision, value, status) = goal_states
        .iter()
        .rev()
        .find(|(_, _, _, value, _)| value["status"] == "complete")
        .expect("complete goal state event");
    assert!(*revision >= 1);
    assert_eq!(value["objective"], "ship the release");
    assert_eq!(value["pending_continuation"], false);
    assert_eq!(value["tokens_used"], 22);
    assert_eq!(value["verification"]["status"], "passed");
    assert_eq!(
        status.as_ref().map(|status| status.level),
        Some(loom_protocol::ExtensionStateLevel::Success)
    );

    let turn_requests = provider.turn_requests();
    assert_eq!(
        turn_requests.len(),
        3,
        "tool call, reply, continuation reply"
    );
    let first_text = request_text(&turn_requests[0]);
    assert!(first_text.contains("ship the release"));
    assert!(first_text.contains("Continue working toward the active goal."));
    let first_context = context_messages(&turn_requests[0]);
    assert_eq!(first_context.len(), 2);
    assert!(message_text(first_context[0]).contains("ship the release"));
    assert!(message_text(first_context[1]).contains("Goal status: active"));
    assert!(
        request_text(&turn_requests[2]).contains("release it"),
        "verifier next_action must guide the continuation request"
    );
    assert!(!context_messages(&turn_requests[2]).is_empty());

    let verifier_requests = provider.verifier_requests();
    assert_eq!(verifier_requests.len(), 2);
    for request in &verifier_requests {
        assert!(request.tools.is_empty());
        assert!(message_text(&request.messages[0]).contains("ship the release"));
    }

    let snapshot = wait_idle(&mut client, &session_id).await;
    let snapshots = snapshot["extension_states"]
        .as_array()
        .expect("extension_states array");
    let goal_snapshot = snapshots
        .iter()
        .find(|snapshot| snapshot["extension"] == "loom-goal" && snapshot["key"] == "goal")
        .expect("goal snapshot");
    assert_eq!(goal_snapshot["revision"], *revision);
    assert_eq!(goal_snapshot["value"]["status"], "complete");
    assert_eq!(goal_snapshot["value"]["objective"], "ship the release");
    assert_eq!(goal_snapshot["value"]["tokens_used"], 22);
    assert_eq!(goal_snapshot["status"]["level"], "success");
}
