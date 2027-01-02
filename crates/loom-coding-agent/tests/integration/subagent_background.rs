use crate::app_server_support;
use crate::subagent_support;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use loom_coding_agent::config::{Config, SubagentSettings};
use loom_coding_agent::session::CodingSession;
use loom_core::{ModelProvider, Role};
use loom_protocol::SessionEvent;
use loom_session::SubagentNotificationKind;
use serde_json::json;

use crate::subagent_support::{
    RoutingProvider, add_child_model_definition, child_metadata, child_session_id, load_entries,
    notification_entries, provider_error, run, session_entries, status_records, test_config,
    tool_call, tool_result_text, wait_for_notification, wait_until, worker_definition, workspace,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn background_config() -> Config {
    let mut config = test_config();
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        worker_definition("child-model"),
    );
    config
}

#[test]
fn default_background_setting_parses_merges_and_defaults() {
    assert!(!SubagentSettings::default().resolved_default_background());
    let parsed: Config = toml::from_str(
        r#"
[subagent]
default_background = true
"#,
    )
    .unwrap();
    assert_eq!(parsed.subagent.default_background, Some(true));
    assert!(parsed.subagent.resolved_default_background());

    let base = Config {
        trust_project: true,
        subagent: SubagentSettings {
            default_background: Some(true),
            ..SubagentSettings::default()
        },
        ..Config::default()
    };
    let empty = Config {
        trust_project: true,
        ..Config::default()
    };
    assert_eq!(
        base.merged_with(&empty).subagent.default_background,
        Some(true)
    );
    let overlay_false = Config {
        subagent: SubagentSettings {
            default_background: Some(false),
            ..SubagentSettings::default()
        },
        ..Config::default()
    };
    let merged = base.merged_with(&overlay_false);
    assert_eq!(merged.subagent.default_background, Some(false));
    assert!(!merged.subagent.resolved_default_background());
    let overlay_true = Config {
        subagent: SubagentSettings {
            default_background: Some(true),
            ..SubagentSettings::default()
        },
        ..Config::default()
    };
    assert_eq!(
        empty.merged_with(&overlay_true).subagent.default_background,
        Some(true)
    );
}

#[tokio::test]
async fn delegate_background_returns_running_and_notifies_next_turn_once() {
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
    provider.push_text("child-model", "child done");

    let mut session = CodingSession::builder(&ws)
        .config(background_config())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    assert_eq!(
        run(&mut session, "start").await,
        loom_core::AgentEndReason::Completed
    );
    let delegate_text = tool_result_text(&session, "delegate");
    let child_id = child_session_id(&delegate_text);
    assert!(
        delegate_text.contains("status: running (background)"),
        "{delegate_text}"
    );
    assert!(
        delegate_text.contains("you will be notified when it completes"),
        "{delegate_text}"
    );
    let started = wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await;
    assert!(started, "child model request did not start");
    let entries = session_entries(&session);
    assert!(
        notification_entries(&entries).is_empty(),
        "notification arrived before child finished"
    );
    assert_eq!(
        status_records(&entries)
            .iter()
            .filter(|record| record["status"] == "running")
            .count(),
        1
    );
    let subagent_records: Vec<_> = entries
        .iter()
        .filter_map(|kind| match kind {
            loom_session::EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent" => Some(data),
            _ => None,
        })
        .collect();
    assert_eq!(subagent_records.len(), 2, "{subagent_records:?}");
    assert_eq!(
        subagent_records[0]["child_session_id"], child_id,
        "parent record must precede the running status record"
    );
    assert!(subagent_records[0].get("record").is_none());
    assert_eq!(subagent_records[1]["record"], "status");

    provider.release_gate("child-model");
    let notification = wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Completed,
        TIMEOUT,
    )
    .await;
    let loom_session::EntryKind::SubagentNotification {
        child_session_id: notified_id,
        definition,
        text,
        ..
    } = &notification
    else {
        panic!("expected notification entry");
    };
    assert_eq!(notified_id, &child_id);
    assert_eq!(definition.as_deref(), Some("worker"));
    assert_eq!(text, "child done");

    let entries = session_entries(&session);
    let statuses = status_records(&entries);
    assert!(
        statuses
            .iter()
            .any(|record| record["status"] == "completed" && record["text"] == "child done")
    );
    let child_entries = load_entries(&session.store(), &child_id);
    assert!(child_entries.iter().any(|entry| matches!(
        entry,
        loom_session::EntryKind::Message { message }
            if message.role == Role::User
                && message.content.iter().any(|block| matches!(
                    block,
                    loom_core::ContentBlock::Text { text } if text == "bg task"
                ))
    )));
    let metadata = child_metadata(&child_entries).expect("child metadata");
    assert_eq!(metadata["record"], json!("child_metadata"));
    assert_eq!(metadata["depth"], json!(1));
    assert_eq!(metadata["definition_spec"]["name"], json!("worker"));
    assert_eq!(metadata["definition_spec"]["model"], json!("child-model"));

    provider.push_text("test-model", "continue done");
    assert_eq!(
        run(&mut session, "continue").await,
        loom_core::AgentEndReason::Completed
    );
    let parent_requests = provider.requests_for("test-model");
    let continue_request = parent_requests.last().expect("continue request");
    let framed: Vec<String> = continue_request
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .map(subagent_support::all_text)
        .filter(|text| text.starts_with("[subagent notification: completed]"))
        .collect();
    assert_eq!(framed.len(), 1, "{:?}", continue_request.messages);
    assert!(framed[0].contains(&format!("child: {child_id}")));
    assert!(framed[0].contains("definition: worker"));
    assert!(framed[0].contains("child done"));
}

