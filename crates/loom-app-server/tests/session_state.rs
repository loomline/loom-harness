mod common;

use std::sync::Arc;
use std::time::{Duration, UNIX_EPOCH};

use common::{
    RunBehavior, TestClient, TestEnv, assert_no_pending_events, assistant_with_usage,
    create_session, prompt_params, spawn_server,
};
use loom_core::{AgentEndReason, AgentEvent, Message, Role, Usage};
use loom_protocol::results::InteractionResolveStatus;
use loom_protocol::{ContextUsage, SessionEvent, SessionInfo, SessionPlanState};
use loom_session::{EntryKind, SessionStore};
use serde_json::json;
use tokio::sync::Notify;

fn scripted_turn(text: &str) -> RunBehavior {
    let message = assistant_with_usage(
        text,
        Some(Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            budget_units: None,
        }),
    );
    RunBehavior::Script(vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageEnd { message },
        AgentEvent::TurnEnd { turn: 0 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ])
}

async fn next_state_changed(client: &mut TestClient) -> SessionInfo {
    loop {
        let params = client.next_event().await;
        if let SessionEvent::StateChanged { info } = params.event {
            return info;
        }
    }
}

#[tokio::test]
async fn snapshot_seeds_info_with_store_name_and_backend_context() {
    let env = TestEnv::new(vec![]);
    let mut info = SessionInfo::default();
    info.model = Some("info-model".to_string());
    info.permission_mode = Some("default".to_string());
    info.thinking_level = Some("medium".to_string());
    info.plan = Some(SessionPlanState {
        active: true,
        contents: Some("plan text".to_string()),
    });
    env.set_session_info(Some(info));
    env.set_context_window(Some(2000));
    env.set_context_usage(Some(ContextUsage {
        prompt_tokens: 321,
        context_window: 10,
    }));
    let store = env.store();
    let session = store.create().expect("create session");
    store
        .append(
            &session.id,
            EntryKind::Custom {
                data: json!({"name": "stored-name"}),
                namespace: Some("session".to_string()),
            },
        )
        .expect("append name");
    let entry = store
        .append(
            &session.id,
            EntryKind::Message {
                message: Message::user("hello"),
            },
        )
        .expect("append message");

    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let loaded = client
        .call("session/load", json!({"session_id": session.id}))
        .await;
    let snapshot = &loaded["snapshot"];
    assert_eq!(snapshot["info"]["name"], "stored-name");
    assert_eq!(snapshot["info"]["model"], "info-model");
    assert_eq!(snapshot["info"]["permission_mode"], "default");
    assert_eq!(snapshot["info"]["thinking_level"], "medium");
    assert_eq!(snapshot["info"]["plan"]["active"], true);
    assert_eq!(snapshot["info"]["plan"]["contents"], "plan text");
    assert_eq!(snapshot["info"]["context"]["prompt_tokens"], 321);
    assert_eq!(snapshot["info"]["context"]["context_window"], 2000);

    let messages = snapshot["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["entry_id"], entry.id);
    assert_eq!(messages[0]["message"]["role"], "user");
    assert_eq!(messages[0]["message"]["content"][0]["text"], "hello");
}

#[tokio::test]
async fn snapshot_messages_carry_persisted_entry_ids() {
    let env = TestEnv::new(vec![scripted_turn("final")]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello", "follow_up"),
        )
        .await;
    client.until_agent_end().await;

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let snapshot = &loaded["snapshot"];
    let session = env.store().load(&session_id).expect("load session");
    let entry_ids: Vec<String> = session
        .entries
        .iter()
        .map(|entry| entry.id.clone())
        .collect();
    assert_eq!(entry_ids.len(), 2);
    let messages = snapshot["messages"].as_array().expect("messages");
    assert_eq!(messages.len(), 2);
    for (index, entry) in messages.iter().enumerate() {
        assert_eq!(entry["entry_id"], entry_ids[index]);
    }
    assert_eq!(messages[0]["message"]["role"], "user");
    assert_eq!(messages[0]["message"]["content"][0]["text"], "hello");
    assert_eq!(messages[1]["message"]["role"], "assistant");
    assert_eq!(messages[1]["message"]["content"][0]["text"], "final");
}

#[tokio::test]
async fn session_set_thinking_updates_snapshot_and_emits_state_changed() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let result = client
        .call(
            "session/set_thinking",
            json!({"session_id": session_id, "level": "high"}),
        )
        .await;
    assert_eq!(
        result,
        json!({"session_id": session_id, "thinking_level": "high"})
    );
    let info = next_state_changed(&mut client).await;
    assert_eq!(info.thinking_level.as_deref(), Some("high"));
    assert_eq!(
        env.hooks.set_thinking_calls.lock().unwrap().as_slice(),
        &["high".to_string()]
    );
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["thinking_level"], "high");

    // Repeating the same level leaves info unchanged and emits nothing.
    client
        .call(
            "session/set_thinking",
            json!({"session_id": session_id, "level": "high"}),
        )
        .await;
    assert_no_pending_events(&mut client, &session_id).await;
}

