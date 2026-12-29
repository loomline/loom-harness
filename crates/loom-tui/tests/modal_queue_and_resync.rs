mod app_support;

use app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{
    ActiveBackgroundWork, ApprovalReason, CommitSeq, GrantScope, InteractionResolution,
    PendingInteraction, SessionEvent, SessionLoadResult,
};
use loom_tui::{AppState, Effect, Modal, RpcOutcome, Theme, render_frame};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

fn correlated_approval(id: &str, tool: &str) -> PendingInteraction {
    PendingInteraction::tool_approval(
        id,
        format!("call-{id}"),
        tool,
        serde_json::json!({"cmd": "rm -rf /tmp/test"}),
        Some("fallback reason".to_string()),
    )
    .with_session_id(SESSION)
    .with_execution_correlation(Some(format!("inv-{id}")), Some(format!("op-{id}")), Some(2))
    .with_argument_digest(format!("sha256:digest-{id}"))
    .with_reason(ApprovalReason::DangerousCommand {
        detail: "recursive delete".to_string(),
    })
    .with_suggestions(vec!["command: rm -rf /tmp/test".to_string()])
    .with_scope_options(vec![
        GrantScope::Once,
        GrantScope::Session {
            key: "rm:/tmp/test".to_string(),
        },
        GrantScope::Persistent {
            rule: "rm -rf /tmp/test".to_string(),
            destination: "user".to_string(),
        },
    ])
    .with_remaining_timeout_ms(12_000)
}

fn scene_text(state: &mut AppState) -> String {
    let width = state.viewport_width.max(90) as u16;
    let height = state.viewport_height.max(30) as u16;
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, &Theme::dark()))
        .expect("draw frame");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            let mut line = String::new();
            for x in 0..width {
                line.push_str(buffer[(x, y)].symbol());
            }
            line.trim_end_matches(' ').to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn fifo_modal_queue_deduplicates_shows_count_and_advances() {
    let mut state = new_state();

    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: correlated_approval("i-1", "shell"),
        },
    ));
    state.handle_session_event(&event(
        12,
        SessionEvent::InteractionPending {
            interaction: correlated_approval("i-2", "write"),
        },
    ));
    // Duplicate id must not enqueue a second copy.
    state.handle_session_event(&event(
        13,
        SessionEvent::InteractionPending {
            interaction: correlated_approval("i-2", "write"),
        },
    ));
    state.handle_session_event(&event(
        14,
        SessionEvent::InteractionPending {
            interaction: correlated_approval("i-3", "edit"),
        },
    ));

    assert_eq!(state.modals.len(), 1);
    assert!(state.modals.has_interaction("i-1"));
    assert_eq!(state.interaction_queue.len(), 2);
    assert_eq!(state.interaction_queue_position("i-1"), Some((1, 3)));
    assert_eq!(state.interaction_queue_position("i-2"), Some((2, 3)));
    assert_eq!(state.interaction_queue_position("i-3"), Some((3, 3)));

    let rendered = scene_text(&mut state);
    assert!(
        rendered.contains("(1/3)"),
        "expected queue count (1/3) in modal title:\n{rendered}"
    );

    // Server-side resolution of active modal removes it and pops i-2.
    state.handle_session_event(&event(
        15,
        SessionEvent::InteractionResolved {
            interaction_id: "i-1".to_string(),
            resolution: InteractionResolution::approved(),
        },
    ));
    assert_eq!(state.modals.len(), 1);
    assert!(state.modals.has_interaction("i-2"));
    assert_eq!(state.interaction_queue.len(), 1);
    assert_eq!(state.interaction_queue_position("i-2"), Some((1, 2)));

    let rendered = scene_text(&mut state);
    assert!(
        rendered.contains("(1/2)"),
        "expected queue count (1/2) after advance:\n{rendered}"
    );

    // Local approval closes i-2, emits full correlation, and immediately pops i-3.
    let effects = press(&mut state, ch('y'));
    assert_eq!(
        effects,
        vec![Effect::ResolveInteraction {
            interaction_id: "i-2".to_string(),
            session_id: Some(SESSION.to_string()),
            invocation_id: Some("inv-i-2".to_string()),
            operation_id: Some("op-i-2".to_string()),
            attempt: Some(2),
            argument_digest: Some("sha256:digest-i-2".to_string()),
            resolution: InteractionResolution::approved_with_scope(GrantScope::Once),
        }]
    );
    assert_eq!(state.modals.len(), 1);
    assert!(state.modals.has_interaction("i-3"));
    assert!(state.interaction_queue.is_empty());
}

