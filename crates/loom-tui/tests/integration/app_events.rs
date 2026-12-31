use crate::app_support::*;
use loom_app_client::{AgentEndReason, CompactionOutcome, CompactionTrigger, RetryOutcome, Role};
use loom_app_client::{
    ClientEvent, ContextUsage, InteractionResolution, MessageDelta, RpcError, SessionEvent,
    SessionInfo,
};
use loom_tui::{Activity, Effect, Modal};

fn context(prompt: u64, window: u64) -> ContextUsage {
    ContextUsage {
        prompt_tokens: prompt,
        context_window: window,
        ..Default::default()
    }
}

fn info_with_model(model: &str) -> SessionInfo {
    let mut info = SessionInfo::default();
    info.model = Some(model.to_string());
    info
}

#[test]
fn events_for_another_session_are_ignored() {
    let mut state = new_state();
    let effects = state.handle_session_event(&foreign_event(11, SessionEvent::AgentStart));
    assert!(effects.is_empty());
    assert!(!state.running);
    assert_eq!(state.activity, Activity::Idle);

    // Cursor was not advanced by the foreign event, so the real seq 11 applies.
    state.handle_session_event(&event(11, SessionEvent::AgentStart));
    assert!(state.running);
    assert_eq!(state.activity, Activity::Working);
}

#[test]
fn duplicate_and_old_sequences_are_ignored() {
    let mut state = new_state();
    let info = info_with_model("first");
    state.handle_session_event(&event(11, SessionEvent::StateChanged { info }));
    assert_eq!(state.info.model.as_deref(), Some("first"));

    let info = info_with_model("second");
    state.handle_session_event(&event(11, SessionEvent::StateChanged { info }));
    assert_eq!(state.info.model.as_deref(), Some("first"));

    let info = info_with_model("older");
    state.handle_session_event(&event(5, SessionEvent::StateChanged { info }));
    assert_eq!(state.info.model.as_deref(), Some("first"));
}

#[test]
fn gap_requires_snapshot_and_does_not_apply_or_advance_cursor() {
    let mut state = new_state();
    let before = state.info.model.clone();
    let info = info_with_model("after-gap");
    assert_eq!(
        state.handle_session_event(&event(15, SessionEvent::StateChanged { info })),
        vec![Effect::ResyncTranscript]
    );
    assert_eq!(state.info.model, before);

    // The outstanding resync already covers later gaps.
    let info = info_with_model("next");
    assert_eq!(
        state.handle_session_event(&event(16, SessionEvent::StateChanged { info })),
        Vec::new()
    );
    assert_eq!(state.info.model, before);

    // The contiguous event still applies because the cursor did not move.
    let info = info_with_model("contiguous");
    state.handle_session_event(&event(11, SessionEvent::StateChanged { info }));
    assert_eq!(state.info.model.as_deref(), Some("contiguous"));
}

#[test]
fn epoch_change_requires_snapshot() {
    let mut state = new_state();
    let mut params = event(
        11,
        SessionEvent::StateChanged {
            info: info_with_model("new-epoch"),
        },
    );
    params.log_epoch += 1;
    assert_eq!(
        state.handle_session_event(&params),
        vec![Effect::ResyncTranscript]
    );
}

#[test]
fn transient_tool_update_applies_without_advancing_cursor() {
    let mut state = new_state();
    state.handle_session_event(&event(11, SessionEvent::AgentStart));
    let mut update = event(
        11,
        SessionEvent::ToolUpdate {
            tool_call_id: "c1".to_string(),
            tool_name: "bash".to_string(),
            update: loom_app_client::ToolUpdate::StdoutDelta {
                delta: "out".to_string(),
            },
        },
    );
    update.seq = 11;
    assert!(state.handle_session_event(&update).is_empty());
    // Durable seq 12 is still contiguous after the transient event.
    let info = info_with_model("after-transient");
    state.handle_session_event(&event(12, SessionEvent::StateChanged { info }));
    assert_eq!(state.info.model.as_deref(), Some("after-transient"));
}

