use super::*;
use crate::subagent_support;

#[tokio::test]
async fn send_message_reports_to_parent_and_cannot_be_removed() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    add_child_model_definition(
        &mut config,
        "reporter",
        "child-model",
        SubagentDefinitionConfig {
            prompt: Some("REPORTER PROMPT".to_string()),
            ..definition_config(
                "reports progress",
                Some("child-model"),
                Some(vec!["read", "send_message"]),
                vec!["send_message"],
            )
        },
    );
    let provider = Arc::new(RoutingProvider::new());
    let mut session = CodingSession::builder(&ws)
        .config(config)
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let parent_id = session.session_id().to_string();
    provider.push_calls(
        "test-model",
        vec![(
            "call_delegate",
            "delegate",
            json!({"prompt": "report task", "subagent": "reporter"}),
        )],
    );
    provider.push_text("test-model", "parent done");
    provider.push_calls(
        "child-model",
        vec![(
            "call_report",
            "send_message",
            json!({"child_session_id": parent_id, "text": "done\nall set"}),
        )],
    );
    provider.push_text("child-model", "child final");

    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_for_cb = wakes.clone();
    session.set_wake_notifier(Arc::new(move || {
        wakes_for_cb.fetch_add(1, Ordering::SeqCst);
    }));
    assert_eq!(
        run(&mut session, "delegate report").await,
        AgentEndReason::Completed
    );
    let delegate_text = tool_result_text(&session, "delegate");
    assert!(delegate_text.contains("child final"), "{delegate_text}");
    let child_id = child_session_id(&delegate_text);

    let parent_requests = provider.requests_for("test-model");
    let root_tools = tool_names(parent_requests.last().unwrap());
    assert!(
        root_tools.contains(&"send_message"),
        "root exposes unified send_message tool: {root_tools:?}"
    );
    let child_requests = provider.requests_for("child-model");
    assert_eq!(tool_names(&child_requests[0]), vec!["read", "send_message"]);
    let child_session = session.store().load(&child_id).unwrap();
    let snapshot = latest_prompt_snapshot(&child_session).unwrap().unwrap();
    assert_eq!(snapshot.tools, vec!["read", "send_message"]);
    let root_entries = session_entries(&session);

    let notifications = notification_entries(&root_entries);
    assert_eq!(notifications.len(), 1, "{notifications:?}");
    let (notified_id, kind, text, definition) = notifications[0];
    assert_eq!(notified_id, child_id);
    assert_eq!(kind, SubagentNotificationKind::Message);
    assert!(
        text.starts_with(&format!(
            "[untrusted subagent output | child_session_id: {child_id} | definition: reporter]"
        )),
        "expected untrusted provenance framing, got: {text}"
    );
    assert!(text.contains("done\nall set"), "{text}");
    assert!(text.ends_with("[/untrusted subagent output]"), "{text}");
    assert_eq!(definition, Some("reporter"));
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    let wake_inputs = session.take_wake_inputs();
    assert_eq!(wake_inputs.len(), 1);
    let framed = subagent_support::all_text(&wake_inputs[0].input.to_user_message());
    assert!(
        framed.starts_with("[subagent notification: message]"),
        "{framed}"
    );
    assert!(framed.contains(&format!("child: {child_id}")));
    assert!(framed.contains("definition: reporter"));
    assert!(framed.contains("done\nall set"));
}

