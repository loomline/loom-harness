use crate::app_support;
use crate::app_support::*;
use crate::transcript_support;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{ContentBlock, Message, ToolResult};
use loom_app_client::{
    SessionEvent, SessionEventParams, SessionHistoryResult, SessionStatus, SnapshotMessage,
};
use loom_tui::{
    AppState, CellKind, Effect, Modal, NoticeLevel, RenderOptions, RpcOutcome, SidePanelStatus,
    Theme, compose,
};
use ratatui::layout::Rect;
use serde_json::json;

fn alt_o() -> loom_tui::KeyStroke {
    loom_tui::KeyStroke::new(KeyCode::Char('o'), KeyModifiers::ALT)
}

fn delegate_state() -> AppState {
    let snap = snapshot_with(vec![
        entry("u1", user_message("delegate this")),
        entry(
            "a1",
            Message::assistant(vec![ContentBlock::tool_call(
                "d1",
                "delegating",
                json!({"goal": "inspect"}),
            )]),
        ),
        entry(
            "r1",
            Message::tool_results(vec![ContentBlock::tool_result(
                "d1",
                Some("delegating".to_string()),
                vec![ContentBlock::text("subagent session: child-1\nstatus ok")],
                false,
            )]),
        ),
    ]);
    state_with_subagent_renderers(&snap)
}

#[test]
fn subagent_panel_requires_registered_renderer_metadata() {
    let snap = snapshot_with(vec![
        entry(
            "a1",
            Message::assistant(vec![ContentBlock::tool_call(
                "d1",
                "delegating",
                json!({"goal": "inspect"}),
            )]),
        ),
        entry(
            "r1",
            Message::tool_results(vec![ContentBlock::tool_result(
                "d1",
                Some("delegating".to_string()),
                vec![ContentBlock::text("subagent session: child-1")],
                false,
            )]),
        ),
    ]);
    // Without a renderer exposing subagent metadata the tool output is not a
    // side-panel session, even when it contains a session-like line.
    let mut unregistered = state_with(&snap);
    let effects = press(&mut unregistered, alt_o());
    assert!(effects.is_empty());
    assert!(unregistered.side_panel.is_none());

    // A renderer registered for another name or namespace does not opt this
    // tool in either.
    let mut other_renderer = state_with(&snap);
    let mut registry = loom_tui::ToolRendererRegistry::new();
    registry.register(
        "unrelated",
        std::sync::Arc::new(app_support::TestSubagentRenderer),
    );
    other_renderer.set_tool_renderers(registry);
    let effects = press(&mut other_renderer, alt_o());
    assert!(effects.is_empty());
    assert!(other_renderer.side_panel.is_none());

    // Registering the renderer for the tool name exposes the session.
    let mut registered = state_with_subagent_renderers(&snap);
    let effects = press(&mut registered, alt_o());
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadSubagentHistory { session_id, .. }] if session_id == "child-1"
    ));
    assert!(registered.side_panel.is_some());
}

fn child_params(session_id: &str, seq: u64, event: SessionEvent) -> SessionEventParams {
    SessionEventParams {
        session_id: session_id.to_string(),
        log_epoch: 1,
        seq,
        event_id: format!("child-evt-{seq}"),
        timestamp: 1_700_000_000_000 + seq,
        execution: None,
        frame: None,
        event,
    }
}

fn history_result(session_id: &str, messages: Vec<Message>) -> SessionHistoryResult {
    history_result_with_cursor(session_id, messages, None)
}

fn history_result_with_cursor(
    session_id: &str,
    messages: Vec<Message>,
    child_event_cursor: Option<u64>,
) -> SessionHistoryResult {
    SessionHistoryResult {
        session_id: session_id.to_string(),
        leaf: None,
        messages: messages
            .into_iter()
            .map(|message| SnapshotMessage {
                entry_id: None,
                message,
            })
            .collect(),
        next_cursor: None,
        child_event_cursor,
    }
}

