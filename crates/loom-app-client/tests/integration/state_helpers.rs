use loom_app_client::{
    CursorAdvance, InteractionResolution, PendingInteraction, PendingInteractions, SessionCursor,
    SessionEvent, SessionEventParams, SessionInfo, SessionStatus, SessionSubscribeResult, Snapshot,
    SnapshotMessage, ToolUpdate,
};

fn snapshot(
    session_id: &str,
    log_epoch: u64,
    seq: u64,
    pending_interactions: Vec<PendingInteraction>,
) -> Snapshot {
    Snapshot {
        session_id: session_id.to_string(),
        log_epoch,
        seq,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Idle,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: SessionInfo::default(),
        messages: Vec::<SnapshotMessage>::new(),
        history_cursor: None,
        pending_ui_prompt_count: pending_interactions.len(),
        pending_extension_ui: Vec::new(),
        pending_interactions,
        usage: None,
        extension_states: Vec::new(),
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    }
}

fn event(session_id: &str, seq: u64) -> SessionEventParams {
    event_with_epoch(session_id, 1, seq, SessionEvent::AgentStart)
}

fn event_with_epoch(
    session_id: &str,
    log_epoch: u64,
    seq: u64,
    event: SessionEvent,
) -> SessionEventParams {
    SessionEventParams {
        session_id: session_id.to_string(),
        log_epoch,
        seq,
        event_id: format!("e{seq}"),
        timestamp: seq,
        execution: None,
        frame: None,
        event,
    }
}

#[test]
fn cursor_from_snapshot_and_request_params() {
    let cursor = SessionCursor::from_snapshot(&snapshot("sess-1", 7, 42, Vec::new()));
    assert_eq!(cursor.session_id, "sess-1");
    assert_eq!(cursor.log_epoch, 7);
    assert_eq!(cursor.seq, 42);

    let resume = cursor.resume();
    assert_eq!(resume.session_id, "sess-1");
    assert_eq!(resume.log_epoch, 7);
    assert_eq!(resume.after_seq, 42);

    let subscribe = cursor.subscribe();
    assert_eq!(subscribe.session_id, "sess-1");
    assert_eq!(subscribe.log_epoch, Some(7));
    assert_eq!(subscribe.after_seq, Some(42));
}

#[test]
fn cursor_advances_only_contiguously() {
    let mut cursor = SessionCursor::from_snapshot(&snapshot("sess-1", 1, 0, Vec::new()));

    let first = event("sess-1", 1);
    assert_eq!(cursor.advance(&first), CursorAdvance::Advanced);
    assert_eq!(cursor.seq, 1);

    assert_eq!(cursor.advance(&first), CursorAdvance::Duplicate);
    let older = event("sess-1", 0);
    assert_eq!(cursor.advance(&older), CursorAdvance::Duplicate);
    assert_eq!(cursor.seq, 1);

    let gap = event("sess-1", 3);
    assert_eq!(
        cursor.advance(&gap),
        CursorAdvance::Gap {
            expected: 2,
            got: 3
        }
    );
    assert_eq!(cursor.seq, 1);

    let other_session = event("sess-2", 2);
    assert_eq!(cursor.advance(&other_session), CursorAdvance::Ignored);
    assert_eq!(cursor.seq, 1);

    let second = event("sess-1", 2);
    assert_eq!(cursor.advance(&second), CursorAdvance::Advanced);
    assert_eq!(cursor.seq, 2);
    assert_eq!(cursor.advance(&gap), CursorAdvance::Advanced);
    assert_eq!(cursor.seq, 3);
}