#[tokio::test]
async fn session_set_thinking_rejects_empty_and_invalid_levels() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let empty = client
        .call_err(
            "session/set_thinking",
            json!({"session_id": session_id, "level": "  "}),
        )
        .await;
    assert_eq!(empty["code"], -32602);
    let invalid = client
        .call_err(
            "session/set_thinking",
            json!({"session_id": session_id, "level": "bogus"}),
        )
        .await;
    assert_eq!(invalid["code"], -32602);
    assert_eq!(invalid["data"]["kind"], "invalid_request");
    assert_eq!(
        env.hooks.set_thinking_calls.lock().unwrap().as_slice(),
        &["bogus".to_string()]
    );
    assert_no_pending_events(&mut client, &session_id).await;
}

#[tokio::test]
async fn session_set_thinking_is_rejected_while_a_turn_runs() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![RunBehavior::Gated {
        started: started.clone(),
        release: release.clone(),
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hi", "follow_up"),
        )
        .await;
    started.notified().await;

    let error = client
        .call_err(
            "session/set_thinking",
            json!({"session_id": session_id, "level": "high"}),
        )
        .await;
    assert_eq!(error["code"], -32003);
    assert!(env.hooks.set_thinking_calls.lock().unwrap().is_empty());

    release.notify_one();
    client.until_agent_end().await;
}

#[tokio::test]
async fn control_mutations_emit_state_changed_only_when_info_changes() {
    let env = TestEnv::new(vec![]);
    let mut info = SessionInfo::default();
    info.model = Some("model-a".to_string());
    info.permission_mode = Some("default".to_string());
    info.thinking_level = Some("low".to_string());
    info.plan = Some(SessionPlanState::default());
    env.set_session_info(Some(info));
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let model_result = client
        .call(
            "session/set_model",
            json!({"session_id": session_id, "model": "model-b"}),
        )
        .await;
    assert_eq!(model_result["model"], "model-b");
    let info = next_state_changed(&mut client).await;
    assert_eq!(info.model.as_deref(), Some("model-b"));
    assert_eq!(info.permission_mode.as_deref(), Some("default"));
    assert_eq!(info.thinking_level.as_deref(), Some("low"));
    client
        .call(
            "session/set_model",
            json!({"session_id": session_id, "model": "model-b"}),
        )
        .await;
    assert_no_pending_events(&mut client, &session_id).await;

    let mode_result = client
        .call(
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "accept-edits"}),
        )
        .await;
    assert_eq!(mode_result["mode"], "accept-edits");
    let info = next_state_changed(&mut client).await;
    assert_eq!(info.permission_mode.as_deref(), Some("accept-edits"));
    client
        .call(
            "session/set_permission_mode",
            json!({"session_id": session_id, "mode": "accept-edits"}),
        )
        .await;
    assert_no_pending_events(&mut client, &session_id).await;

    let name_result = client
        .call(
            "session/set_name",
            json!({"session_id": session_id, "name": "renamed"}),
        )
        .await;
    assert_eq!(name_result["name"], "renamed");
    let info = next_state_changed(&mut client).await;
    assert_eq!(info.name.as_deref(), Some("renamed"));
    client
        .call(
            "session/set_name",
            json!({"session_id": session_id, "name": "renamed"}),
        )
        .await;
    assert_no_pending_events(&mut client, &session_id).await;

    env.set_plan(false, Some("draft plan"));
    let plan_result = client
        .call(
            "session/plan",
            json!({"session_id": session_id, "active": true}),
        )
        .await;
    assert_eq!(plan_result["active"], true);
    assert_eq!(plan_result["plan"], "draft plan");
    let info = next_state_changed(&mut client).await;
    let plan = info.plan.as_ref().expect("plan state");
    assert!(plan.active);
    assert_eq!(plan.contents.as_deref(), Some("draft plan"));
    client
        .call(
            "session/plan",
            json!({"session_id": session_id, "active": true}),
        )
        .await;
    assert_no_pending_events(&mut client, &session_id).await;
}