#[test]
fn streaming_events_update_transcript() {
    let mut state = new_state();
    let mut seq = 11;
    let mut next = |state: &mut loom_tui::AppState, ev: SessionEvent| {
        let params = event(seq, ev);
        seq += 1;
        state.handle_session_event(&params)
    };
    next(&mut state, SessionEvent::AgentStart);
    next(
        &mut state,
        SessionEvent::TurnStart {
            turn_id: "turn-1".to_string(),
            index: 0,
        },
    );
    next(
        &mut state,
        SessionEvent::MessageStart {
            message_id: "m1".to_string(),
            role: Role::Assistant,
            turn_id: "turn-1".to_string(),
        },
    );
    next(
        &mut state,
        SessionEvent::MessageDelta {
            message_id: "m1".to_string(),
            delta: MessageDelta::TextDelta {
                index: 0,
                delta: "Hel".to_string(),
            },
        },
    );
    next(
        &mut state,
        SessionEvent::MessageDelta {
            message_id: "m1".to_string(),
            delta: MessageDelta::TextDelta {
                index: 0,
                delta: "lo".to_string(),
            },
        },
    );
    next(
        &mut state,
        SessionEvent::MessageEnd {
            message_id: "m1".to_string(),
            message: assistant_message("Hello"),
            context: Some(context(250, 1000)),
        },
    );
    let text = render(&mut state);
    assert!(text.contains("Hello"), "{text}");
    assert_eq!(state.context, Some(context(250, 1000)));
    assert_eq!(state.info.context, Some(context(250, 1000)));
}

#[test]
fn agent_start_and_end_toggle_running_and_request_refresh() {
    let mut state = new_state();
    state.handle_session_event(&event(11, SessionEvent::AgentStart));
    assert!(state.running);
    assert_eq!(state.activity, Activity::Working);

    state.active_turn = Some(turn(0));
    let effects = state.handle_session_event(&event(
        12,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ));
    assert_eq!(effects, vec![Effect::RefreshSnapshot]);
    assert!(!state.running);
    assert_eq!(state.activity, Activity::Idle);
    assert!(state.active_turn.is_none());
}

#[test]
fn state_changed_replaces_info_and_context() {
    let mut state = new_state();
    let mut info = SessionInfo::default();
    info.name = Some("renamed".to_string());
    info.model = Some("claude-opus".to_string());
    info.permission_mode = Some("bypass".to_string());
    info.thinking_level = Some("high".to_string());
    info.context = Some(context(500, 2000));
    state.handle_session_event(&event(
        11,
        SessionEvent::StateChanged { info: info.clone() },
    ));
    assert_eq!(state.info, info);
    assert_eq!(state.context, Some(context(500, 2000)));
}

#[test]
fn turn_start_and_end_track_active_turn_and_context() {
    let mut state = new_state();
    state.handle_session_event(&event(11, SessionEvent::AgentStart));
    state.handle_session_event(&event(
        12,
        SessionEvent::TurnStart {
            turn_id: "turn-9".to_string(),
            index: 3,
        },
    ));
    let turn = state.active_turn.as_ref().unwrap();
    assert_eq!(turn.turn_id, "turn-9");
    assert_eq!(turn.index, 3);
    assert_eq!(state.activity, Activity::Working);

    state.handle_session_event(&event(
        13,
        SessionEvent::TurnEnd {
            turn_id: "turn-9".to_string(),
            index: 3,
            usage: None,
            stop_reason: None,
            reason: None,
            context: Some(context(600, 2000)),
        },
    ));
    assert!(state.active_turn.is_none());
    assert_eq!(state.context, Some(context(600, 2000)));
    assert_eq!(state.info.context, Some(context(600, 2000)));
    assert!(state.running);
}

#[test]
fn turn_end_without_context_keeps_previous_context() {
    let mut state = new_state();
    state.handle_session_event(&event(
        11,
        SessionEvent::TurnEnd {
            turn_id: "turn-1".to_string(),
            index: 0,
            usage: None,
            stop_reason: None,
            reason: None,
            context: None,
        },
    ));
    assert_eq!(state.context, Some(context(100, 1000)));
}