#[test]
fn pending_interactions_seed_from_snapshot() {
    let first = PendingInteraction::tool_approval(
        "interaction-a",
        "call-1",
        "write",
        serde_json::json!({"path": "a.txt"}),
        None,
    );
    let second = PendingInteraction::user_input("interaction-b", "proceed?");
    let pending = PendingInteractions::from_snapshot(&snapshot(
        "sess-1",
        1,
        3,
        vec![first.clone(), second.clone()],
    ));
    assert_eq!(pending.len(), 2);
    assert!(!pending.is_empty());
    assert_eq!(pending.get("interaction-a"), Some(&first));
    assert_eq!(pending.get("interaction-b"), Some(&second));
    let ids: Vec<&str> = pending.iter().map(|item| item.id.as_str()).collect();
    assert_eq!(ids, vec!["interaction-a", "interaction-b"]);
    assert!(pending.get("missing").is_none());
}

#[test]
fn pending_interactions_apply_events_and_report_changes() {
    let mut pending = PendingInteractions::default();
    assert!(pending.is_empty());

    let interaction = PendingInteraction::tool_approval(
        "interaction-1",
        "call-1",
        "write",
        serde_json::json!({}),
        Some("needs approval".to_string()),
    );
    let pending_event = SessionEvent::InteractionPending {
        interaction: interaction.clone(),
    };
    assert!(pending.apply(&pending_event));
    assert!(!pending.apply(&pending_event));
    assert_eq!(pending.len(), 1);
    assert_eq!(pending.get("interaction-1"), Some(&interaction));

    let unrelated = SessionEvent::StateChanged {
        info: SessionInfo::default(),
    };
    assert!(!pending.apply(&unrelated));

    let resolved_event = SessionEvent::InteractionResolved {
        interaction_id: "interaction-1".to_string(),
        resolution: InteractionResolution::approved(),
    };
    assert!(pending.apply(&resolved_event));
    assert!(!pending.apply(&resolved_event));
    assert!(pending.is_empty());
    assert!(pending.get("interaction-1").is_none());

    assert!(pending.apply(&pending_event));
    let removed = pending.remove("interaction-1");
    assert_eq!(removed.as_ref(), Some(&interaction));
    assert!(pending.is_empty());
    assert!(pending.remove("interaction-1").is_none());
}

#[test]
fn cursor_requires_snapshot_on_gap_and_epoch_change() {
    let mut cursor = SessionCursor::from_snapshot(&snapshot("sess-1", 4, 3, Vec::new()));
    let gap = event_with_epoch("sess-1", 4, 5, SessionEvent::AgentStart);
    assert_eq!(
        cursor.advance(&gap),
        CursorAdvance::Gap {
            expected: 4,
            got: 5
        }
    );
    assert!(cursor.advance(&gap).needs_snapshot());
    assert_eq!(cursor.seq, 3);

    let mut stale_epoch = event("sess-1", 4);
    stale_epoch.log_epoch = 3;
    let outcome = cursor.advance(&stale_epoch);
    assert_eq!(
        outcome,
        CursorAdvance::EpochChanged {
            expected: 4,
            got: 3
        }
    );
    assert!(outcome.needs_snapshot());
    assert_eq!(cursor.seq, 3);
    assert_eq!(cursor.log_epoch, 4);
}

#[test]
fn transient_events_apply_without_advancing_durable_cursor() {
    let mut cursor = SessionCursor::from_snapshot(&snapshot("sess-1", 1, 2, Vec::new()));
    let transient = event_with_epoch(
        "sess-1",
        1,
        2,
        SessionEvent::ToolUpdate {
            tool_call_id: "c1".to_string(),
            tool_name: "bash".to_string(),
            update: ToolUpdate::StdoutDelta {
                delta: "out".to_string(),
            },
        },
    );
    assert_eq!(cursor.advance(&transient), CursorAdvance::Transient);
    assert!(!CursorAdvance::Transient.needs_snapshot());
    assert_eq!(cursor.seq, 2);

    // A transient event carrying a higher seq in the same epoch passes through
    // without triggering a snapshot gap or advancing the durable cursor.
    let future_transient = event_with_epoch(
        "sess-1",
        1,
        4,
        SessionEvent::ToolUpdate {
            tool_call_id: "c1".to_string(),
            tool_name: "bash".to_string(),
            update: ToolUpdate::StdoutDelta {
                delta: "out".to_string(),
            },
        },
    );
    assert_eq!(cursor.advance(&future_transient), CursorAdvance::Transient);
    assert!(!CursorAdvance::Transient.needs_snapshot());
    assert_eq!(cursor.seq, 2);

    let next = event("sess-1", 3);
    assert_eq!(cursor.advance(&next), CursorAdvance::Advanced);
    assert_eq!(cursor.seq, 3);
}