#[tokio::test]
async fn background_failure_emits_failed_notification() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "fail task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.push("child-model", provider_error("kid exploded"));

    let mut session = CodingSession::builder(&ws)
        .config(background_config())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    run(&mut session, "start").await;
    let notification = wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Failed,
        TIMEOUT,
    )
    .await;
    let loom_session::EntryKind::SubagentNotification {
        text, definition, ..
    } = &notification
    else {
        panic!("expected notification");
    };
    assert!(text.contains("kid exploded"), "{text}");
    assert_eq!(definition.as_deref(), Some("worker"));
    let entries = session_entries(&session);
    assert!(
        notification_entries(&entries)
            .iter()
            .all(|(_, kind, _, _)| *kind == SubagentNotificationKind::Failed)
    );
    assert!(status_records(&entries).iter().any(|record| {
        record["status"] == "failed"
            && record["error"]
                .as_str()
                .is_some_and(|error| error.contains("kid exploded"))
    }));
}

#[tokio::test]
async fn background_timeout_emits_failed_notification() {
    let (_dir, ws) = workspace();
    let mut config = background_config();
    config.subagent.timeout_ms = Some(250);
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "slow task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    let dropped = provider.pending_forever("child-model");

    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    run(&mut session, "start").await;
    let notification = wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Failed,
        TIMEOUT,
    )
    .await;
    let loom_session::EntryKind::SubagentNotification { text, .. } = &notification else {
        panic!("expected notification");
    };
    assert!(text.contains("timed out"), "{text}");
    let dropped = wait_until(TIMEOUT, || dropped.load(Ordering::SeqCst)).await;
    assert!(dropped, "timed-out child stream was not dropped");
}

