mod app_server_support;
mod subagent_support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_coding_agent::session::CodingSession;
use loom_core::{AgentEvent, ContentBlock, Message, ModelProvider, Role};
use loom_protocol::SessionEvent;
use loom_testing::ScriptedProvider;
use serde_json::json;

use subagent_support::{
    RoutingProvider, add_child_model_definition, all_text, assistant_calls, assistant_text,
    child_session_id, run, test_config, tool_call, tool_result_text, wait_until, worker_definition,
    workspace,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn message_text(message: &Message) -> String {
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

fn result_text(result: &loom_core::ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[tokio::test]
async fn foreground_delegate_forwards_child_events_with_child_id() {
    let (_dir, ws) = workspace();
    std::fs::write(ws.join("note.txt"), "hello child").unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "do X", "subagent": "general-purpose"}),
        )]),
        tool_call("call_read", "read", json!({"path": "note.txt"})),
        assistant_text("child done"),
        assistant_text("parent done"),
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(test_config())
        .provider(provider)
        .build()
        .unwrap();
    let recorded: Arc<Mutex<Vec<(String, AgentEvent)>>> = Arc::new(Mutex::new(Vec::new()));
    let sink_records = recorded.clone();
    session.set_child_event_sink(Arc::new(move |child_id, event| {
        sink_records.lock().unwrap().push((child_id, event));
    }));

    assert_eq!(
        run(&mut session, "please delegate").await,
        loom_core::AgentEndReason::Completed
    );
    let delegate_text = tool_result_text(&session, "delegate");
    let child_id = child_session_id(&delegate_text);
    let events = recorded.lock().unwrap().clone();
    assert!(!events.is_empty(), "delegate run must forward child events");
    assert!(
        events.iter().all(|(id, _)| id == &child_id),
        "all child events must carry the child session id"
    );
    assert!(matches!(
        events.first().map(|(_, event)| event),
        Some(AgentEvent::AgentStart)
    ));
    assert!(matches!(
        events.last().map(|(_, event)| event),
        Some(AgentEvent::AgentEnd {
            reason: loom_core::AgentEndReason::Completed
        })
    ));
    assert!(
        events.iter().any(|(_, event)| matches!(
            event,
            AgentEvent::ToolExecutionStart { tool_name, .. } if tool_name == "read"
        )),
        "child tool start not forwarded"
    );
    assert!(
        events.iter().any(|(_, event)| matches!(
            event,
            AgentEvent::ToolExecutionEnd { tool_name, is_error: false, .. } if tool_name == "read"
        )),
        "child tool end not forwarded"
    );
    assert!(
        events.iter().any(|(_, event)| matches!(
            event,
            AgentEvent::MessageEnd { message }
                if message.role == Role::Assistant && message_text(message) == "child done"
        )),
        "child message end not forwarded"
    );
    assert!(
        events.iter().any(|(_, event)| matches!(
            event,
            AgentEvent::MessageStart { message } if message.role == Role::User
        )),
        "child prompt message_start not forwarded"
    );
    assert!(
        events.iter().any(|(_, event)| matches!(
            event,
            AgentEvent::MessageEnd { message }
                if message.role == Role::User && message_text(message) == "do X"
        )),
        "child prompt echo not forwarded"
    );
}

