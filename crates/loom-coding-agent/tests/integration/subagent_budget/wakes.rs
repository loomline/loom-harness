use super::*;

#[tokio::test]
async fn advisory_wake_cap_skips_wake_but_still_appends_entry() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("wake reply"))],
        vec![ModelEvent::Message(Message::assistant_text("normal reply"))],
        vec![ModelEvent::Message(Message::assistant_text("again"))],
    ]));
    let mut session = CodingSession::builder(&ws)
        .config(budget_config(false, 1000, vec![]))
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = wakes.clone();
    session.set_wake_notifier(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    let mut noop = |_: &AgentEvent| {};
    let end = session
        .run_wake_turn(
            AgentInput::text("wake"),
            CancellationToken::new(),
            &mut noop,
        )
        .await
        .unwrap();
    assert_eq!(end, AgentEndReason::Completed);
    assert_eq!(session.notifications().consecutive_wake_turns(), 1);
    assert_eq!(run(&mut session, "normal").await, AgentEndReason::Completed);
    assert_eq!(
        session.notifications().consecutive_wake_turns(),
        0,
        "normal user turn resets the wake counter"
    );

    for _ in 0..ADVISORY_WAKE_TURN_LIMIT {
        session.notifications().note_wake_turn();
    }
    let _ = session.take_wake_inputs();
    session
        .notifications()
        .deliver(
            session.session_id(),
            SubagentNotificationKind::Completed,
            "child-cap",
            None,
            "over cap",
        )
        .unwrap();
    assert_eq!(wakes.load(Ordering::SeqCst), 0);
    assert!(session.take_wake_inputs().is_empty());
    assert!(session_entries(&session).iter().any(|entry| matches!(
        entry,
        EntryKind::SubagentNotification { text, .. } if text == "over cap"
    )));

    assert_eq!(run(&mut session, "reset").await, AgentEndReason::Completed);
    assert_eq!(session.notifications().consecutive_wake_turns(), 0);
    session
        .notifications()
        .deliver(
            session.session_id(),
            SubagentNotificationKind::Completed,
            "child-after",
            None,
            "after reset",
        )
        .unwrap();
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    assert_eq!(session.take_wake_inputs().len(), 1);
}

#[tokio::test]
async fn advisory_wake_burst_reserves_slots_and_caps_wake_inputs() {
    let (_dir, ws) = workspace();
    let responses = (0..ADVISORY_WAKE_TURN_LIMIT)
        .map(|index| {
            vec![ModelEvent::Message(Message::assistant_text(format!(
                "wake {index}"
            )))]
        })
        .collect();
    let provider = Arc::new(ScriptedProvider::new(responses));
    let mut session = CodingSession::builder(&ws)
        .config(budget_config(false, 1000, vec![]))
        .provider(provider as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = wakes.clone();
    session.set_wake_notifier(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    let burst = ADVISORY_WAKE_TURN_LIMIT + 2;
    for index in 0..burst {
        session
            .notifications()
            .deliver(
                session.session_id(),
                SubagentNotificationKind::Completed,
                &format!("child-{index}"),
                None,
                &format!("burst {index}"),
            )
            .unwrap();
    }
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        ADVISORY_WAKE_TURN_LIMIT as usize
    );
    assert_eq!(
        session.notifications().consecutive_wake_turns(),
        ADVISORY_WAKE_TURN_LIMIT
    );
    let inputs = session.take_wake_inputs();
    assert_eq!(inputs.len(), ADVISORY_WAKE_TURN_LIMIT as usize);
    assert!(
        inputs
            .iter()
            .all(|input| input.entry_backed && input.reserved_slot)
    );
    assert_eq!(
        notification_entries(&session_entries(&session)).len(),
        burst as usize,
        "entries beyond the cap are still appended"
    );

    let mut noop = |_: &AgentEvent| {};
    for input in inputs {
        assert_eq!(
            session
                .run_wake_turn(input.input, CancellationToken::new(), &mut noop)
                .await
                .unwrap(),
            AgentEndReason::Completed
        );
    }
    assert_eq!(
        session.notifications().consecutive_wake_turns(),
        ADVISORY_WAKE_TURN_LIMIT,
        "reserved queued inputs must not double-count when their wake turn starts"
    );

    session
        .notifications()
        .deliver(
            session.session_id(),
            SubagentNotificationKind::Completed,
            "child-over-cap",
            None,
            "still capped",
        )
        .unwrap();
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        ADVISORY_WAKE_TURN_LIMIT as usize
    );
    assert!(session.take_wake_inputs().is_empty());
    assert_eq!(
        notification_entries(&session_entries(&session)).len(),
        burst as usize + 1,
        "entry beyond the cap is appended without queueing a wake input"
    );
}