fn panel_text(state: &mut AppState) -> String {
    let panel = state.side_panel.as_mut().expect("panel open");
    let lines =
        panel
            .transcript
            .render_visible(120, 10_000, &Theme::dark(), RenderOptions::default());
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn ready_panel(state: &mut AppState, messages: Vec<Message>) {
    let effects = press(state, alt_o());
    let load_id = match effects.as_slice() {
        [
            Effect::LoadSubagentHistory {
                session_id,
                load_id,
            },
        ] if session_id == "child-1" => *load_id,
        other => panic!("expected LoadSubagentHistory, got {other:?}"),
    };
    let outcome = state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id,
        result: Ok(history_result("child-1", messages)),
    });
    assert!(outcome.is_empty());
    assert_eq!(
        state.side_panel.as_ref().expect("panel").status,
        SidePanelStatus::Ready
    );
}

#[test]
fn default_alt_o_toggles_panel_open_emits_load_and_closes_without_side_effects() {
    let mut state = delegate_state();
    let effects = press(&mut state, alt_o());
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadSubagentHistory { session_id, .. }] if session_id == "child-1"
    ));
    let panel = state.side_panel.as_ref().expect("panel open");
    assert_eq!(panel.session_id, "child-1");
    assert_eq!(panel.status, SidePanelStatus::Loading);
    assert!(panel.transcript.cells().is_empty());

    // Toggle while open closes without unsubscribe or cancel effects.
    let effects = press(&mut state, alt_o());
    assert!(effects.is_empty());
    assert!(state.side_panel.is_none());
}

#[test]
fn esc_closes_panel_before_cancelling_active_turn() {
    let mut snap = snapshot_with(vec![
        entry("u1", user_message("delegate this")),
        entry(
            "r1",
            Message::user("[subagent notification: completed]\nchild: child-1\ndone"),
        ),
    ]);
    snap.status = SessionStatus::Running;
    snap.active_turn = Some(turn(1));
    let mut state = state_with(&snap);
    let effects = press(&mut state, alt_o());
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadSubagentHistory { .. }]
    ));
    assert!(state.side_panel.is_some());

    let effects = press(&mut state, key(KeyCode::Esc));
    assert!(effects.is_empty());
    assert!(state.side_panel.is_none());
    assert!(state.running);
    assert_eq!(state.active_turn.as_ref().map(|turn| turn.index), Some(1));

    // A second Esc now cancels the active turn.
    let effects = press(&mut state, key(KeyCode::Esc));
    assert_eq!(effects, vec![Effect::Cancel]);
}

#[test]
fn toggle_without_child_reference_pushes_dim_notice_and_stays_closed() {
    let mut state = new_state();
    let effects = press(&mut state, alt_o());
    assert!(effects.is_empty());
    assert!(state.side_panel.is_none());
    match state.transcript.cells().last().expect("notice cell").kind() {
        CellKind::Notice { text, level } => {
            assert_eq!(text, "no related session in this transcript");
            assert_eq!(*level, NoticeLevel::Dim);
        }
        other => panic!("expected notice cell, got {other:?}"),
    }
    let lines =
        state
            .transcript
            .render_visible(100, 1000, &Theme::dark(), RenderOptions::default());
    let text = lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("no related session in this transcript"),
        "{text}"
    );
}