#[test]
fn gap_and_epoch_resync_preserve_local_ui_and_reconcile_queue() {
    let initial_messages: Vec<_> = (0..30)
        .map(|i| entry(&format!("m-{i}"), assistant_message(&format!("line {i}"))))
        .collect();
    let mut state = state_with(&snapshot_with(initial_messages));
    state.set_viewport(80, 12);
    let _ = scene_text(&mut state);

    // User scrolls up away from tail, types a draft, and starts a search.
    state.transcript.scroll_up(5);
    assert!(!state.transcript.is_following());
    let saved_offset = state.transcript.viewport_offset();
    assert!(saved_offset > 0);
    state.composer.set_text("unfinished draft");
    let saved_cursor = state.composer.cursor();
    press(&mut state, ctrl('f'));
    type_text(&mut state, "line 2");
    assert!(state.search.is_active());

    // Two pending interactions arrive: i-keep stays active while i-gone resolves server-side.
    let keep = correlated_approval("i-keep", "shell");
    let gone = correlated_approval("i-gone", "write");
    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: keep.clone(),
        },
    ));
    state.handle_session_event(&event(
        12,
        SessionEvent::InteractionPending { interaction: gone },
    ));

    // User opens deny-with-feedback mode on the active modal before the gap hits.
    press(&mut state, ch('f'));
    type_text(&mut state, "wait a sec");

    // Sequence gap triggers resync reload request.
    let gap_effects = state.handle_session_event(&event(15, SessionEvent::AgentStart));
    assert_eq!(gap_effects, vec![Effect::ResyncTranscript]);

    // Server returns an authoritative snapshot in a new log epoch with updated
    // commit_seq, branch_id, head, active_work, and reconciled pending interactions.
    let mut resync = snapshot_with(
        (0..32)
            .map(|i| entry(&format!("m-{i}"), assistant_message(&format!("line {i}"))))
            .collect(),
    );
    resync.log_epoch = 2;
    resync.seq = 20;
    resync.commit_seq = CommitSeq::new(42);
    resync.writer_epoch = 3;
    resync.branch_id = Some("branch-main".to_string());
    resync.head = Some("m-31".to_string());
    resync.active_work = Some(ActiveBackgroundWork {
        background_tasks: 2,
        subagents: 1,
    });
    resync.pending_interactions = vec![keep, correlated_approval("i-new", "edit")];

    let effects = state.apply_rpc(RpcOutcome::Resynced {
        session_id: SESSION.to_string(),
        result: Ok(SessionLoadResult { snapshot: resync }),
    });
    assert_eq!(effects, vec![Effect::RefreshCommands, Effect::LoadModels]);

    // Local UI state is preserved across resync.
    assert_eq!(state.composer.expanded_text(), "unfinished draft");
    assert_eq!(state.composer.cursor(), saved_cursor);
    assert!(!state.transcript.is_following());
    assert_eq!(state.transcript.viewport_offset(), saved_offset);
    assert!(state.search.is_active());
    assert_eq!(state.search.query(), "line 2");

    // Active modal stayed open with its feedback draft preserved; i-gone dropped; i-new queued.
    assert_eq!(state.modals.len(), 1);
    assert!(state.modals.has_interaction("i-keep"));
    assert_eq!(state.interaction_queue.len(), 1);
    assert_eq!(state.interaction_queue[0].id, "i-new");
    match state.modals.top() {
        Some(Modal::Approval {
            feedback: Some(composer),
            ..
        }) => {
            assert_eq!(composer.expanded_text(), "wait a sec");
        }
        other => panic!("expected approval modal with feedback draft, got {other:?}"),
    }

    // Authoritative snapshot metadata adopted.
    let cursor = state.cursor().expect("cursor");
    assert_eq!(cursor.log_epoch, 2);
    assert_eq!(cursor.seq, 20);
    assert_eq!(cursor.commit_seq, CommitSeq::new(42));
    assert_eq!(cursor.writer_epoch, 3);
    assert_eq!(cursor.branch_id.as_deref(), Some("branch-main"));
    assert_eq!(cursor.head.as_deref(), Some("m-31"));
    assert_eq!(
        state.active_work,
        Some(ActiveBackgroundWork {
            background_tasks: 2,
            subagents: 1,
        })
    );
}