#[tokio::test]
async fn app_server_forwards_child_events_and_reads_child_history_without_runtime() {
    let (_dir, ws) = workspace();
    std::fs::write(ws.join("note.txt"), "hello child").unwrap();
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        assistant_calls(vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "do X", "subagent": "general-purpose"}),
        )]),
        tool_call("call_read", "read", json!({"path": "note.txt"})),
        assistant_text("child done"),
        assistant_text("parent done"),
        assistant_text("parent again"),
    ]));
    let (mut client, _handle) =
        app_server_support::spawn_server(&ws, test_config(), Some(provider));
    client.initialize().await;
    let session_id = app_server_support::create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            app_server_support::text_prompt(&session_id, "please delegate", "follow_up"),
        )
        .await;

    let mut collected = Vec::new();
    let mut parent_ended = false;
    let mut child_ended = false;
    while !(parent_ended && child_ended) {
        let params = tokio::time::timeout(TIMEOUT, client.next_event())
            .await
            .expect("parent and child events in time");
        if matches!(params.event, SessionEvent::AgentEnd { .. }) {
            if params.session_id == session_id {
                parent_ended = true;
            } else {
                child_ended = true;
            }
        }
        collected.push(params);
    }

    let delegate_text = collected
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                tool_name, result, ..
            } if tool_name == "delegate" && params.session_id == session_id => {
                Some(result_text(result))
            }
            _ => None,
        })
        .expect("delegate tool end on parent");
    let child_id = child_session_id(&delegate_text);
    let child_events: Vec<_> = collected
        .iter()
        .filter(|params| params.session_id == child_id)
        .collect();
    assert!(!child_events.is_empty(), "no child events forwarded");
    assert!(
        collected
            .iter()
            .filter(|params| params.session_id != child_id)
            .all(|params| params.session_id == session_id)
    );
    for (index, params) in child_events.iter().enumerate() {
        assert_eq!(params.seq, index as u64 + 1);
    }
    assert!(child_events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::MessageEnd { message, .. }
            if message.role == Role::Assistant && all_text(message) == "child done"
    )));
    assert!(child_events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::MessageStart {
            role: Role::User,
            ..
        }
    )));
    assert!(child_events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::MessageEnd { message, .. }
            if message.role == Role::User && all_text(message) == "do X"
    )));
    assert!(child_events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::ToolStart { tool_name, .. } if tool_name == "read"
    )));
    assert!(child_events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::ToolEnd {
            tool_name,
            is_error: false,
            ..
        } if tool_name == "read"
    )));

    // Child history reads the finished child session from the store directly.
    let history = client
        .call("session/history", json!({"session_id": child_id}))
        .await;
    assert_eq!(history["session_id"], child_id);
    let messages = history["messages"].as_array().unwrap();
    let texts: Vec<String> = messages
        .iter()
        .map(|item| {
            item["message"]["content"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|block| block["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .collect();
    assert!(
        texts.iter().any(|text| text == "do X"),
        "child history missing prompt: {texts:?}"
    );
    assert!(
        texts.iter().any(|text| text == "child done"),
        "child history missing answer: {texts:?}"
    );

    // Reading history did not register a standalone runtime for the child id;
    // cancel without parent_session_id routes through the live parent's
    // SubsessionControl and reports no_active_turn without creating an owner.
    let unsub = client
        .call("session/unsubscribe", json!({"session_id": child_id}))
        .await;
    assert_eq!(unsub["unsubscribed"], false);
    let cancel = client
        .call("session/cancel", json!({"session_id": child_id}))
        .await;
    assert_eq!(cancel["status"], "no_active_turn");
    let wrong_parent = client
        .call_err(
            "session/prompt",
            json!({
                "session_id": child_id,
                "parent_session_id": "nonexistent-parent",
                "content": [{"type": "text", "text": "nope"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert_eq!(wrong_parent["code"], -32002);
    let unsub_after = client
        .call("session/unsubscribe", json!({"session_id": child_id}))
        .await;
    assert_eq!(unsub_after["unsubscribed"], false);

    // The parent session remains usable after child history reads.
    client
        .call(
            "session/prompt",
            app_server_support::text_prompt(&session_id, "again", "follow_up"),
        )
        .await;
    let follow_up = tokio::time::timeout(TIMEOUT, async {
        let mut events = Vec::new();
        loop {
            let params = client.next_event().await;
            let done = params.session_id == session_id
                && matches!(params.event, SessionEvent::AgentEnd { .. });
            events.push(params);
            if done {
                return events;
            }
        }
    })
    .await
    .expect("follow-up turn ends");
    assert!(follow_up.iter().any(|params| matches!(
        &params.event,
        SessionEvent::MessageEnd { message, .. }
            if message.role == Role::Assistant && all_text(message) == "parent again"
    )));
}

#[tokio::test]
async fn app_server_forwards_steered_child_prompt_as_user_message() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "bg task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.gate_next("child-model");
    provider.push_text("child-model", "first answer");
    provider.push_text("child-model", "second answer");
    let mut config = test_config();
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        worker_definition("child-model"),
    );
    let (mut client, _handle) = app_server_support::spawn_server(
        &ws,
        config,
        Some(provider.clone() as Arc<dyn ModelProvider>),
    );
    client.initialize().await;
    let session_id = app_server_support::create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            app_server_support::text_prompt(&session_id, "start bg", "follow_up"),
        )
        .await;
    let mut collected = tokio::time::timeout(
        TIMEOUT,
        client.events_until(|params| {
            params.session_id == session_id && matches!(params.event, SessionEvent::AgentEnd { .. })
        }),
    )
    .await
    .expect("parent first turn ends");
    let delegate_text = collected
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                tool_name, result, ..
            } if tool_name == "delegate" && params.session_id == session_id => {
                Some(result_text(result))
            }
            _ => None,
        })
        .expect("delegate tool end on parent");
    let child_id = child_session_id(&delegate_text);
    assert!(
        wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await,
        "child model request started"
    );

    provider.push(
        "test-model",
        tool_call(
            "call_send",
            "send_message",
            json!({"child_session_id": child_id, "text": "steer prompt", "steer": true}),
        ),
    );
    provider.push_text("test-model", "parent steered done");
    provider.push_text("test-model", "wake reply");
    client
        .call(
            "session/prompt",
            app_server_support::text_prompt(&session_id, "send steer", "follow_up"),
        )
        .await;
    let second = tokio::time::timeout(
        TIMEOUT,
        client.events_until(|params| {
            params.session_id == session_id && matches!(params.event, SessionEvent::AgentEnd { .. })
        }),
    )
    .await
    .expect("parent second turn ends");
    collected.extend(second);

    provider.release_gate("child-model");
    let tail = tokio::time::timeout(
        TIMEOUT,
        client.events_until(|params| {
            params.session_id == child_id && matches!(params.event, SessionEvent::AgentEnd { .. })
        }),
    )
    .await
    .expect("child events in time");
    collected.extend(tail);

    let child_events: Vec<_> = collected
        .iter()
        .filter(|params| params.session_id == child_id)
        .collect();
    let user_starts = child_events
        .iter()
        .filter(|params| {
            matches!(
                &params.event,
                SessionEvent::MessageStart {
                    role: Role::User,
                    ..
                }
            )
        })
        .count();
    let user_texts: Vec<String> = child_events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::User => {
                Some(all_text(message))
            }
            _ => None,
        })
        .collect();
    assert_eq!(user_starts, 2, "{child_events:?}");
    assert_eq!(
        user_texts,
        vec!["bg task".to_string(), "steer prompt".to_string()],
        "{child_events:?}"
    );
}