#[test]
fn subagent_history_outcome_populates_panel_and_reports_errors() {
    let mut state = delegate_state();
    ready_panel(
        &mut state,
        vec![
            user_message("child question"),
            assistant_message("child answer"),
        ],
    );
    let text = panel_text(&mut state);
    assert!(text.contains("› child question"), "{text}");
    assert!(text.contains("child answer"), "{text}");

    // A second outcome while Ready is ignored and does not replace content.
    state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: 1,
        result: Ok(history_result(
            "child-1",
            vec![assistant_message("replacement")],
        )),
    });
    assert!(panel_text(&mut state).contains("child answer"));
    assert!(!panel_text(&mut state).contains("replacement"));

    // Error outcome sets Error with the client error text.
    let mut error_state = delegate_state();
    let error_load_id = match press(&mut error_state, alt_o()).as_slice() {
        [Effect::LoadSubagentHistory { load_id, .. }] => *load_id,
        other => panic!("expected LoadSubagentHistory, got {other:?}"),
    };
    error_state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: error_load_id,
        result: Err(rpc_error()),
    });
    match &error_state.side_panel.as_ref().expect("panel").status {
        SidePanelStatus::Error(message) => assert!(message.contains("boom"), "{message}"),
        other => panic!("expected error status, got {other:?}"),
    }

    // Mismatched successful history marks an error instead of trusting it.
    let mut mismatch = delegate_state();
    let mismatch_load_id = match press(&mut mismatch, alt_o()).as_slice() {
        [Effect::LoadSubagentHistory { load_id, .. }] => *load_id,
        other => panic!("expected LoadSubagentHistory, got {other:?}"),
    };
    mismatch.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: mismatch_load_id,
        result: Ok(history_result("child-other", vec![assistant_message("x")])),
    });
    match &mismatch.side_panel.as_ref().expect("panel").status {
        SidePanelStatus::Error(message) => {
            assert!(message.contains("session mismatch"), "{message}");
        }
        other => panic!("expected error status, got {other:?}"),
    }

    // Outcome for a closed panel is dropped.
    let mut closed = delegate_state();
    closed.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: 1,
        result: Ok(history_result(
            "child-1",
            vec![assistant_message("ignored")],
        )),
    });
    assert!(closed.side_panel.is_none());
}

#[test]
fn side_panel_events_append_live_messages_and_tools_only_when_ready_and_matching() {
    let mut state = delegate_state();
    let parent_cells = state.transcript.cells().len();
    ready_panel(&mut state, vec![user_message("history")]);

    assert!(state.handle_side_panel_event(&child_params(
        "child-1",
        11,
        transcript_support::message_end("m1", assistant_message("live child reply")),
    )));
    assert!(state.handle_side_panel_event(&child_params(
        "child-1",
        12,
        transcript_support::tool_start("t1", "plain_tool", json!({"query": "echo hi"})),
    )));
    assert!(state.handle_side_panel_event(&child_params(
        "child-1",
        13,
        transcript_support::tool_end(
            "t1",
            "plain_tool",
            ToolResult::text("hi"),
            false,
            None,
            None,
            None,
        ),
    )));

    let text = panel_text(&mut state);
    assert!(text.contains("live child reply"), "{text}");
    assert!(
        text.contains("✓ plain_tool {\"query\":\"echo hi\"}"),
        "{text}"
    );
    assert!(text.contains("hi"), "{text}");
    assert_eq!(state.transcript.cells().len(), parent_cells);
    assert!(!state.transcript.has_unseen_output());

    // Wrong session id is rejected.
    assert!(!state.handle_side_panel_event(&child_params(
        "other-child",
        14,
        transcript_support::message_end("m2", assistant_message("wrong child")),
    )));
    assert!(!panel_text(&mut state).contains("wrong child"));

    // Loading panels buffer events until history arrives.
    let mut loading = delegate_state();
    press(&mut loading, alt_o());
    assert!(!loading.handle_side_panel_event(&child_params(
        "child-1",
        11,
        transcript_support::message_end("m1", assistant_message("too early")),
    )));
    assert!(
        loading
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .cells()
            .is_empty()
    );

    // Error panels ignore events.
    let mut failed = delegate_state();
    let failed_load_id = match press(&mut failed, alt_o()).as_slice() {
        [Effect::LoadSubagentHistory { load_id, .. }] => *load_id,
        other => panic!("expected LoadSubagentHistory, got {other:?}"),
    };
    failed.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: failed_load_id,
        result: Err(rpc_error()),
    });
    assert!(!failed.handle_side_panel_event(&child_params(
        "child-1",
        11,
        transcript_support::message_end("m1", assistant_message("after error")),
    )));
    assert!(
        failed
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .cells()
            .is_empty()
    );

    // Closed panels ignore events.
    let mut closed = new_state();
    assert!(!closed.handle_side_panel_event(&child_params(
        "child-1",
        11,
        transcript_support::message_end("m1", assistant_message("closed")),
    )));
}