#[tokio::test]
async fn turn_end_refresh_emits_state_changed_for_backend_info_changes() {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let env = TestEnv::new(vec![RunBehavior::Gated {
        started: started.clone(),
        release: release.clone(),
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["plan"]["active"], false);

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "work", "follow_up"),
        )
        .await;
    started.notified().await;
    env.set_plan(true, Some("step 1"));
    release.notify_one();
    client.until_agent_end().await;

    let info = next_state_changed(&mut client).await;
    let plan = info.plan.as_ref().expect("plan state");
    assert!(plan.active);
    assert_eq!(plan.contents.as_deref(), Some("step 1"));
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["plan"]["active"], true);
    assert_eq!(loaded["snapshot"]["info"]["plan"]["contents"], "step 1");
}

#[tokio::test]
async fn turn_end_refresh_does_not_emit_state_changed_when_unchanged() {
    let env = TestEnv::new(vec![scripted_turn("ok")]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;
    assert!(
        !events
            .iter()
            .any(|params| matches!(params.event, SessionEvent::StateChanged { .. })),
        "unchanged turn-end info must not emit state_changed: {events:?}"
    );
    assert_no_pending_events(&mut client, &session_id).await;
}

#[tokio::test]
async fn message_and_turn_end_events_carry_context_from_usage_and_window() {
    let env = TestEnv::new(vec![scripted_turn("ok")]);
    env.set_context_window(Some(1000));
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "hello", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;
    let user_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::MessageEnd {
                message, context, ..
            } if message.role == Role::User => Some(context.clone()),
            _ => None,
        })
        .expect("user message_end");
    assert_eq!(user_end, None);
    let assistant_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::MessageEnd {
                message, context, ..
            } if message.role == Role::Assistant => Some(context.clone()),
            _ => None,
        })
        .expect("assistant message_end");
    let expected = Some(ContextUsage {
        prompt_tokens: 10,
        context_window: 1000,
    });
    assert_eq!(assistant_end, expected);
    let turn_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::TurnEnd { context, .. } => Some(context.clone()),
            _ => None,
        })
        .expect("turn_end");
    assert_eq!(turn_end, expected);
}

