use crate::app_support::*;
use loom_app_client::AgentEndReason;
use loom_app_client::{ClientEvent, SessionEvent};
use loom_tui::{
    FocusState, NotificationCondition, NotificationContext, NotificationMode, NotificationSettings,
    OpenedSession, RpcOutcome, TermInput,
};

fn focus_lost(state: &mut loom_tui::AppState) {
    state.handle_term(TermInput::FocusLost);
    assert_eq!(state.focus, FocusState::Unfocused);
}

fn focus_gained(state: &mut loom_tui::AppState) {
    state.handle_term(TermInput::FocusGained);
    assert_eq!(state.focus, FocusState::Focused);
}

fn pending_event(interaction: loom_app_client::PendingInteraction) -> SessionEvent {
    SessionEvent::InteractionPending { interaction }
}

#[test]
fn focus_tracking_requires_lost_focus_for_default_condition() {
    let mut state = new_state();
    assert_eq!(state.focus, FocusState::Unknown);

    // Unknown focus suppresses the default unfocused condition.
    state.handle_session_event(&event(11, pending_event(approval("i1"))));
    assert!(state.take_notifications().is_empty());

    focus_gained(&mut state);
    state.handle_session_event(&event(12, pending_event(approval("i2"))));
    assert!(state.take_notifications().is_empty());

    // Focus lost flushes both interactions that arrived while focused, in
    // pending order, and later pending interactions also notify once.
    focus_lost(&mut state);
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 2);
    assert_eq!(notes[0].title, "demo");
    assert_eq!(notes[0].body, "approval needed for bash (/work)");

    state.handle_session_event(&event(13, pending_event(approval("i3"))));
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].title, "demo");
    assert_eq!(notes[0].body, "approval needed for bash (/work)");

    // The same interaction id repeated for another event stays deduplicated.
    state.handle_session_event(&event(14, pending_event(approval("i3"))));
    assert!(state.take_notifications().is_empty());
    state.handle_session_event(&event(15, pending_event(approval("i1"))));
    assert!(state.take_notifications().is_empty());
}

#[test]
fn interaction_pending_notifies_approval_and_ask_user() {
    let mut state = new_state();
    focus_lost(&mut state);

    state.handle_session_event(&event(11, pending_event(approval("approval-1"))));
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);
    assert!(notes[0].body.contains("approval needed for bash"));

    state.handle_session_event(&event(
        12,
        pending_event(user_input("question-1", "which file?")),
    ));
    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].body, "input needed: which file? (/work)");
}

#[test]
fn agent_end_notifies_completed_error_and_max_turns_but_not_cancel() {
    let mut state = new_state();
    focus_lost(&mut state);

    let mut seq = 11;
    let mut send = |state: &mut loom_tui::AppState, ev: SessionEvent| {
        let params = event(seq, ev);
        seq += 1;
        state.handle_session_event(&params);
    };

    for (reason, expected) in [
        (AgentEndReason::Completed, "agent completed (/work)"),
        (AgentEndReason::Error, "agent failed: error (/work)"),
        (AgentEndReason::MaxTurns, "agent failed: max turns (/work)"),
    ] {
        send(&mut state, SessionEvent::AgentStart);
        send(
            &mut state,
            SessionEvent::AgentEnd {
                reason: reason.clone(),
            },
        );
        let notes = state.take_notifications();
        assert_eq!(notes.len(), 1, "expected notification for {reason:?}");
        assert_eq!(notes[0].body, expected);

        // Repeating the same end event (after the cursor already accepted it
        // with a new sequence) stays deduplicated per run.
        send(
            &mut state,
            SessionEvent::AgentEnd {
                reason: reason.clone(),
            },
        );
        assert!(state.take_notifications().is_empty());
    }

    send(&mut state, SessionEvent::AgentStart);
    send(
        &mut state,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Cancelled,
        },
    );
    assert!(state.take_notifications().is_empty());
}

#[test]
fn ordinary_events_and_disconnect_do_not_notify() {
    let mut state = new_state();
    focus_lost(&mut state);

    state.handle_session_event(&event(11, SessionEvent::AgentStart));
    state.handle_session_event(&event(
        12,
        SessionEvent::TurnStart {
            turn_id: "t1".to_string(),
            index: 0,
        },
    ));
    state.handle_session_event(&event(
        13,
        SessionEvent::TurnEnd {
            turn_id: "t1".to_string(),
            index: 0,
            usage: None,
            stop_reason: None,
            reason: None,
            context: None,
        },
    ));
    state.handle_session_event(&event(
        14,
        SessionEvent::RetryStart {
            attempt: 1,
            delay_ms: 10,
            reason: error_message("retry"),
            status_code: None,
            provider_code: None,
        },
    ));
    state.handle_session_event(&event(
        15,
        SessionEvent::RetryEnd {
            attempt: 1,
            outcome: loom_app_client::RetryOutcome::Succeeded,
        },
    ));
    state.handle_session_event(&event(
        16,
        SessionEvent::Error {
            error: error_message("boom"),
            turn_id: None,
        },
    ));
    state.handle_client_event(ClientEvent::Disconnected(None));
    assert!(state.take_notifications().is_empty());
}