#[test]
fn child_events_do_not_touch_parent_session_state_or_cursor() {
    let mut state = delegate_state();
    let parent_session = state.session_id.clone();
    let parent_cells = state.transcript.cells().len();
    let params = child_params("child-1", 999, SessionEvent::AgentStart);
    assert!(state.handle_session_event(&params).is_empty());
    assert!(!state.running);
    assert_eq!(state.session_id, parent_session);
    assert_eq!(state.transcript.cells().len(), parent_cells);
    assert!(!state.transcript.has_unseen_output());

    // Non-parent events are also ignored while the panel is ready.
    ready_panel(&mut state, vec![user_message("history")]);
    assert!(state.handle_session_event(&params).is_empty());
    assert!(!state.running);
    assert_eq!(state.session_id, parent_session);
    assert_eq!(state.transcript.cells().len(), parent_cells);
}

#[test]
fn scroll_actions_move_open_side_panel_and_resume_parent_after_close() {
    let parent_messages = (0..40)
        .map(|index| {
            entry(
                &format!("p{index}"),
                user_message(&format!("parent line {index}")),
            )
        })
        .collect::<Vec<_>>();
    let child_messages = (0..40)
        .map(|index| assistant_message(&format!("child line {index}")))
        .collect::<Vec<_>>();
    let mut snap = snapshot_with(parent_messages);
    snap.messages.push(entry(
        "a-delegate",
        Message::assistant(vec![ContentBlock::tool_call(
            "d1",
            "delegating",
            json!({"goal": "inspect"}),
        )]),
    ));
    snap.messages.push(entry(
        "r-delegate",
        Message::tool_results(vec![ContentBlock::tool_result(
            "d1",
            Some("delegating".to_string()),
            vec![ContentBlock::text("subagent session: child-1")],
            false,
        )]),
    ));
    let mut state = state_with_subagent_renderers(&snap);
    state.handle_term(loom_tui::TermInput::Resize {
        width: 100,
        height: 10,
    });
    ready_panel(&mut state, child_messages);
    // Compose once so both transcripts know their document height.
    let _ = compose(&mut state, Rect::new(0, 0, 100, 10), &Theme::dark());
    assert!(state.transcript.is_following());
    let parent_offset = state.transcript.viewport_offset();
    assert!(parent_offset > 0);
    assert!(
        state
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .is_following()
    );

    press(&mut state, key(KeyCode::PageUp));
    assert!(state.transcript.is_following());
    assert_eq!(state.transcript.viewport_offset(), parent_offset);
    let panel = state.side_panel.as_ref().expect("panel");
    assert!(!panel.transcript.is_following());
    assert!(panel.transcript.viewport_offset() > 0);

    // Home and End also target the panel while it is open.
    press(&mut state, key(KeyCode::Home));
    assert_eq!(
        state
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .viewport_offset(),
        0
    );
    press(&mut state, key(KeyCode::End));
    assert!(
        state
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .is_following()
    );
    assert_eq!(state.transcript.viewport_offset(), parent_offset);

    // Close with Esc and verify scrolling now moves the parent transcript.
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(state.side_panel.is_none());
    press(&mut state, key(KeyCode::PageUp));
    assert!(!state.transcript.is_following());
    assert!(state.transcript.viewport_offset() < parent_offset);
    press(&mut state, key(KeyCode::End));
    assert!(state.transcript.is_following());
}