#[test]
fn turn_end_clears_retrying_activity_to_working() {
    let mut state = new_state();
    state.handle_session_event(&event(11, SessionEvent::AgentStart));
    state.handle_session_event(&event(
        12,
        SessionEvent::RetryStart {
            attempt: 1,
            delay_ms: 500,
            reason: error_message("rate limited"),
            status_code: None,
            provider_code: None,
        },
    ));
    assert!(matches!(
        state.activity,
        Activity::Retrying {
            attempt: 1,
            delay_ms: 500,
            status_code: None,
            ..
        }
    ));
    state.handle_session_event(&event(
        13,
        SessionEvent::TurnEnd {
            turn_id: "turn-1".to_string(),
            index: 0,
            usage: None,
            stop_reason: None,
            reason: None,
            context: None,
        },
    ));
    assert_eq!(state.activity, Activity::Working);
}

#[test]
fn compaction_activity_lifecycle() {
    let mut state = new_state();
    state.handle_session_event(&event(11, SessionEvent::AgentStart));
    state.handle_session_event(&event(
        12,
        SessionEvent::CompactionStart {
            trigger: CompactionTrigger::Manual,
        },
    ));
    assert_eq!(state.activity, Activity::Compacting);

    state.handle_session_event(&event(
        13,
        SessionEvent::CompactionEnd {
            trigger: CompactionTrigger::Manual,
            outcome: CompactionOutcome::Compacted,
            error: None,
            context: Some(context(50, 1000)),
            tokens_before: None,
            summary: None,
        },
    ));
    assert_eq!(state.context, Some(context(50, 1000)));
    assert_eq!(state.info.context, Some(context(50, 1000)));
    assert_eq!(state.activity, Activity::Working);

    state.handle_session_event(&event(
        14,
        SessionEvent::CompactionEnd {
            trigger: CompactionTrigger::Manual,
            outcome: CompactionOutcome::Failed,
            error: None,
            context: None,
            tokens_before: None,
            summary: None,
        },
    ));
    assert_eq!(state.context, Some(context(50, 1000)));
    assert_eq!(state.info.context, Some(context(50, 1000)));
}

#[test]
fn compaction_end_without_context_shows_pending_window_not_stale_usage() {
    let mut state = new_state();
    state.handle_session_event(&event(
        11,
        SessionEvent::MessageEnd {
            message_id: "m1".to_string(),
            message: assistant_message("hi"),
            context: Some(context(750, 1000)),
        },
    ));
    assert_eq!(state.context, Some(context(750, 1000)));

    state.handle_session_event(&event(
        12,
        SessionEvent::CompactionEnd {
            trigger: CompactionTrigger::Threshold {
                estimated_tokens: 750,
            },
            outcome: CompactionOutcome::Compacted,
            error: None,
            context: None,
            tokens_before: None,
            summary: None,
        },
    ));
    // Pre-compaction 750 tokens are no longer in context; prompt_tokens resets
    // to 0 (pending) while keeping context_window available until next usage.
    assert_eq!(state.context.as_ref().map(|c| c.prompt_tokens), Some(0));
    assert_eq!(state.context.as_ref().map(|c| c.context_window), Some(1000));
    assert_eq!(state.info.context, state.context);
}

#[test]
fn compaction_end_when_idle_returns_to_idle() {
    let mut state = new_state();
    state.handle_session_event(&event(
        11,
        SessionEvent::CompactionEnd {
            trigger: CompactionTrigger::Manual,
            outcome: CompactionOutcome::Skipped,
            error: None,
            context: None,
            tokens_before: None,
            summary: None,
        },
    ));
    assert_eq!(state.activity, Activity::Idle);
}