#[test]
fn always_condition_notifies_with_unknown_or_focused_state() {
    let mut state = new_state();
    state.set_notification_settings(
        NotificationSettings::default().with_condition(NotificationCondition::Always),
    );

    state.handle_session_event(&event(11, pending_event(approval("always-unknown"))));
    assert_eq!(state.take_notifications().len(), 1);

    focus_gained(&mut state);
    state.handle_session_event(&event(12, pending_event(approval("always-focused"))));
    assert_eq!(state.take_notifications().len(), 1);
}

#[test]
fn mode_off_suppresses_interactions_agent_end_and_extension_waits() {
    let mut state = new_state();
    focus_lost(&mut state);
    state.set_notification_settings(
        NotificationSettings::default()
            .with_mode(NotificationMode::Off)
            .with_condition(NotificationCondition::Always),
    );

    state.handle_session_event(&event(11, pending_event(approval("off-1"))));
    state.handle_session_event(&event(12, SessionEvent::AgentStart));
    state.handle_session_event(&event(
        13,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ));
    assert!(
        state
            .notify_extension_ui_wait("off-ext", "choose")
            .is_none()
    );
    assert!(state.take_notifications().is_empty());
}

#[test]
fn extension_ui_wait_hook_dedupes_and_queues() {
    let mut state = new_state();
    focus_lost(&mut state);

    let note = state
        .notify_extension_ui_wait("ext-1", "choose target")
        .expect("extension notification");
    assert_eq!(note.title, "demo");
    assert_eq!(note.body, "waiting for input: choose target (/work)");
    assert!(
        state
            .notify_extension_ui_wait("ext-1", "choose target")
            .is_none()
    );
    assert_eq!(state.take_notifications().len(), 1);
    assert!(state.notify_extension_ui_wait("ext-2", "second").is_some());
}

#[test]
fn background_context_reuses_policy_hook() {
    let mut state = new_state();
    // Unknown focus: the active tab suppresses, a background tab notifies.
    assert_eq!(state.focus, FocusState::Unknown);
    let background = NotificationContext::background(
        "/other/ws",
        Some("worker".to_string()),
        FocusState::Unknown,
    );
    let trigger = loom_tui::NotificationTrigger::ExtensionUiWait {
        id: "bg-1".to_string(),
        prompt: "confirm".to_string(),
    };
    let note = state
        .notify_with_context(&trigger, &background)
        .expect("background notification");
    assert_eq!(note.title, "worker");
    assert_eq!(note.body, "waiting for input: confirm (/other/ws)");
    // The active context still suppresses at unknown focus.
    let active = state.notification_context();
    assert!(state.notify_with_context(&trigger, &active).is_none());
    assert_eq!(state.take_notifications(), vec![note]);
}

#[test]
fn session_switch_clears_queue_and_dedupe_and_queues_pending() {
    let mut state = new_state();
    focus_lost(&mut state);
    state.handle_session_event(&event(11, pending_event(approval("i1"))));
    // Leave the queued notification undrained to verify the switch clears it.
    let mut snapshot = snapshot_with(Vec::new());
    snapshot.session_id = "session-2".to_string();
    snapshot.info.name = Some("switched".to_string());
    snapshot.pending_interactions = vec![approval("i1")];
    state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
        session_id: "session-2".to_string(),
        snapshot: Box::new(snapshot),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: test_capabilities(),
        read_only: false,
    })));

    let notes = state.take_notifications();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].title, "switched");
    assert!(notes[0].body.contains("approval needed for bash"));

    // Opening a fresh session without pending interactions queues nothing and
    // the previous pending dedupe entry was cleared.
    let mut fresh = snapshot_with(Vec::new());
    fresh.session_id = "session-3".to_string();
    state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
        session_id: "session-3".to_string(),
        snapshot: Box::new(fresh),
        commands: Vec::new(),
        command_diagnostics: Vec::new(),
        models: Vec::new(),
        capabilities: test_capabilities(),
        read_only: false,
    })));
    assert!(state.take_notifications().is_empty());
    // The old interaction id can notify again on the new session.
    let mut params = event(
        11,
        SessionEvent::InteractionPending {
            interaction: approval("i1"),
        },
    );
    params.session_id = "session-3".to_string();
    state.handle_session_event(&params);
    assert_eq!(state.take_notifications().len(), 1);
}
