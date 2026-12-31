use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use loom_core::{AgentEvent, AgentInput, ErrorKind, LoomError, Message};
use loom_session::{
    EntryKind, FileSessionStore, SessionStore, SubagentNotificationKind,
    subagent_notification_message,
};
use loom_subagent::{
    ADVISORY_WAKE_TURN_LIMIT, ChildEventForwarder, ChildEventSerializer, ChildNotification,
    ChildNotificationKind, ChildNotificationSink, ChildSessionMode, MAX_STATUS_TEXT_CHARS,
    NotificationDelivery, NotificationWakeInput, ParentNotificationDispatcher, SubAgentEvent,
    SubagentNotifications, notification_sink, status_event_sink, truncate_status_text,
};

fn temp_store() -> (tempfile::TempDir, Arc<dyn SessionStore>) {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn SessionStore> = Arc::new(FileSessionStore::new(dir.path()));
    (dir, store)
}

#[test]
fn deliver_appends_notification_and_only_wakes_owner_parent() {
    let (_dir, store) = temp_store();
    let root = store.create().unwrap().id;
    let nested = store.create().unwrap().id;
    let notifications = SubagentNotifications::new(store.clone());
    notifications.set_owner(root.clone());
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = wakes.clone();
    notifications.set_waker(Some(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    })));

    let delivery = notifications
        .deliver(
            &nested,
            SubagentNotificationKind::Message,
            "child-1",
            Some("worker"),
            "hi",
        )
        .unwrap();
    assert_eq!(delivery, NotificationDelivery::Persisted);
    assert_eq!(wakes.load(Ordering::SeqCst), 0);
    assert!(notifications.take_wake_inputs().is_empty());
    assert_eq!(notifications.pending_wake_count(), 0);
    let nested_entry = store
        .load(&nested)
        .unwrap()
        .entries
        .into_iter()
        .find_map(|entry| match entry.kind {
            EntryKind::SubagentNotification {
                child_session_id,
                kind,
                text,
                definition,
                tool_use_id,
                usage,
            } => Some((child_session_id, kind, text, definition, tool_use_id, usage)),
            _ => None,
        })
        .expect("notification entry appended to nested parent");
    assert_eq!(
        nested_entry,
        (
            "child-1".to_string(),
            SubagentNotificationKind::Message,
            "hi".to_string(),
            Some("worker".to_string()),
            None,
            None,
        )
    );

    let delivery = notifications
        .deliver(
            &root,
            SubagentNotificationKind::Completed,
            "child-2",
            None,
            "done",
        )
        .unwrap();
    assert_eq!(delivery, NotificationDelivery::Queued);
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    assert_eq!(notifications.pending_wake_count(), 1);
    let inputs = notifications.take_wake_inputs();
    assert_eq!(inputs.len(), 1);
    let expected_frame =
        subagent_notification_message(SubagentNotificationKind::Completed, "child-2", None, "done");
    assert_eq!(
        inputs[0],
        NotificationWakeInput {
            input: AgentInput::text(expected_frame.clone()),
            entry_backed: true,
            reserved_slot: true,
            queue_only: false,
        }
    );
    assert_eq!(
        store.load(&root).unwrap().project().unwrap(),
        vec![Message::user(expected_frame)]
    );
    assert_eq!(notifications.pending_wake_count(), 0);
}

#[test]
fn dispatcher_can_steer_queue_or_wake_and_only_runs_for_owner() {
    let (_dir, store) = temp_store();
    let root = store.create().unwrap().id;
    let nested = store.create().unwrap().id;
    for mode in [
        NotificationDelivery::Steered,
        NotificationDelivery::Queued,
        NotificationDelivery::Woke,
    ] {
        let notifications = SubagentNotifications::new(store.clone());
        notifications.set_owner(root.clone());
        let observed = Arc::new(Mutex::new(Vec::new()));
        let recorded = observed.clone();
        let dispatcher: ParentNotificationDispatcher = Arc::new(move |parent, input| {
            recorded.lock().unwrap().push((parent.to_string(), input));
            Ok(mode)
        });
        notifications.set_dispatcher(Some(dispatcher));

        let delivery = notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                "child-1",
                Some("worker"),
                "done",
            )
            .unwrap();
        assert_eq!(delivery, mode);
        assert_eq!(notifications.pending_wake_count(), 0);
        assert!(notifications.take_wake_inputs().is_empty());
        let recorded = observed.lock().unwrap();
        assert_eq!(recorded.len(), 1);
        assert_eq!(recorded[0].0, root);
        assert_eq!(
            recorded[0].1,
            AgentInput::text(subagent_notification_message(
                SubagentNotificationKind::Completed,
                "child-1",
                Some("worker"),
                "done",
            ))
        );
        drop(recorded);

        let entry_appended = store
            .load(&root)
            .unwrap()
            .entries
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::SubagentNotification { .. }));
        assert!(entry_appended);

        let delivery = notifications
            .deliver(
                &nested,
                SubagentNotificationKind::Completed,
                "child-2",
                None,
                "nested",
            )
            .unwrap();
        assert_eq!(delivery, NotificationDelivery::Persisted);
        assert_eq!(observed.lock().unwrap().len(), 1);
    }
}