#[test]
fn retry_events_cycle_activity() {
    let mut state = new_state();
    state.handle_session_event(&event(11, SessionEvent::AgentStart));
    state.handle_session_event(&event(
        12,
        SessionEvent::RetryStart {
            attempt: 2,
            delay_ms: 1000,
            reason: error_message("overloaded"),
            status_code: Some(529),
            provider_code: None,
        },
    ));
    assert!(matches!(
        state.activity,
        Activity::Retrying {
            attempt: 2,
            delay_ms: 1000,
            status_code: Some(529),
            ..
        }
    ));
    state.handle_session_event(&event(
        13,
        SessionEvent::RetryEnd {
            attempt: 2,
            outcome: RetryOutcome::Succeeded,
        },
    ));
    assert_eq!(state.activity, Activity::Working);
}

#[test]
fn retry_end_without_running_is_idle() {
    let mut state = new_state();
    state.handle_session_event(&event(
        11,
        SessionEvent::RetryEnd {
            attempt: 1,
            outcome: RetryOutcome::Exhausted,
        },
    ));
    assert_eq!(state.activity, Activity::Idle);
}

#[test]
fn turn_start_does_not_override_compacting() {
    let mut state = new_state();
    state.handle_session_event(&event(11, SessionEvent::AgentStart));
    state.handle_session_event(&event(
        12,
        SessionEvent::CompactionStart {
            trigger: CompactionTrigger::Manual,
        },
    ));
    state.handle_session_event(&event(
        13,
        SessionEvent::TurnStart {
            turn_id: "turn-1".to_string(),
            index: 0,
        },
    ));
    assert_eq!(state.activity, Activity::Compacting);
}

#[test]
fn interaction_pending_and_resolved_update_pending_and_modals() {
    let mut state = new_state();
    let approval = approval("int-b");
    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: approval.clone(),
        },
    ));
    assert_eq!(state.pending.len(), 1);
    assert!(state.modals.has_interaction("int-b"));
    assert_eq!(state.modals.len(), 1);

    // Re-delivering an identical pending interaction does not duplicate modals.
    state.handle_session_event(&event(
        12,
        SessionEvent::InteractionPending {
            interaction: approval.clone(),
        },
    ));
    assert_eq!(state.modals.len(), 1);

    state.handle_session_event(&event(
        13,
        SessionEvent::InteractionResolved {
            interaction_id: "int-b".to_string(),
            resolution: InteractionResolution::approved(),
        },
    ));
    assert!(state.pending.is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn resolving_one_interaction_advances_queued_modal() {
    let mut state = new_state();
    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: approval("int-a"),
        },
    ));
    state.handle_session_event(&event(
        12,
        SessionEvent::InteractionPending {
            interaction: user_input("int-b", "which file?"),
        },
    ));
    assert_eq!(state.modals.len(), 1);
    assert!(state.modals.has_interaction("int-a"));
    assert_eq!(state.interaction_queue.len(), 1);
    assert_eq!(state.interaction_queue[0].id, "int-b");

    state.handle_session_event(&event(
        13,
        SessionEvent::InteractionResolved {
            interaction_id: "int-a".to_string(),
            resolution: InteractionResolution::approved(),
        },
    ));
    assert_eq!(state.pending.len(), 1);
    assert_eq!(state.modals.len(), 1);
    assert!(state.modals.has_interaction("int-b"));
    assert!(state.interaction_queue.is_empty());
}

#[test]
fn error_event_sets_status_hint() {
    let mut state = new_state();
    state.handle_session_event(&event(
        11,
        SessionEvent::Error {
            error: error_message("model failed"),
            turn_id: Some("turn-1".to_string()),
        },
    ));
    assert_eq!(state.persistent_alert.as_deref(), Some("model failed"));
}

#[test]
fn client_session_event_delegates() {
    let mut state = new_state();
    let params = event(11, SessionEvent::AgentStart);
    let effects = state.handle_client_event(ClientEvent::Session(params));
    assert!(effects.is_empty());
    assert!(state.running);
}

#[test]
fn client_notification_is_ignored() {
    let mut state = new_state();
    let effects = state.handle_client_event(ClientEvent::Notification {
        method: "custom/notice".to_string(),
        params: None,
    });
    assert!(effects.is_empty());
    assert!(state.status_hint.is_none());
    assert!(!render(&mut state).contains("custom/notice"));
}