#[tokio::test]
async fn app_server_wake_turn_runs_on_background_notification() {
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
    provider.push_text("test-model", "parent turn done");
    provider.push_text("test-model", "wake handled");
    provider.gate_next("child-model");
    provider.push_text("child-model", "child finished");

    let (mut client, _handle) = app_server_support::spawn_server(
        &ws,
        background_config(),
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
    let first_events = tokio::time::timeout(
        TIMEOUT,
        client.events_until(|params| matches!(params.event, SessionEvent::AgentEnd { .. })),
    )
    .await
    .expect("first turn agent_end");
    let tool_text = first_events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                tool_name, result, ..
            } if tool_name == "delegate" => Some(
                result
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        loom_core::ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .expect("delegate tool end event");
    assert!(
        tool_text.contains("status: running (background)"),
        "{tool_text}"
    );
    let child_id = child_session_id(&tool_text);
    app_server_support::wait_idle(&mut client, &session_id).await;

    provider.release_gate("child-model");
    let wake_events = tokio::time::timeout(TIMEOUT, async {
        let mut collected = Vec::new();
        loop {
            let params = client.next_event().await;
            let done = params.session_id == session_id
                && matches!(params.event, SessionEvent::AgentEnd { .. });
            if params.session_id == session_id {
                collected.push(params);
            }
            if done {
                return collected;
            }
        }
    })
    .await
    .expect("wake turn agent_end");
    let framed_user: Vec<String> = wake_events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::User => {
                Some(subagent_support::all_text(message))
            }
            _ => None,
        })
        .filter(|text| text.starts_with("[subagent notification: completed]"))
        .collect();
    assert_eq!(framed_user.len(), 1, "{wake_events:?}");
    assert!(framed_user[0].contains(&format!("child: {child_id}")));
    assert!(framed_user[0].contains("child finished"));
    let assistant_text = wake_events
        .iter()
        .filter_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. } if message.role == Role::Assistant => {
                Some(subagent_support::all_text(message))
            }
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(assistant_text.contains("wake handled"), "{assistant_text}");

    let parent_requests = provider.requests_for("test-model");
    assert_eq!(parent_requests.len(), 3);
    let wake_request = &parent_requests[2];
    let framed_count = wake_request
        .messages
        .iter()
        .filter(|message| {
            message.role == Role::User
                && subagent_support::all_text(message)
                    .starts_with("[subagent notification: completed]")
        })
        .count();
    assert_eq!(framed_count, 1, "{:?}", wake_request.messages);
    let store: Arc<dyn loom_session::SessionStore> = Arc::new(loom_session::FileSessionStore::new(
        loom_coding_agent::session::sessions_dir(&ws),
    ));
    let entries = load_entries(&store, &session_id);
    let user_messages = entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                loom_session::EntryKind::Message { message } if message.role == Role::User
            )
        })
        .count();
    assert_eq!(
        user_messages, 1,
        "wake turn must not append an extra user message"
    );
    assert_eq!(
        notification_entries(&entries)
            .iter()
            .filter(|(_, kind, _, _)| *kind == SubagentNotificationKind::Completed)
            .count(),
        1
    );

    app_server_support::wait_idle(&mut client, &session_id).await;
    let framed = |messages: &serde_json::Value| -> Vec<serde_json::Value> {
        messages
            .as_array()
            .expect("messages array")
            .iter()
            .filter(|item| {
                let message = &item["message"];
                message["role"] == "user"
                    && message["content"].as_array().is_some_and(|blocks| {
                        blocks.iter().any(|block| {
                            block["text"].as_str().is_some_and(|text| {
                                text.starts_with("[subagent notification: completed]")
                            })
                        })
                    })
            })
            .cloned()
            .collect()
    };
    let history = client
        .call(
            "session/history",
            json!({"session_id": session_id, "limit": 100}),
        )
        .await;
    let history_framed = framed(&history["messages"]);
    assert_eq!(history_framed.len(), 1, "{history:?}");
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    let loaded_framed = framed(&loaded["snapshot"]["messages"]);
    assert_eq!(loaded_framed, history_framed);
    let subscribed = client
        .call("session/subscribe", json!({"session_id": session_id}))
        .await;
    let subscribed_framed = framed(&subscribed["snapshot"]["messages"]);
    assert_eq!(subscribed_framed, history_framed);
}

#[tokio::test]
async fn stop_subagent_cancels_without_notification_and_rejects_errors() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "long task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    let dropped = provider.pending_forever("child-model");

    let mut session = CodingSession::builder(&ws)
        .config(background_config())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    run(&mut session, "start").await;
    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    let started = wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await;
    assert!(started, "child did not start");

    provider.push(
        "test-model",
        tool_call(
            "call_stop",
            "stop_subagent",
            json!({"child_session_id": child_id}),
        ),
    );
    provider.push_text("test-model", "stopped done");
    run(&mut session, "stop it").await;
    let stop_text = tool_result_text(&session, "stop_subagent");
    assert_eq!(stop_text, format!("killed {child_id}"));
    let dropped = wait_until(TIMEOUT, || dropped.load(Ordering::SeqCst)).await;
    assert!(dropped, "stopped child stream was not dropped");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let entries = session_entries(&session);
    assert!(
        notification_entries(&entries).is_empty(),
        "stopped child must not notify parent: {:?}",
        notification_entries(&entries)
    );

    provider.push(
        "test-model",
        tool_call(
            "call_stop_again",
            "stop_subagent",
            json!({"child_session_id": child_id}),
        ),
    );
    provider.push_text("test-model", "done");
    run(&mut session, "stop again").await;
    let err = tool_result_text(&session, "stop_subagent");
    assert!(err.contains("has been killed"), "{err}");

    provider.push(
        "test-model",
        tool_call(
            "call_stop_unknown",
            "stop_subagent",
            json!({"child_session_id": "missing-child"}),
        ),
    );
    provider.push_text("test-model", "done");
    run(&mut session, "stop unknown").await;
    let err = tool_result_text(&session, "stop_subagent");
    assert!(err.contains("unknown child session"), "{err}");
}