#[test]
fn dispatcher_errors_propagate_after_entry_is_appended() {
    let (_dir, store) = temp_store();
    let root = store.create().unwrap().id;
    let notifications = SubagentNotifications::new(store.clone());
    notifications.set_owner(root.clone());
    notifications.set_dispatcher(Some(Arc::new(|_, _| {
        Err(LoomError::new(ErrorKind::Internal, "steer failed"))
    })));
    let error = notifications
        .deliver(
            &root,
            SubagentNotificationKind::Message,
            "child-1",
            None,
            "hello",
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Internal);
    assert_eq!(error.message, "steer failed");
    assert!(
        store
            .load(&root)
            .unwrap()
            .entries
            .iter()
            .any(|entry| matches!(&entry.kind, EntryKind::SubagentNotification { .. }))
    );
}

#[test]
fn advisory_wake_cap_limits_reservations_and_releases_steered_inputs() {
    assert_eq!(ADVISORY_WAKE_TURN_LIMIT, 8);
    let (_dir, store) = temp_store();
    let root = store.create().unwrap().id;
    let notifications = SubagentNotifications::new(store.clone());
    notifications.set_owner(root.clone());
    notifications.set_wake_turn_limit(Some(2));
    let wakes = Arc::new(AtomicUsize::new(0));
    let counter = wakes.clone();
    notifications.set_waker(Some(Arc::new(move || {
        counter.fetch_add(1, Ordering::SeqCst);
    })));

    assert_eq!(
        notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                "child-1",
                None,
                "one",
            )
            .unwrap(),
        NotificationDelivery::Queued
    );
    assert_eq!(
        notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                "child-2",
                None,
                "two",
            )
            .unwrap(),
        NotificationDelivery::Queued
    );
    assert_eq!(
        notifications
            .deliver(
                &root,
                SubagentNotificationKind::Completed,
                "child-3",
                None,
                "three",
            )
            .unwrap(),
        NotificationDelivery::Capped
    );
    assert_eq!(notifications.consecutive_wake_turns(), 2);
    assert_eq!(notifications.pending_wake_count(), 2);
    assert_eq!(wakes.load(Ordering::SeqCst), 2);
    let inputs = notifications.take_wake_inputs();
    assert_eq!(inputs.len(), 2);

    notifications.release_steered(&inputs[0].input.to_user_message());
    assert_eq!(notifications.consecutive_wake_turns(), 1);
    notifications.begin_wake_turn(&inputs[1].input);
    assert_eq!(
        notifications.consecutive_wake_turns(),
        1,
        "claiming a reserved wake turn must not double count"
    );
    notifications.begin_wake_turn(&inputs[1].input);
    assert_eq!(notifications.consecutive_wake_turns(), 2);
    notifications.reset_wake_turns();
    assert_eq!(notifications.consecutive_wake_turns(), 0);

    notifications.note_wake_turn();
    assert_eq!(notifications.consecutive_wake_turns(), 1);
    notifications.clear_wake_inputs();
    assert_eq!(notifications.pending_wake_count(), 0);
}