#[test]
fn scroll_actions_follow_rendered_layout_below_panel_split_width() {
    let parent_messages = (0..40)
        .map(|index| {
            entry(
                &format!("p{index}"),
                user_message(&format!("parent line {index}")),
            )
        })
        .collect::<Vec<_>>();
    let child_messages = (0..40)
        .map(|index| assistant_message(&format!("child line {index}")))
        .collect::<Vec<_>>();
    let mut snap = snapshot_with(parent_messages);
    snap.messages.push(entry(
        "n-delegate",
        Message::user("[subagent notification: completed]\nchild: child-1\ndone"),
    ));
    let mut state = state_with(&snap);
    state.set_viewport(60, 10);
    ready_panel(&mut state, child_messages);
    let narrow = compose(&mut state, Rect::new(0, 0, 60, 10), &Theme::dark());
    assert!(narrow.side_panel.is_none());
    assert!(state.transcript.is_following());
    let parent_before = state.transcript.viewport_offset();
    assert!(parent_before > 0);
    let panel_before = state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .viewport_offset();

    press(&mut state, key(KeyCode::PageUp));
    assert!(!state.transcript.is_following());
    assert!(state.transcript.viewport_offset() < parent_before);
    let panel = state.side_panel.as_ref().expect("panel");
    assert!(panel.transcript.is_following());
    assert_eq!(panel.transcript.viewport_offset(), panel_before);

    press(&mut state, key(KeyCode::Home));
    assert_eq!(state.transcript.viewport_offset(), 0);
    assert!(
        state
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .is_following()
    );
    press(&mut state, key(KeyCode::End));
    assert!(state.transcript.is_following());

    state.set_viewport(100, 10);
    let wide = compose(&mut state, Rect::new(0, 0, 100, 10), &Theme::dark());
    assert!(wide.side_panel.is_some());
    let parent_offset = state.transcript.viewport_offset();
    let panel_wide_offset = state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .viewport_offset();
    assert!(panel_wide_offset > 0);
    press(&mut state, key(KeyCode::PageUp));
    assert!(state.transcript.is_following());
    assert_eq!(state.transcript.viewport_offset(), parent_offset);
    let panel = state.side_panel.as_ref().expect("panel");
    assert!(!panel.transcript.is_following());
    assert!(panel.transcript.viewport_offset() < panel_wide_offset);
}

#[test]
fn loading_panel_buffers_matching_events_and_applies_after_history_with_cursor_gate() {
    let mut state = delegate_state();
    press(&mut state, alt_o());
    assert_eq!(
        state.side_panel.as_ref().expect("panel").status,
        SidePanelStatus::Loading
    );

    // Wrong child sessions are never buffered.
    assert!(!state.handle_side_panel_event(&child_params(
        "child-other",
        20,
        transcript_support::message_end("m-wrong", assistant_message("wrong child")),
    )));
    // Matching events are buffered while loading, including a duplicate seq.
    assert!(!state.handle_side_panel_event(&child_params(
        "child-1",
        11,
        transcript_support::message_end("m-buf", assistant_message("buffered child")),
    )));
    assert!(!state.handle_side_panel_event(&child_params(
        "child-1",
        11,
        transcript_support::message_end("m-dup", assistant_message("buffered duplicate")),
    )));
    assert!(
        state
            .side_panel
            .as_ref()
            .expect("panel")
            .transcript
            .cells()
            .is_empty()
    );

    state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: 1,
        result: Ok(history_result(
            "child-1",
            vec![assistant_message("history first")],
        )),
    });
    let text = panel_text(&mut state);
    assert!(text.contains("history first"), "{text}");
    assert!(text.contains("buffered child"), "{text}");
    assert!(!text.contains("buffered duplicate"), "{text}");
    assert!(!text.contains("wrong child"), "{text}");
    let history_at = text.find("history first").expect("history text");
    let buffered_at = text.find("buffered child").expect("buffered text");
    assert!(
        history_at < buffered_at,
        "buffered events follow history: {text}"
    );

    // Events at or before the applied sequence are replayed and ignored.
    assert!(!state.handle_side_panel_event(&child_params(
        "child-1",
        11,
        transcript_support::message_end("m-replay", assistant_message("replayed eleven")),
    )));
    assert!(!state.handle_side_panel_event(&child_params(
        "child-1",
        10,
        transcript_support::message_end("m-old", assistant_message("replayed ten")),
    )));
    let text = panel_text(&mut state);
    assert!(!text.contains("replayed eleven"), "{text}");
    assert!(!text.contains("replayed ten"), "{text}");

    assert!(state.handle_side_panel_event(&child_params(
        "child-1",
        12,
        transcript_support::message_end("m-live", assistant_message("fresh child")),
    )));
    assert!(panel_text(&mut state).contains("fresh child"));
    assert!(!state.handle_side_panel_event(&child_params(
        "child-other",
        30,
        transcript_support::message_end("m-other", assistant_message("still wrong")),
    )));
    assert!(!panel_text(&mut state).contains("still wrong"));
}