#[test]
fn client_protocol_error_is_reported() {
    let mut state = new_state();
    state.handle_client_event(ClientEvent::ProtocolError(RpcError::new(
        -32602,
        "bad frame",
    )));
    let text = render(&mut state);
    assert!(text.contains("protocol error: bad frame"), "{text}");
    assert!(state.status_hint.is_none());
}

#[test]
fn client_disconnect_is_reported_with_and_without_detail() {
    let mut state = new_state();
    state.handle_client_event(ClientEvent::Disconnected(Some("eof".to_string())));
    assert!(render(&mut state).contains("disconnected: eof"));
    assert_eq!(state.persistent_alert.as_deref(), Some("disconnected: eof"));

    let mut state = new_state();
    state.handle_client_event(ClientEvent::Disconnected(None));
    assert!(render(&mut state).contains("disconnected"));
    assert_eq!(state.persistent_alert.as_deref(), Some("disconnected"));
}

#[test]
fn snapshot_pending_interactions_queue_in_fifo_order() {
    let mut snap = snapshot();
    snap.pending_interactions = vec![approval("int-z"), approval("int-a")];
    let state = state_with(&snap);
    assert_eq!(state.modals.len(), 1);
    assert!(state.modals.has_interaction("int-z"));
    assert_eq!(state.interaction_queue.len(), 1);
    assert_eq!(state.interaction_queue[0].id, "int-a");
    assert_eq!(state.interaction_queue_position("int-z"), Some((1, 2)));
    assert_eq!(state.interaction_queue_position("int-a"), Some((2, 2)));
    assert!(matches!(state.modals.top(), Some(Modal::Approval { .. })));
}

#[test]
fn refreshed_after_agent_end_keeps_event_cursor_for_late_durable_events() {
    use loom_app_client::SessionLoadResult;
    use loom_tui::RpcOutcome;

    let mut state = new_state();
    assert!(
        state
            .handle_session_event(&event(11, SessionEvent::AgentStart))
            .is_empty()
    );
    assert_eq!(
        state.handle_session_event(&event(
            12,
            SessionEvent::AgentEnd {
                reason: loom_app_client::AgentEndReason::Completed,
            },
        )),
        vec![Effect::RefreshSnapshot]
    );
    assert_eq!(state.cursor().unwrap().seq, 12);

    // Snapshot observed at seq 14 returns before the seq 13/14 event
    // notifications arrive; refresh keeps transcript/pending local state.
    let mut snap = snapshot();
    snap.seq = 14;
    snap.info.model = Some("refreshed-model".to_string());
    snap.messages = vec![entry("e13", assistant_message("late reply"))];
    snap.pending_interactions = vec![approval("int-late")];
    state.apply_rpc(RpcOutcome::Refreshed {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult { snapshot: snap }),
    });

    assert_eq!(state.info.model.as_deref(), Some("refreshed-model"));
    assert_eq!(
        state.cursor().unwrap().seq,
        12,
        "metadata-only refresh must not advance the event cursor"
    );
    assert_eq!(state.cursor().unwrap().subscribe().after_seq, Some(12));
    assert_eq!(state.cursor().unwrap().resume().after_seq, 12);

    // Late durable notifications arriving via another delivery path still apply.
    assert!(
        state
            .handle_session_event(&event(
                13,
                SessionEvent::MessageEnd {
                    message_id: "m-late".to_string(),
                    message: assistant_message("late reply"),
                    context: None,
                },
            ))
            .is_empty()
    );
    assert!(
        state
            .handle_session_event(&event(
                14,
                SessionEvent::InteractionPending {
                    interaction: approval("int-late"),
                },
            ))
            .is_empty()
    );

    assert_eq!(state.cursor().unwrap().seq, 14);
    assert!(render(&mut state).contains("late reply"));
    assert!(state.modals.has_interaction("int-late"));
    assert!(state.pending.get("int-late").is_some());
    assert_eq!(state.cursor().unwrap().subscribe().after_seq, Some(14));
}