#[test]
fn approval_modal_shows_reason_suggestions_scope_timeout_and_submits_feedback() {
    let mut state = new_state();
    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: correlated_approval("i-fb", "shell"),
        },
    ));

    let rendered = scene_text(&mut state);
    assert!(
        rendered.contains("dangerous command: recursive delete"),
        "{rendered}"
    );
    assert!(rendered.contains("timeout: 12s"), "{rendered}");
    assert!(rendered.contains("command: rm -rf /tmp/test"), "{rendered}");
    assert!(rendered.contains("Once"), "{rendered}");
    assert!(rendered.contains("Session (rm:/tmp/test)"), "{rendered}");
    assert!(
        rendered.contains("Always (user): rm -rf /tmp/test"),
        "{rendered}"
    );
    assert!(rendered.contains("[ Once ]"), "{rendered}");
    assert!(rendered.contains("[ Deny ]"), "{rendered}");

    // Enter deny-with-feedback mode, type reason, verify editor renders, submit.
    press(&mut state, ch('f'));
    type_text(&mut state, "use trash instead");
    let feedback_view = scene_text(&mut state);
    assert!(feedback_view.contains("deny feedback:"), "{feedback_view}");
    assert!(
        feedback_view.contains("use trash instead"),
        "{feedback_view}"
    );

    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::ResolveInteraction {
            interaction_id: "i-fb".to_string(),
            session_id: Some(SESSION.to_string()),
            invocation_id: Some("inv-i-fb".to_string()),
            operation_id: Some("op-i-fb".to_string()),
            attempt: Some(2),
            argument_digest: Some("sha256:digest-i-fb".to_string()),
            resolution: InteractionResolution::Denied {
                reason: Some("use trash instead".to_string()),
            },
        }]
    );
    assert!(state.modals.is_empty());
}

#[test]
fn active_background_work_renders_in_footer() {
    let mut snap = snapshot();
    snap.active_work = Some(ActiveBackgroundWork {
        background_tasks: 2,
        subagents: 1,
    });
    let mut state = state_with(&snap);
    let rendered = scene_text(&mut state);
    assert!(rendered.contains("2 tasks · 1 agent"), "{rendered}");

    // Zero counts omit the indicator cleanly.
    snap.active_work = Some(ActiveBackgroundWork {
        background_tasks: 0,
        subagents: 0,
    });
    let mut idle_state = state_with(&snap);
    let idle_rendered = scene_text(&mut idle_state);
    assert!(!idle_rendered.contains("task"), "{idle_rendered}");
    assert!(!idle_rendered.contains("agent"), "{idle_rendered}");
}

#[test]
fn failed_child_approval_requeued_behind_parent_modal_reappears_when_parent_closes() {
    let mut state = new_state();
    let parent = correlated_approval("parent-1", "shell");
    let child = PendingInteraction::tool_approval(
        "child-1",
        "call-child-1",
        "write",
        serde_json::json!({"path": "out.txt"}),
        Some("child write".to_string()),
    )
    .with_session_id("child-sess")
    .with_parent_session_id(SESSION);

    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: parent.clone(),
        },
    ));
    assert!(
        state.handle_child_session_event(&loom_app_client::SessionEventParams {
            session_id: "child-sess".to_string(),
            log_epoch: 1,
            seq: 1,
            event_id: "ev-child-1".to_string(),
            timestamp: 1_000,
            execution: None,
            frame: None,
            event: SessionEvent::InteractionPending { interaction: child },
        })
    );
    assert!(state.modals.has_interaction("parent-1"));
    assert_eq!(state.child_pending_approval_count(), 1);

    // Failed resolve for the child approval must queue behind the active parent modal.
    state.apply_rpc(RpcOutcome::Resolved {
        session_id: state.session_id.clone(),
        interaction_id: "child-1".to_string(),
        result: Err(rpc_error()),
    });
    assert!(state.modals.has_interaction("parent-1"));
    assert_eq!(state.interaction_queue.len(), 1);
    assert_eq!(state.interaction_queue[0].id, "child-1");

    // Closing the parent modal advances the queue and shows the child approval.
    let _ = press(&mut state, ch('y'));
    assert!(
        state.modals.has_interaction("child-1"),
        "requeued child approval must reopen when parent modal closes"
    );
}