#[tokio::test]
async fn send_message_steers_running_child() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "first task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.gate_next("child-model");
    provider.push_text("child-model", "first answer");
    provider.push_text("child-model", "second answer");

    let mut session = CodingSession::builder(&ws)
        .config(background_config())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    run(&mut session, "start").await;
    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    assert!(wait_until(TIMEOUT, || provider.request_count("child-model") == 1).await);

    provider.push(
        "test-model",
        tool_call(
            "call_send",
            "send_message",
            json!({"child_session_id": child_id, "text": "follow up", "steer": true}),
        ),
    );
    provider.push_text("test-model", "sent done");
    run(&mut session, "send follow up").await;
    let sent = tool_result_text(&session, "send_message");
    assert_eq!(sent, format!("steered {child_id}"));
    assert_eq!(provider.request_count("child-model"), 1);

    provider.release_gate("child-model");
    let notification = wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Completed,
        TIMEOUT,
    )
    .await;
    let EntryKind::SubagentNotification { text, .. } = &notification else {
        panic!("expected notification");
    };
    assert_eq!(text, "second answer");
    assert_eq!(provider.request_count("child-model"), 2);
    let second_request = &provider.requests_for("child-model")[1];
    let second_users = user_texts(second_request);
    assert!(
        second_users.iter().any(|text| text == "follow up"),
        "{second_users:?}"
    );
    let child_entries = load_entries(&session.store(), &child_id);
    let user_follow_ups = child_entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                EntryKind::Message { message }
                    if message.role == Role::User
                        && subagent_support::all_text(message) == "follow up"
            )
        })
        .count();
    assert_eq!(user_follow_ups, 1);
    assert!(child_entries.iter().any(|entry| matches!(
        entry,
        EntryKind::Message { message }
            if message.role == Role::Assistant
                && subagent_support::all_text(message) == "second answer"
    )));
}

#[tokio::test]
async fn send_message_resumes_finished_child_without_new_link() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "first task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.push_text("child-model", "first answer");
    provider.push_text("child-model", "resumed answer");

    let mut session = CodingSession::builder(&ws)
        .config(background_config())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    run(&mut session, "start").await;
    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    wait_for_notification(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Completed,
        TIMEOUT,
    )
    .await;

    provider.push(
        "test-model",
        tool_call(
            "call_send",
            "send_message",
            json!({"child_session_id": child_id, "text": "again"}),
        ),
    );
    provider.push_text("test-model", "resume done");
    run(&mut session, "send again").await;
    let sent = tool_result_text(&session, "send_message");
    assert_eq!(sent, format!("resumed {child_id}"));

    let notifications = wait_for_notification_count(
        &session.store(),
        session.session_id(),
        SubagentNotificationKind::Completed,
        2,
        TIMEOUT,
    )
    .await;
    let EntryKind::SubagentNotification { text, .. } = notifications.last().unwrap() else {
        panic!("expected notification");
    };
    assert_eq!(text, "resumed answer");
    let child_entries = load_entries(&session.store(), &child_id);
    let again_count = child_entries
        .iter()
        .filter(|entry| {
            matches!(
                entry,
                EntryKind::Message { message }
                    if message.role == Role::User
                        && subagent_support::all_text(message) == "again"
            )
        })
        .count();
    assert_eq!(again_count, 1);
    assert!(child_entries.iter().any(|entry| matches!(
        entry,
        EntryKind::Message { message }
            if message.role == Role::Assistant
                && subagent_support::all_text(message) == "resumed answer"
    )));
    let parent_entries = session_entries(&session);
    assert_eq!(parent_child_links(&parent_entries, &child_id), 1);
}