#[tokio::test]
async fn dropping_session_cancels_running_background_child() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "long task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    let dropped = provider.pending_forever("child-model");

    let mut session = CodingSession::builder(&ws)
        .config(background_config())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    run(&mut session, "start").await;
    let started = wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await;
    assert!(started, "child did not start");
    let store = session.store();
    let parent_id = session.session_id().to_string();
    drop(session);
    let dropped = wait_until(TIMEOUT, || dropped.load(Ordering::SeqCst)).await;
    assert!(dropped, "dropping the session did not cancel the child");
    tokio::time::sleep(Duration::from_millis(50)).await;
    let entries = load_entries(&store, &parent_id);
    assert!(notification_entries(&entries).is_empty());
}

#[tokio::test]
async fn default_background_setting_controls_delegate_mode() {
    let (_dir, ws) = workspace();
    let mut config = background_config();
    config.subagent = SubagentSettings {
        default_background: Some(true),
        ..SubagentSettings::default()
    };
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_default_bg",
            "delegate",
            json!({"prompt": "default bg task", "subagent": "worker"}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.gate_next("child-model");
    provider.push_text("child-model", "child done");

    let mut session = CodingSession::builder(&ws)
        .config(config.clone())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    run(&mut session, "start").await;
    let text = tool_result_text(&session, "delegate");
    assert!(text.contains("status: running (background)"), "{text}");
    provider.release_gate("child-model");
    wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Completed,
        TIMEOUT,
    )
    .await;

    let provider2 = Arc::new(RoutingProvider::new());
    provider2.push(
        "test-model",
        tool_call(
            "call_fg_override",
            "delegate",
            json!({
                "prompt": "foreground task",
                "subagent": "worker",
                "run_in_background": false
            }),
        ),
    );
    provider2.push_text("test-model", "parent done");
    provider2.push_text("child-model", "foreground done");
    let mut session2 = CodingSession::builder(&ws)
        .config(config)
        .provider(provider2.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    run(&mut session2, "start").await;
    let text = tool_result_text(&session2, "delegate");
    assert!(text.contains("foreground done"), "{text}");
    assert!(!text.contains("status: running (background)"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn fast_finishing_and_failing_background_children_do_not_leak_active_count() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    let session = CodingSession::builder(&ws)
        .config(background_config())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let host = session.subagent_host();
    let def = host.resolve_definition("worker").unwrap();

    let iterations = 20;
    let mut child_ids = Vec::with_capacity(iterations);
    for i in 0..iterations {
        if i % 2 == 0 {
            provider.push_text("child-model", "instant done");
        } else {
            provider.push("child-model", provider_error("instant fail"));
        }
        let handle = host
            .delegate_background(
                loom_subagent::ChildSessionSpec::new(
                    session.session_id().to_string(),
                    loom_subagent::ChildSessionMode::Fresh,
                )
                .with_definition(def.clone()),
                "finish immediately",
                false,
                None,
            )
            .await
            .unwrap();
        child_ids.push(handle.child_session_id);
    }

    let all_done = wait_until(TIMEOUT, || {
        let entries = session_entries(&session);
        let statuses = status_records(&entries);
        let terminal_count = child_ids
            .iter()
            .filter(|id| {
                statuses.iter().any(|record| {
                    record["child_session_id"] == id.as_str()
                        && matches!(record["status"].as_str(), Some("completed" | "failed"))
                })
            })
            .count();
        terminal_count == iterations
            && child_ids.iter().all(|id| {
                host.runtime().child_status(id).is_none_or(|status| {
                    matches!(
                        status.state,
                        loom_subagent::ChildState::Idle | loom_subagent::ChildState::Failed
                    )
                })
            })
    })
    .await;
    assert!(
        all_done,
        "all fast background children must reach terminal state"
    );
    let settled = wait_until(TIMEOUT, || host.background_active_count() == 0).await;
    assert!(
        settled,
        "fast-finishing/failing background children leaked background_active_count={}",
        host.background_active_count()
    );
}
