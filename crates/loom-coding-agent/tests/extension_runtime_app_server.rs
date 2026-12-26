mod app_server_support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use app_server_support::{
    Client, create_session, spawn_server, test_config, text_prompt, text_response,
    tool_call_response, wait_idle,
};
use loom_coding_agent::session::sessions_dir;
use loom_core::{ContentBlock, ModelProvider, Role};
use loom_protocol::{ExtensionStateLevel, ExtensionStateStatus, SessionEvent, SessionEventParams};
use loom_session::{EntryKind, ExtensionInputVisibility, FileSessionStore, SessionStore};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use tempfile::tempdir;

fn workspace() -> (tempfile::TempDir, PathBuf) {
    let dir = tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    (dir, ws)
}

fn write_script(workspace: &Path, name: &str, contents: &str) {
    let dir = workspace.join(".loom").join("extensions");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(name), contents).unwrap();
}

fn scripted_config() -> loom_coding_agent::config::Config {
    let mut config = test_config();
    config.trust_project = true;
    config
}

fn stored_entries(ws: &Path, session_id: &str) -> Vec<EntryKind> {
    let store = FileSessionStore::new(sessions_dir(ws));
    store
        .load(session_id)
        .unwrap()
        .entries
        .into_iter()
        .map(|entry| entry.kind)
        .collect()
}

fn message_text(message: &loom_core::Message) -> String {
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
                Some(message_text(message))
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
                let text = message_text(message);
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

#[tokio::test]
async fn lua_tool_state_update_emits_extension_state_event_and_snapshot() {
    let (_dir, ws) = workspace();
    write_script(
        &ws,
        "state.lua",
        r#"
loom.register_tool{
  name = "set_goal",
  description = "Set goal state",
  schema = { type = "object", properties = { status = { type = "string" } } },
  execute = function(args, ctx)
    local id = loom.set_state{
      key = "goal",
      value = { status = args.status, objective = "ship it" },
      status = { text = "Goal active", level = "success" },
    }
    return "goal:" .. id
  end,
}
"#,
    );
    let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![
        tool_call_response("call-1", "set_goal", json!({"status": "active"})),
        text_response("goal set"),
    ]));
    let (mut client, _handle) = spawn_server(&ws, scripted_config(), Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "set the goal", "follow_up"),
        )
        .await;

    let events = collect_until(&mut client, Duration::from_secs(5), |events| {
        agent_end_count(events) >= 1
            && state_events(events)
                .iter()
                .any(|(_, key, _, _, _)| key == "goal")
    })
    .await;
    let states = state_events(&events);
    let goal = states
        .iter()
        .find(|(_, key, _, _, _)| key == "goal")
        .expect("extension state event");
    assert_eq!(goal.0, "state");
    assert!(goal.2 >= 1);
    assert_eq!(goal.3, json!({"status": "active", "objective": "ship it"}));
    assert_eq!(
        goal.4,
        Some(ExtensionStateStatus {
            text: "Goal active".to_string(),
            level: ExtensionStateLevel::Success,
        })
    );
    assert_eq!(assistant_message_texts(&events), vec!["goal set"]);

    let snapshot = wait_idle(&mut client, &session_id).await;
    assert_eq!(
        snapshot["extension_states"],
        json!([{
            "extension": "state",
            "key": "goal",
            "revision": goal.2,
            "value": {"status": "active", "objective": "ship it"},
            "status": {"text": "Goal active", "level": "success"}
        }])
    );
    let entries = stored_entries(&ws, &session_id);
    assert!(entries.iter().any(|entry| matches!(
        entry,
        EntryKind::ExtensionState {
            extension,
            key,
            value,
            status: Some(status),
        } if extension == "state"
            && key == "goal"
            && *value == json!({"status": "active", "objective": "ship it"})
            && status.text == "Goal active"
            && status.level == loom_session::ExtensionStateLevel::Success
    )));
}