#[tokio::test]
async fn advisory_wake_burst_steered_into_active_turn_releases_slots_and_later_wakes() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(RoutingProvider::new());
    provider.gate_next("test-model");
    provider.push_text("test-model", "first");
    provider.push_text("test-model", "second");
    let mut session = CodingSession::builder(&ws)
        .config(budget_config(false, 1000, vec![]))
        .provider(provider.clone() as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = wakes.clone();
    session.set_wake_notifier(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    let notifications = session.notifications().clone();
    let steer = session.steering_handle();
    let session_id = session.session_id().to_string();
    let driver_provider = provider.clone();
    let driver_wakes = wakes.clone();
    let burst = ADVISORY_WAKE_TURN_LIMIT + 2;

    let driver = async move {
        assert!(
            wait_until(TIMEOUT, || driver_provider.request_count("test-model") == 1).await,
            "active turn did not reach the provider"
        );
        for index in 0..burst {
            notifications
                .deliver(
                    &session_id,
                    SubagentNotificationKind::Completed,
                    &format!("child-{index}"),
                    None,
                    &format!("burst {index}"),
                )
                .unwrap();
        }
        assert_eq!(
            driver_wakes.load(Ordering::SeqCst),
            ADVISORY_WAKE_TURN_LIMIT as usize,
            "only reserved deliveries may invoke the waker"
        );
        assert_eq!(
            notifications.consecutive_wake_turns(),
            ADVISORY_WAKE_TURN_LIMIT
        );
        let inputs = notifications.take_wake_inputs();
        assert_eq!(inputs.len(), ADVISORY_WAKE_TURN_LIMIT as usize);
        for input in inputs {
            assert!(input.entry_backed && input.reserved_slot);
            steer.steer(input.input);
        }
        driver_provider.release_gate("test-model");
    };

    let mut on_event = |_: &AgentEvent| {};
    let (end, ()) = tokio::join!(
        session.run_turn("long prompt", CancellationToken::new(), &mut on_event),
        driver
    );
    assert_eq!(end.unwrap(), AgentEndReason::Completed);
    assert_eq!(
        session.notifications().consecutive_wake_turns(),
        0,
        "steered notifications must release their reserved wake slots"
    );
    assert!(session.take_wake_inputs().is_empty());
    let entries = session_entries(&session);
    let persisted_user: Vec<String> = entries
        .iter()
        .filter_map(|entry| match entry {
            EntryKind::Message { message } if message.role == loom_core::Role::User => Some(
                message
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        loom_core::ContentBlock::Text { text } => Some(text.clone()),
                        _ => None,
                    })
                    .collect::<String>(),
            ),
            _ => None,
        })
        .collect();
    assert_eq!(
        persisted_user,
        vec!["long prompt".to_string()],
        "entry-backed steered notifications must not persist synthetic user messages"
    );
    assert_eq!(notification_entries(&entries).len(), burst as usize);

    let wakes_before = wakes.load(Ordering::SeqCst);
    session
        .notifications()
        .deliver(
            session.session_id(),
            SubagentNotificationKind::Completed,
            "child-after",
            None,
            "after steer",
        )
        .unwrap();
    assert_eq!(
        wakes.load(Ordering::SeqCst),
        wakes_before + 1,
        "later notifications must wake once steered inputs released the cap"
    );
    assert_eq!(session.take_wake_inputs().len(), 1);
    assert_eq!(session.notifications().consecutive_wake_turns(), 1);

    provider.push_text("test-model", "normal");
    assert_eq!(
        run(&mut session, "normal prompt").await,
        AgentEndReason::Completed
    );
    assert_eq!(
        session.notifications().consecutive_wake_turns(),
        0,
        "normal user turns still reset wake state"
    );
}

#[tokio::test]
async fn enforced_budget_has_no_advisory_wake_cap() {
    let (_dir, ws) = workspace();
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::builder(&ws)
        .config(budget_config(true, 1000, vec![]))
        .provider(provider as Arc<dyn ModelProvider>)
        .build()
        .unwrap();
    let wakes = Arc::new(AtomicUsize::new(0));
    let wakes_cb = wakes.clone();
    session.set_wake_notifier(Arc::new(move || {
        wakes_cb.fetch_add(1, Ordering::SeqCst);
    }));
    for _ in 0..(ADVISORY_WAKE_TURN_LIMIT + 5) {
        session.notifications().note_wake_turn();
    }
    session
        .notifications()
        .deliver(
            session.session_id(),
            SubagentNotificationKind::Completed,
            "child",
            None,
            "still wakes",
        )
        .unwrap();
    assert_eq!(wakes.load(Ordering::SeqCst), 1);
    assert_eq!(session.take_wake_inputs().len(), 1);
}