#[tokio::test]
async fn compaction_resets_context_when_backend_reports_none() {
    let env = TestEnv::new(vec![]);
    env.set_context_window(Some(1000));
    env.set_context_usage(Some(ContextUsage {
        prompt_tokens: 500,
        context_window: 1000,
    }));
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["info"]["context"]["prompt_tokens"], 500);

    env.set_context_usage(None);
    env.push_compact(Ok(true));
    let compacted = client
        .call("session/compact", json!({"session_id": session_id}))
        .await;
    assert_eq!(compacted["status"], "compacted");
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::CompactionEnd { .. }))
        .await;
    match events.last().map(|params| &params.event) {
        Some(SessionEvent::CompactionEnd { context, .. }) => assert_eq!(*context, None),
        other => panic!("expected compaction_end, got {other:?}"),
    }
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert!(loaded["snapshot"]["info"].get("context").is_none());

    // A context reported after a subsequent compaction is carried on the event.
    env.set_context_usage(Some(ContextUsage {
        prompt_tokens: 25,
        context_window: 1000,
    }));
    env.push_compact(Ok(true));
    client
        .call("session/compact", json!({"session_id": session_id}))
        .await;
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::CompactionEnd { .. }))
        .await;
    match events.last().map(|params| &params.event) {
        Some(SessionEvent::CompactionEnd { context, .. }) => {
            assert_eq!(
                *context,
                Some(ContextUsage {
                    prompt_tokens: 25,
                    context_window: 1000,
                })
            );
        }
        other => panic!("expected compaction_end, got {other:?}"),
    }
}

#[tokio::test]
async fn session_list_reports_updated_at_and_model_sorted_by_mtime() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let first = create_session(&mut client).await;
    let second = create_session(&mut client).await;
    let third = create_session(&mut client).await;
    let store = env.store();
    for (id, model) in [
        (&first, "model-first"),
        (&second, "model-second"),
        (&third, "model-third"),
    ] {
        store
            .append(
                id,
                EntryKind::ModelChange {
                    model: model.to_string(),
                    provider: None,
                },
            )
            .expect("append model change");
    }
    let base = 1_700_000_000_000u64;
    let times = [
        (&first, base + 1000, "model-first"),
        (&second, base + 3000, "model-second"),
        (&third, base + 1000, "model-third"),
    ];
    for (id, millis, _) in &times {
        let system_time = UNIX_EPOCH + Duration::from_millis(*millis);
        let file = std::fs::File::options()
            .write(true)
            .open(store.session_path(id))
            .expect("open session file");
        file.set_times(std::fs::FileTimes::new().set_modified(system_time))
            .expect("set mtime");
    }
    let listed = client.call("session/list", json!({})).await;
    let sessions = listed["sessions"].as_array().expect("sessions");
    assert_eq!(sessions.len(), 3);
    let mut tied = [first.as_str(), third.as_str()];
    tied.sort();
    let expected = [second.as_str(), tied[0], tied[1]];
    for (index, session_id) in expected.iter().enumerate() {
        assert_eq!(sessions[index]["session_id"], *session_id);
    }
    assert_eq!(sessions[0]["updated_at"].as_u64(), Some(base + 3000));
    assert_eq!(sessions[0]["model"], "model-second");
    assert_eq!(sessions[1]["updated_at"].as_u64(), Some(base + 1000));
    assert_eq!(sessions[2]["updated_at"].as_u64(), Some(base + 1000));
    let models: Vec<&str> = sessions
        .iter()
        .map(|entry| entry["model"].as_str().unwrap())
        .collect();
    assert_eq!(
        models,
        vec![
            "model-second",
            if tied[0] == first.as_str() {
                "model-first"
            } else {
                "model-third"
            },
            if tied[1] == first.as_str() {
                "model-first"
            } else {
                "model-third"
            },
        ]
    );
}

#[tokio::test]
async fn interaction_resolve_reports_unknown_status_without_error() {
    let env = TestEnv::new(vec![]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let result = client
        .call(
            "interaction/resolve",
            json!({"session_id": "missing-session", "interaction_id": "missing", "resolution": {"type": "approved"}}),
        )
        .await;
    assert_eq!(result["status"], "unknown");
    assert_eq!(
        serde_json::from_value::<InteractionResolveStatus>(result["status"].clone()).unwrap(),
        InteractionResolveStatus::Unknown
    );
}