#[test]
fn resumed_child_user_prompt_renders_as_user_cell_in_side_panel() {
    let mut state = delegate_state();
    press(&mut state, alt_o());
    assert!(!state.handle_side_panel_event(&child_params(
        "child-1",
        11,
        transcript_support::message_end("u-resume", Message::user("resumed child prompt")),
    )));
    state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: 1,
        result: Ok(history_result(
            "child-1",
            vec![assistant_message("history")],
        )),
    });
    let text = panel_text(&mut state);
    assert!(text.contains("› resumed child prompt"), "{text}");
    let cell = state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .cells()
        .last()
        .expect("user cell");
    match cell.kind() {
        CellKind::User { text, .. } => assert_eq!(text, "resumed child prompt"),
        other => panic!("expected user cell, got {other:?}"),
    }

    // A live user prompt on a ready panel also renders as a user cell.
    assert!(state.handle_side_panel_event(&child_params(
        "child-1",
        12,
        transcript_support::message_end("u-steer", Message::user("steered child prompt")),
    )));
    assert!(panel_text(&mut state).contains("› steered child prompt"));
    let cell = state
        .side_panel
        .as_ref()
        .expect("panel")
        .transcript
        .cells()
        .last()
        .expect("user cell");
    assert!(matches!(cell.kind(), CellKind::User { text, .. } if text == "steered child prompt"));
}

#[test]
fn history_cursor_filters_buffered_events_and_suppresses_replays() {
    let mut state = delegate_state();
    press(&mut state, alt_o());

    // Events arrive while history is loading; their sequence numbers sit at
    // or below the history cursor.
    for seq in [5, 6] {
        assert!(!state.handle_side_panel_event(&child_params(
            "child-1",
            seq,
            transcript_support::message_end(
                &format!("m-history-{seq}"),
                assistant_message(&format!("history reply {seq}")),
            ),
        )));
    }
    assert!(!state.handle_side_panel_event(&child_params(
        "child-1",
        9,
        transcript_support::message_end("m-fresh", assistant_message("fresh buffered reply")),
    )));

    let history = vec![
        assistant_message("history reply 5"),
        assistant_message("history reply 6"),
    ];
    state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: 1,
        result: Ok(history_result_with_cursor("child-1", history, Some(6))),
    });
    let text = panel_text(&mut state);
    assert_eq!(text.matches("history reply 5").count(), 1, "{text}");
    assert_eq!(text.matches("history reply 6").count(), 1, "{text}");
    assert_eq!(text.matches("fresh buffered reply").count(), 1, "{text}");

    // Replaying an event at or below the applied cursor is ignored.
    assert!(!state.handle_side_panel_event(&child_params(
        "child-1",
        9,
        transcript_support::message_end("m-fresh", assistant_message("fresh buffered reply")),
    )));
    assert!(!state.handle_side_panel_event(&child_params(
        "child-1",
        6,
        transcript_support::message_end("m-history-6", assistant_message("history reply 6")),
    )));
    let text = panel_text(&mut state);
    assert_eq!(text.matches("history reply 6").count(), 1, "{text}");
    assert_eq!(text.matches("fresh buffered reply").count(), 1, "{text}");

    // A newer event still applies.
    assert!(state.handle_side_panel_event(&child_params(
        "child-1",
        10,
        transcript_support::message_end("m-new", assistant_message("new live reply")),
    )));
    assert!(panel_text(&mut state).contains("new live reply"));
}