#[tokio::test]
async fn queue_delivery_queues_behind_active_turn_and_runs_as_follow_up() {
    let (_dir, ws) = workspace();
    write_script(
        &ws,
        "queuer.lua",
        r#"
loom.register_tool{
  name = "queue_note",
  description = "Queue an extension input",
  schema = { type = "object", properties = {} },
  execute = function(args, ctx)
    ctx.request_input{
      trigger = "note",
      delivery = "queue",
      visibility = "user",
      idempotency_key = "q-1",
      input = "queued extension input",
    }
    return "queued"
  end,
}
loom.on("extension_input_result", function(ev)
  loom.set_state{
    key = "queue_result",
    value = { outcome = ev.outcome, reason = ev.reason },
  }
end)
"#,
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_response("call-queue", "queue_note", json!({})),
        text_response("first reply"),
        text_response("second reply"),
    ]));
    let (mut client, _handle) = spawn_server(
        &ws,
        scripted_config(),
        Some(provider.clone() as Arc<dyn ModelProvider>),
    );
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "start", "follow_up"),
        )
        .await;

    let events = collect_until(&mut client, Duration::from_secs(5), |events| {
        agent_end_count(events) >= 2
            && state_events(events)
                .iter()
                .any(|(_, key, _, _, _)| key == "queue_result")
    })
    .await;
    assert_eq!(
        user_message_texts(&events),
        vec!["start", "queued extension input"]
    );
    assert_eq!(
        assistant_message_texts(&events),
        vec!["first reply", "second reply"]
    );
    let states = state_events(&events);
    let result = states
        .iter()
        .find(|(_, key, _, _, _)| key == "queue_result")
        .expect("extension input result state");
    assert_eq!(result.0, "queuer");
    assert_eq!(result.3["outcome"], "queued");
    assert!(result.3.get("reason").is_none_or(Value::is_null));

    let requests = provider.requests();
    assert_eq!(requests.len(), 3, "first turn twice then one wake turn");
    let first_turn_second_call = format!("{:?}", requests[1].messages);
    assert!(
        !first_turn_second_call.contains("queued extension input"),
        "queue-only input must not steer the active turn: {first_turn_second_call}"
    );
    let wake_turn_messages: Vec<String> = requests[2].messages.iter().map(message_text).collect();
    assert_eq!(
        wake_turn_messages
            .iter()
            .filter(|text| {
                text.contains("[context-item source=\"extension:queuer\" trust=\"untrusted\" kind=\"extension_input\"]")
                    && text.contains("queued extension input")
                    && text.contains("[/context-item]")
            })
            .count(),
        1,
        "{wake_turn_messages:?}"
    );

    wait_idle(&mut client, &session_id).await;
    let entries = stored_entries(&ws, &session_id);
    assert!(entries.iter().any(|entry| matches!(
        entry,
        EntryKind::ExtensionInput {
            extension,
            source,
            trigger,
            visibility,
            idempotency_key,
            message,
        } if extension == "queuer"
            && source == "extension:queuer"
            && trigger == "note"
            && *visibility == ExtensionInputVisibility::User
            && idempotency_key == "q-1"
            && message_text(message) == "queued extension input"
    )));
}