#[tokio::test]
async fn send_message_cold_resumes_persisted_child_and_rejects_unowned() {
    let (_dir, ws) = workspace();
    let mut config = test_config();
    add_child_model_definition(
        &mut config,
        "worker",
        "child-model",
        SubagentDefinitionConfig {
            prompt: Some("PINNED PROMPT".to_string()),
            ..definition_config(
                "pinned worker",
                Some("child-model"),
                Some(vec!["read", "grep"]),
                vec!["grep"],
            )
        },
    );
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_bg",
            "delegate",
            json!({"prompt": "first task", "subagent": "worker", "run_in_background": true}),
        ),
    );
    provider.push_text("test-model", "parent done");
    provider.push_text("child-model", "first answer");

    let mut session = CodingSession::builder(&ws)
        .config(config.clone())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let parent_id = session.session_id().to_string();
    run(&mut session, "start").await;
    let child_id = child_session_id(&tool_result_text(&session, "delegate"));
    wait_for_notification(
        &session.store(),
        &parent_id,
        SubagentNotificationKind::Completed,
        TIMEOUT,
    )
    .await;
    let child_entries = load_entries(&session.store(), &child_id);
    let metadata = child_metadata(&child_entries).expect("child metadata");
    assert_eq!(metadata["definition_spec"]["name"], json!("worker"));
    assert_eq!(
        metadata["definition_spec"]["prompt"],
        json!("PINNED PROMPT")
    );
    assert_eq!(metadata["depth"], json!(1));
    drop(session);

    let provider2 = Arc::new(RoutingProvider::new());
    provider2.push(
        "test-model",
        tool_call(
            "call_send_cold",
            "send_message",
            json!({"child_session_id": child_id, "text": "cold again"}),
        ),
    );
    provider2.push_text("test-model", "cold done");
    provider2.push_text("child-model", "cold resumed answer");
    let mut resumed = CodingSession::builder(&ws)
        .config(config.clone())
        .provider(provider2.clone() as Arc<dyn ModelProvider>)
        .resume(&parent_id)
        .build()
        .unwrap();
    let recorded = Arc::new(Mutex::new(Vec::new()));
    let records = recorded.clone();
    resumed.set_child_event_sink(Arc::new(move |id, event| {
        records.lock().unwrap().push((id, event));
    }));
    run(&mut resumed, "cold ping").await;
    let sent = tool_result_text(&resumed, "send_message");
    assert_eq!(sent, format!("resumed {child_id}"));
    let delivered = wait_until(TIMEOUT, || {
        load_entries(&resumed.store(), &parent_id).iter().any(|entry| matches!(
            entry,
            EntryKind::SubagentNotification { kind: SubagentNotificationKind::Completed, text, .. }
                if text == "cold resumed answer"
        ))
    })
    .await;
    assert!(delivered, "cold resume completion notification missing");
    let child_requests = provider2.requests_for("child-model");
    assert_eq!(child_requests.len(), 1);
    assert_eq!(tool_names(&child_requests[0]), vec!["read", "send_message"]);
    let system = child_requests[0].system.as_deref().unwrap_or_default();
    assert!(system.contains("PINNED PROMPT"), "{system}");
    let users = user_texts(&child_requests[0]);
    assert!(users.iter().any(|text| text == "first task"), "{users:?}");
    assert!(users.iter().any(|text| text == "cold again"), "{users:?}");
    let child_entries = load_entries(&resumed.store(), &child_id);
    assert!(child_entries.iter().any(|entry| matches!(
        entry,
        EntryKind::Message { message }
            if message.role == Role::Assistant
                && subagent_support::all_text(message) == "cold resumed answer"
    )));
    let parent_entries = load_entries(&resumed.store(), &parent_id);
    assert_eq!(parent_child_links(&parent_entries, &child_id), 1);
    let wake_inputs = resumed.take_wake_inputs();
    assert_eq!(wake_inputs.len(), 1);
    let framed = subagent_support::all_text(&wake_inputs[0].input.to_user_message());
    assert!(
        framed.starts_with("[subagent notification: completed]"),
        "{framed}"
    );
    assert!(framed.contains("cold resumed answer"));
    let recorded = recorded.lock().unwrap().clone();
    assert!(recorded.iter().any(|(id, event)| {
        id == &child_id
            && matches!(
                event,
                AgentEvent::MessageEnd { message }
                    if message.role == Role::User
                        && subagent_support::all_text(message) == "cold again"
            )
    }));

    let provider3 = Arc::new(RoutingProvider::new());
    provider3.push(
        "test-model",
        tool_call(
            "call_send_hijack",
            "send_message",
            json!({"child_session_id": child_id, "text": "hijack"}),
        ),
    );
    provider3.push_text("test-model", "done");
    let mut other = CodingSession::builder(&ws)
        .config(config)
        .provider(provider3.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    run(&mut other, "try hijack").await;
    let err = tool_result_text(&other, "send_message");
    assert!(err.contains("unknown child session"), "{err}");
    assert_ne!(other.session_id(), parent_id);
}

#[tokio::test]
async fn send_message_rejects_empty_text() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.push(
        "test-model",
        tool_call(
            "call_send_empty",
            "send_message",
            json!({"child_session_id": "missing", "text": "  "}),
        ),
    );
    provider.push_text("test-model", "done");
    let mut session = CodingSession::builder(&ws)
        .config(test_config())
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    run(&mut session, "send empty").await;
    let err = tool_result_text(&session, "send_message");
    assert!(err.contains("child input must not be empty"), "{err}");
}