#[test]
fn history_cursor_above_buffered_events_discards_all_replays() {
    let mut state = delegate_state();
    press(&mut state, alt_o());
    assert!(!state.handle_side_panel_event(&child_params(
        "child-1",
        4,
        transcript_support::message_end("m-dup", assistant_message("persisted reply")),
    )));
    state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: 1,
        result: Ok(history_result_with_cursor(
            "child-1",
            vec![assistant_message("persisted reply")],
            Some(4),
        )),
    });
    let text = panel_text(&mut state);
    assert_eq!(text.matches("persisted reply").count(), 1, "{text}");
    // Replayed duplicate after ready is ignored as well.
    assert!(!state.handle_side_panel_event(&child_params(
        "child-1",
        4,
        transcript_support::message_end("m-dup", assistant_message("persisted reply")),
    )));
    assert_eq!(panel_text(&mut state).matches("persisted reply").count(), 1);
}

#[test]
fn help_modal_lists_subagent_side_panel_key() {
    let mut state = new_state();
    assert!(press(&mut state, key(KeyCode::F(1))).is_empty());
    match state.modals.top() {
        Some(Modal::Info { title, body, .. }) => {
            assert_eq!(title, "Help");
            assert!(body.contains("Alt+O"), "{body}");
            assert!(body.contains("Toggle side panel"), "{body}");
        }
        other => panic!("expected help modal, got {other:?}"),
    }
}

#[test]
fn side_panel_target_uses_generic_session_metadata() {
    let mut snap = snapshot_with(vec![entry("u1", user_message("parent prompt"))]);
    snap.info.metadata.insert(
        "side_panel".to_string(),
        json!({"session_id": "child-meta"}),
    );
    let mut state = state_with(&snap);
    let effects = press(&mut state, alt_o());
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadSubagentHistory { session_id, .. }] if session_id == "child-meta"
    ));
    assert_eq!(
        state
            .side_panel
            .as_ref()
            .map(|panel| panel.session_id.as_str()),
        Some("child-meta")
    );
}

#[test]
fn stale_child_history_from_previous_open_does_not_overwrite_reopened_panel() {
    let mut state = delegate_state();
    let first_load_id = match press(&mut state, alt_o()).as_slice() {
        [
            Effect::LoadSubagentHistory {
                session_id,
                load_id,
            },
        ] if session_id == "child-1" => *load_id,
        other => panic!("expected first LoadSubagentHistory, got {other:?}"),
    };
    // Close and reopen the same child session before the first load returns.
    assert!(press(&mut state, alt_o()).is_empty());
    let second_load_id = match press(&mut state, alt_o()).as_slice() {
        [
            Effect::LoadSubagentHistory {
                session_id,
                load_id,
            },
        ] if session_id == "child-1" => *load_id,
        other => panic!("expected second LoadSubagentHistory, got {other:?}"),
    };
    assert_ne!(first_load_id, second_load_id);

    // Late error from the first open is ignored.
    state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: first_load_id,
        result: Err(rpc_error()),
    });
    assert_eq!(
        state.side_panel.as_ref().expect("panel").status,
        SidePanelStatus::Loading
    );

    // The second open's history applies cleanly.
    state.apply_rpc(RpcOutcome::ChildSessionHistory {
        session_id: "child-1".to_string(),
        load_id: second_load_id,
        result: Ok(history_result(
            "child-1",
            vec![assistant_message("fresh reopen")],
        )),
    });
    assert_eq!(
        state.side_panel.as_ref().expect("panel").status,
        SidePanelStatus::Ready
    );
    assert!(panel_text(&mut state).contains("fresh reopen"));
}