#[test]
fn status_event_sink_records_status_and_truncates_summary() {
    let (_dir, store) = temp_store();
    let parent = store.create().unwrap().id;
    let sink = status_event_sink(store.clone(), parent.clone());
    let long = "x".repeat(MAX_STATUS_TEXT_CHARS + 10);
    sink(SubAgentEvent::started("child-1", ChildSessionMode::Fresh));
    sink(SubAgentEvent::completed("child-1", Some(long.clone())));
    sink(SubAgentEvent::failed("child-2", "boom"));
    sink(SubAgentEvent::message(
        "child-2",
        "parent",
        serde_json::json!({}),
    ));

    let session = store.load(&parent).unwrap();
    let records: Vec<_> = session
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::Custom {
                namespace: Some(namespace),
                data,
            } if namespace == "subagent" => Some(data.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(records.len(), 3);
    assert_eq!(
        records[0],
        serde_json::json!({
            "record": "status",
            "child_session_id": "child-1",
            "status": "running",
        })
    );
    assert_eq!(records[1]["status"], "completed");
    assert_eq!(records[1]["child_session_id"], "child-1");
    let text = records[1]["text"].as_str().unwrap();
    assert_eq!(text.chars().count(), MAX_STATUS_TEXT_CHARS);
    assert!(text.ends_with("..."));
    assert_eq!(
        records[2],
        serde_json::json!({
            "record": "status",
            "child_session_id": "child-2",
            "status": "failed",
            "error": "boom",
        })
    );
}

#[test]
fn truncate_status_text_preserves_short_text_and_char_boundaries() {
    assert_eq!(
        truncate_status_text(&"a".repeat(MAX_STATUS_TEXT_CHARS)),
        "a".repeat(MAX_STATUS_TEXT_CHARS)
    );
    let long = format!("{}é", "a".repeat(MAX_STATUS_TEXT_CHARS));
    let truncated = truncate_status_text(&long);
    assert_eq!(truncated.chars().count(), MAX_STATUS_TEXT_CHARS);
    assert!(truncated.ends_with("..."));
}

#[test]
fn notification_sink_maps_kinds_and_failed_diff_summary() {
    let (_dir, store) = temp_store();
    let root = store.create().unwrap().id;
    let notifications = SubagentNotifications::new(store.clone());
    notifications.set_owner(root.clone());
    let sink: ChildNotificationSink = notification_sink(notifications.clone(), root.clone());
    sink(ChildNotification {
        child_session_id: "child-1".to_string(),
        kind: ChildNotificationKind::Failed,
        text: "child failed".to_string(),
        definition: Some("worker".to_string()),
        diff_summary: Some("new.txt | 1 +".to_string()),
    });
    sink(ChildNotification {
        child_session_id: "child-2".to_string(),
        kind: ChildNotificationKind::Message,
        text: "progress".to_string(),
        definition: None,
        diff_summary: None,
    });
    let session = store.load(&root).unwrap();
    let entries: Vec<_> = session
        .entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::SubagentNotification {
                child_session_id,
                kind,
                text,
                ..
            } => Some((child_session_id.clone(), *kind, text.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].0, "child-1");
    assert_eq!(entries[0].1, SubagentNotificationKind::Failed);
    assert!(entries[0].2.contains("child failed"));
    assert!(entries[0].2.contains("--- subagent diff ---"));
    assert!(entries[0].2.contains("new.txt | 1 +"));
    assert_eq!(entries[1].0, "child-2");
    assert_eq!(entries[1].1, SubagentNotificationKind::Message);
    assert_eq!(entries[1].2, "progress");
    assert_eq!(notifications.pending_wake_count(), 2);
}

struct TrackingSerializer {
    active: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
    invoke_twice: bool,
}

impl ChildEventSerializer for TrackingSerializer {
    fn serialize(&self, run: &mut dyn FnMut()) {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.active.store(true, Ordering::SeqCst);
        run();
        if self.invoke_twice {
            run();
        }
        assert!(self.active.load(Ordering::SeqCst));
        self.active.store(false, Ordering::SeqCst);
    }
}

#[test]
fn child_event_forwarder_pairs_events_with_child_id_and_serializes_forwarding() {
    let forwarder = ChildEventForwarder::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    forwarder.set_sink(Arc::new(move |child_session_id, event| {
        recorded.lock().unwrap().push((child_session_id, event));
    }));

    let active = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    forwarder.set_serializer(Arc::new(TrackingSerializer {
        active: active.clone(),
        calls: calls.clone(),
        invoke_twice: true,
    }));

    let event = AgentEvent::AgentStart;
    let mut persist_calls = 0;
    forwarder
        .persist_and_forward("child-1", &event, || {
            assert!(active.load(Ordering::SeqCst));
            persist_calls += 1;
            Ok(())
        })
        .unwrap();
    assert_eq!(persist_calls, 1);
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!active.load(Ordering::SeqCst));
    assert_eq!(
        *seen.lock().unwrap(),
        vec![("child-1".to_string(), AgentEvent::AgentStart)]
    );

    let before = seen.lock().unwrap().len();
    let error = forwarder
        .persist_and_forward("child-1", &AgentEvent::AgentStart, || {
            Err(LoomError::new(ErrorKind::Session, "persist failed"))
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Session);
    assert_eq!(seen.lock().unwrap().len(), before);

    forwarder.emit("child-2", &AgentEvent::AgentStart);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            ("child-1".to_string(), AgentEvent::AgentStart),
            ("child-2".to_string(), AgentEvent::AgentStart),
        ]
    );

    // Without a serializer, forwarding still runs once.
    let plain = ChildEventForwarder::new();
    let seen_plain = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen_plain.clone();
    plain.set_sink(Arc::new(move |id, event| {
        recorded.lock().unwrap().push((id, event));
    }));
    plain
        .persist_and_forward("child-3", &AgentEvent::AgentStart, || Ok(()))
        .unwrap();
    assert_eq!(seen_plain.lock().unwrap().len(), 1);
}

#[test]
fn notifications_expose_child_event_forwarding_seam() {
    let (_dir, store) = temp_store();
    let notifications = SubagentNotifications::new(store);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = seen.clone();
    notifications.set_child_event_sink(Arc::new(move |id, event| {
        recorded.lock().unwrap().push((id, event));
    }));
    let active = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    notifications.set_child_event_serializer(Arc::new(TrackingSerializer {
        active: active.clone(),
        calls: calls.clone(),
        invoke_twice: false,
    }));

    let event = AgentEvent::AgentStart;
    notifications
        .persist_and_forward_child_event("child-1", &event, || {
            assert!(active.load(Ordering::SeqCst));
            Ok(())
        })
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![("child-1".to_string(), AgentEvent::AgentStart)]
    );

    let forwarded = notifications.child_events();
    forwarded.emit("child-2", &AgentEvent::AgentStart);
    assert_eq!(seen.lock().unwrap().len(), 2);
}