#[test]
fn cursor_adopts_authoritative_snapshot_regardless_of_replayed() {
    let mut cursor = SessionCursor::from_snapshot(&snapshot("sess-1", 1, 3, Vec::new()));
    let result = SessionSubscribeResult {
        snapshot: snapshot("sess-1", 9, 20, Vec::new()),
        replayed: true,
    };
    cursor.adopt_subscribe_result(&result);
    assert_eq!(cursor.log_epoch, 9);
    assert_eq!(cursor.seq, 20);
    cursor.adopt_snapshot(&snapshot("sess-1", 10, 2, Vec::new()));
    assert_eq!((cursor.log_epoch, cursor.seq), (10, 2));
}

#[test]
fn cursor_ignores_older_snapshot_in_same_epoch() {
    let mut newer = snapshot("sess-1", 4, 12, Vec::new());
    newer.head = Some("e-12".to_string());
    let mut cursor = SessionCursor::from_snapshot(&newer);
    let mut older = snapshot("sess-1", 4, 7, Vec::new());
    older.head = Some("e-7".to_string());

    assert!(cursor.is_stale_snapshot(&older));
    assert!(!cursor.adopt_snapshot(&older));
    assert_eq!((cursor.log_epoch, cursor.seq), (4, 12));
    assert_eq!(cursor.head.as_deref(), Some("e-12"));

    // Equal sequence, another epoch, or another session stays authoritative.
    assert!(!cursor.is_stale_snapshot(&snapshot("sess-1", 4, 12, Vec::new())));
    assert!(cursor.adopt_snapshot(&snapshot("sess-1", 5, 1, Vec::new())));
    assert_eq!((cursor.log_epoch, cursor.seq), (5, 1));
    assert!(cursor.adopt_snapshot(&snapshot("sess-2", 5, 0, Vec::new())));
    assert_eq!(cursor.session_id, "sess-2");
}

#[test]
fn pending_interactions_filter_by_session_and_parent() {
    let mut pending = PendingInteractions::default();
    let root_int = PendingInteraction::user_input("i-root", "root?").with_session_id("parent-1");
    let child_a = PendingInteraction::user_input("i-a", "a?")
        .with_session_id("child-a")
        .with_parent_session_id("parent-1")
        .with_source_label("worker#1");
    let child_b = PendingInteraction::user_input("i-b", "b?")
        .with_session_id("child-b")
        .with_parent_session_id("parent-1")
        .with_source_label("worker#2");
    let other = PendingInteraction::user_input("i-other", "other?")
        .with_session_id("child-c")
        .with_parent_session_id("parent-2");

    for interaction in [root_int, child_a, child_b, other] {
        pending.apply(&SessionEvent::InteractionPending { interaction });
    }
    assert_eq!(pending.all().len(), 4);
    assert_eq!(pending.for_session("child-a").len(), 1);
    assert_eq!(pending.for_session("child-a")[0].id, "i-a");
    assert_eq!(pending.count_for_parent("parent-1"), 2);
    let parent_ids: Vec<&str> = pending
        .for_parent("parent-1")
        .into_iter()
        .map(|item| item.id.as_str())
        .collect();
    assert_eq!(parent_ids, vec!["i-a", "i-b"]);
    assert_eq!(pending.count_for_parent("parent-2"), 1);
    assert_eq!(pending.count_for_parent("missing"), 0);
}