#[tokio::test]
async fn settled_continuation_runs_after_idle_and_tracks_last_trigger() {
    let (_dir, ws) = workspace();
    write_script(
        &ws,
        "settler.lua",
        r#"
loom.on("agent_settled", function(ev, ctx)
  loom.set_state{
    key = "settled",
    value = {
      trigger = ev.trigger,
      scope_trigger = ev.scope and ev.scope.trigger or nil,
      reason = ev.reason,
    },
  }
  if ev.trigger == "user" and ev.reason == "completed" then
    return {
      action = "continue",
      input = {
        trigger = "auto_continue",
        delivery = "start_if_idle",
        visibility = "model_only",
        idempotency_key = "settle-1",
        input = "auto continue",
      },
    }
  end
end)
"#,
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_response("first reply"),
        text_response("continued reply"),
    ]));
    let (mut client, _handle) = spawn_server(
        &ws,
        scripted_config(),
        Some(provider.clone() as Arc<dyn ModelProvider>),
    );
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "hello", "follow_up"),
        )
        .await;

    let events = collect_until(&mut client, Duration::from_secs(5), |events| {
        agent_end_count(events) >= 2
            && state_events(events)
                .iter()
                .filter(|(_, key, _, _, _)| key == "settled")
                .count()
                >= 2
    })
    .await;
    assert_eq!(user_message_texts(&events), vec!["hello"]);
    assert_eq!(
        assistant_message_texts(&events),
        vec!["first reply", "continued reply"]
    );
    let states = state_events(&events);
    let settled: Vec<_> = states
        .iter()
        .filter(|(_, key, _, _, _)| key == "settled")
        .collect();
    assert_eq!(settled.len(), 2);
    assert!(settled[0].2 >= 1);
    assert_eq!(settled[0].3["trigger"], "user");
    assert_eq!(settled[0].3["scope_trigger"], "user");
    assert_eq!(settled[0].3["reason"], "completed");
    assert!(settled[1].2 > settled[0].2);
    assert_eq!(settled[1].3["trigger"], "extension:settler");
    assert_eq!(settled[1].3["scope_trigger"], "extension:settler");
    assert_eq!(settled[1].3["reason"], "completed");

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    let wake_messages: Vec<String> = requests[1].messages.iter().map(message_text).collect();
    assert_eq!(
        wake_messages
            .iter()
            .filter(|text| {
                text.contains("[context-item source=\"extension:settler\" trust=\"untrusted\" kind=\"extension_input\"]")
                    && text.contains("auto continue")
                    && text.contains("[/context-item]")
            })
            .count(),
        1,
        "{wake_messages:?}"
    );

    wait_idle(&mut client, &session_id).await;
    let entries = stored_entries(&ws, &session_id);
    assert!(entries.iter().any(|entry| matches!(
        entry,
        EntryKind::ExtensionInput {
            extension,
            source,
            trigger,
            visibility,
            idempotency_key,
            message,
        } if extension == "settler"
            && source == "extension:settler"
            && trigger == "auto_continue"
            && *visibility == ExtensionInputVisibility::ModelOnly
            && idempotency_key == "settle-1"
            && message_text(message) == "auto continue"
    )));
}

#[tokio::test]
async fn settled_invalid_key_refusal_records_state_without_starting_wake_turn() {
    let (_dir, ws) = workspace();
    write_script(
        &ws,
        "keyless.lua",
        r#"
loom.on("agent_settled", function(ev)
  if ev.trigger ~= "user" then return nil end
  return {
    action = "continue",
    input = {
      trigger = "auto_continue",
      delivery = "start_if_idle",
      input = "missing key",
    },
  }
end)
loom.on("extension_input_result", function(ev)
  loom.set_state{
    key = "result",
    value = { outcome = ev.outcome, reason = ev.reason },
  }
end)
"#,
    );
    let provider = Arc::new(ScriptedProvider::new(vec![
        text_response("first reply"),
        text_response("should not run"),
    ]));
    let (mut client, _handle) = spawn_server(
        &ws,
        scripted_config(),
        Some(provider.clone() as Arc<dyn ModelProvider>),
    );
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "hello", "follow_up"),
        )
        .await;

    let events = collect_until(&mut client, Duration::from_secs(5), |events| {
        agent_end_count(events) >= 1
            && state_events(events)
                .iter()
                .any(|(_, key, _, _, _)| key == "result")
    })
    .await;
    assert_eq!(agent_end_count(&events), 1);
    assert_eq!(assistant_message_texts(&events), vec!["first reply"]);
    let states = state_events(&events);
    let result = states
        .iter()
        .find(|(_, key, _, _, _)| key == "result")
        .expect("refusal state event");
    assert_eq!(result.0, "keyless");
    assert_eq!(result.3["outcome"], "refused");
    assert_eq!(result.3["reason"], "invalid_input");

    wait_idle(&mut client, &session_id).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(provider.requests().len(), 1);
    let entries = stored_entries(&ws, &session_id);
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry, EntryKind::ExtensionInput { .. })),
        "{entries:?}"
    );
    assert!(!entries.iter().any(|entry| matches!(
        entry,
        EntryKind::Message { message }
            if message.role == Role::Assistant && message_text(message) == "should not run"
    )));
}
