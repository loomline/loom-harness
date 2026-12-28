use std::borrow::Cow;
use std::sync::Arc;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    ContentBlock, Message, SessionEvent, SessionInfo, SessionStatus, Snapshot, SnapshotMessage,
    ToolResult, UiRenderDescriptor, UiRenderKind,
};
use loom_protocol::ToolUpdate;
use loom_tui::input::{KeyStroke, MouseAction, MouseButton, MouseInput, TermInput};
use loom_tui::tool::{
    Line, MAX_TOOL_LINE_BYTES, ToolGroupHint, ToolRenderer, ToolRendererRegistry, ToolStatus,
    ToolView, pretruncate_line, render_output_text, render_output_text_tail, string_arg,
};
use loom_tui::{
    Action, AppState, CellKind, RenderOptions, TerminalMode, Theme, Transcript,
    TranscriptItemRendererRegistry, compose, default_keymap,
};
use ratatui::layout::Rect;
use serde_json::{Value, json};

/// Custom secondary-host domain renderer unrelated to coding-agent tools.
struct LookupRenderer;

impl ToolRenderer for LookupRenderer {
    fn render_header(
        &self,
        name: &str,
        arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        loom_tui::GenericToolRenderer.render_header(name, arguments, theme, width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        render_output_text(view, expanded, 2, theme, width)
    }

    fn activity_group(&self, name: &str, arguments: &Value) -> Option<ToolGroupHint> {
        let summary = match name {
            "query_db" => {
                let table = string_arg(arguments, &["table"]).unwrap_or("?");
                format!("Query {table}")
            }
            "fetch_record" => {
                let id = string_arg(arguments, &["id"]).unwrap_or("?");
                format!("Fetch {id}")
            }
            _ => return None,
        };
        Some(ToolGroupHint {
            key: Cow::Borrowed("lookup"),
            active_label: Cow::Borrowed("Looking up"),
            done_label: Cow::Borrowed("Looked up"),
            item_summary: summary,
        })
    }
}

fn lookup_registry() -> ToolRendererRegistry {
    let renderer: Arc<dyn ToolRenderer> = Arc::new(LookupRenderer);
    let mut registry = ToolRendererRegistry::new();
    registry.register("query_db", Arc::clone(&renderer));
    registry.register("fetch_record", renderer);
    registry
}

fn empty_snapshot(messages: Vec<SnapshotMessage>) -> Snapshot {
    Snapshot {
        session_id: "s-lookup".to_string(),
        log_epoch: 1,
        seq: 1,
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
        messages,
        history_cursor: None,
        pending_interactions: Vec::new(),
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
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

fn lines_text(lines: &[Line<'_>]) -> String {
    lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn single_line_over_16kib_pretruncates_on_utf8_boundaries() {
    let short = "hello world";
    assert_eq!(pretruncate_line(short).as_ref(), short);

    // Multi-byte UTF-8 characters crossing the exact byte cut points.
    let huge = "é".repeat(MAX_TOOL_LINE_BYTES);
    let trimmed = pretruncate_line(&huge);
    assert!(trimmed.len() <= MAX_TOOL_LINE_BYTES);
    assert!(trimmed.contains(" … "));
    assert!(trimmed.starts_with('é'));
    assert!(trimmed.ends_with('é'));
}

#[test]
fn output_truncates_by_visual_lines_for_head_and_tail_modes() {
    let theme = Theme::dark();
    let args = json!({});
    // One logical line that wraps into 5 visual lines at width 10.
    let wrapped_line = "abcdefghij klmnopqrst uvwxyz1234 567890abcd efghijklmn";
    let view = ToolView {
        name: "custom",
        arguments: &args,
        status: ToolStatus::Done,
        output: Some(wrapped_line),
        is_error: false,
        duration_ms: None,
        truncated: false,
        structured_output: None,
        diff_layout: Default::default(),
    };

    let head = render_output_text(&view, false, 2, &theme, 10);
    let head_str = lines_text(&head);
    let head_joined = head_str.replace('\n', " ");
    assert!(head_str.contains("abcdefghij"), "{head_str}");
    assert!(head_str.contains("klmnopqrst"), "{head_str}");
    assert!(!head_str.contains("efghijklmn"), "{head_str}");
    assert!(
        head_joined.contains("… 3 more lines (click or Ctrl+O to expand)"),
        "{head_str}"
    );

    let tail = render_output_text_tail(&view, false, 2, &theme, 10);
    let tail_str = lines_text(&tail);
    let tail_joined = tail_str.replace('\n', " ");
    assert!(
        tail_joined.contains("… 3 earlier lines (click or Ctrl+O to expand)"),
        "{tail_str}"
    );
    assert!(tail_str.contains("567890abcd"), "{tail_str}");
    assert!(tail_str.contains("efghijklmn"), "{tail_str}");
    assert!(!tail_str.contains("abcdefghij"), "{tail_str}");
}

#[test]
fn custom_renderer_coalesces_consecutive_calls_absorbs_thinking_and_tracks_updates() {
    let theme = Theme::dark();
    let mut transcript = Transcript::new().with_tool_renderers(lookup_registry());

    // First call starts standalone.
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "c1".into(),
        tool_name: "query_db".into(),
        arguments: json!({"table": "users"}),
    });
    assert_eq!(transcript.cells().len(), 1);
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::Tool { .. }
    ));
    let first_id = transcript.cells()[0].id();

    // Finalized thinking-only assistant message between grouped calls is absorbed.
    transcript.apply_event(&SessionEvent::MessageEnd {
        message_id: "m-think".into(),
        message: Message::new(
            loom_app_client::Role::Assistant,
            vec![ContentBlock::Thinking {
                thinking: "need orders next".into(),
                signature: None,
            }],
        ),
        context: None,
    });
    assert_eq!(transcript.cells().len(), 2);

    // Second grouped call promotes the standalone tool into an ActivityGroup
    // preserving its CellId and absorbing the intervening thinking.
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "c2".into(),
        tool_name: "fetch_record".into(),
        arguments: json!({"id": "ord-1"}),
    });
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "c3".into(),
        tool_name: "fetch_record".into(),
        arguments: json!({"id": "ord-2"}),
    });
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "c4".into(),
        tool_name: "query_db".into(),
        arguments: json!({"table": "audit"}),
    });
    assert_eq!(transcript.cells().len(), 1);
    assert_eq!(transcript.cells()[0].id(), first_id);
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::ActivityGroup { .. }
    ));

    // Streaming ToolUpdate and ToolEnd still hit entries inside the group.
    assert!(transcript.apply_event(&SessionEvent::ToolUpdate {
        tool_call_id: "c2".into(),
        update: ToolUpdate::StdoutDelta {
            delta: "partial row".into(),
        },
        tool_name: "fetch_record".into(),
    }));
    transcript.apply_event(&SessionEvent::ToolEnd {
        tool_call_id: "c1".into(),
        tool_name: "query_db".into(),
        result: ToolResult::text("row-users"),
        is_error: false,
        error: None,
        duration_ms: Some(120),
        truncated: None,
    });
    transcript.apply_event(&SessionEvent::ToolEnd {
        tool_call_id: "c2".into(),
        tool_name: "fetch_record".into(),
        result: ToolResult::text("row-ord-1"),
        is_error: false,
        error: None,
        duration_ms: Some(80),
        truncated: None,
    });
    assert!(!transcript.cells()[0].is_finalized());

    // Running collapsed tree shows spinner, active_label, 3 items, and +1 more.
    let collapsed_running =
        lines_text(&transcript.render_visible(80, 24, &theme, RenderOptions::default()));
    assert!(
        collapsed_running.contains("Looking up"),
        "{collapsed_running}"
    );
    assert!(
        collapsed_running.contains("(4 calls"),
        "{collapsed_running}"
    );
    assert!(
        collapsed_running.contains("└ … +1 more (click or Ctrl+O to expand)"),
        "{collapsed_running}"
    );

    // Spinner advances running cell on tick change.
    transcript.set_spinner_tick(1);
    let ticked = lines_text(&transcript.render_visible(80, 24, &theme, RenderOptions::default()));
    assert!(ticked.contains('⠙'), "{ticked}");

    // Finish remaining calls.
    for (id, name, out) in [
        ("c3", "fetch_record", "row-ord-2"),
        ("c4", "query_db", "row-audit"),
    ] {
        transcript.apply_event(&SessionEvent::ToolEnd {
            tool_call_id: id.into(),
            tool_name: name.into(),
            result: ToolResult::text(out),
            is_error: false,
            error: None,
            duration_ms: Some(100),
            truncated: None,
        });
    }
    assert!(transcript.cells()[0].is_finalized());

    let collapsed_done =
        lines_text(&transcript.render_visible(80, 24, &theme, RenderOptions::default()));
    assert!(
        collapsed_done.contains("✓ Looked up (4 calls"),
        "{collapsed_done}"
    );

    // Expanding the group shows absorbed thinking and every tool output.
    transcript.set_cell_expanded(first_id, true);
    let expanded = lines_text(&transcript.render_visible(80, 40, &theme, RenderOptions::default()));
    assert!(expanded.contains("need orders next"), "{expanded}");
    assert!(expanded.contains("row-users"), "{expanded}");
    assert!(expanded.contains("row-ord-1"), "{expanded}");
    assert!(expanded.contains("row-ord-2"), "{expanded}");
    assert!(expanded.contains("row-audit"), "{expanded}");
}

#[test]
fn render_descriptor_group_key_coalesces_without_custom_rust_renderer() {
    let mut snap = empty_snapshot(Vec::new());
    snap.ui_render_descriptors = vec![UiRenderDescriptor {
        extension: "ext-db".into(),
        kind: UiRenderKind::Tool,
        custom_type: "rpc_lookup".into(),
        fallback_text: "lookup result".into(),
        title: Some("Lookup".into()),
        label: None,
        accent: None,
        structured_content: None,
        slots: None,
        group_key: Some("ext-lookup".into()),
        group_label: Some("External lookups".into()),
    }];
    let mut state = AppState::from_snapshot(&snap);
    state.handle_session_event(&loom_app_client::SessionEventParams {
        session_id: "s-lookup".into(),
        log_epoch: 1,
        seq: 2,
        event_id: "e2".into(),
        timestamp: 0,
        execution: None,
        frame: None,
        event: SessionEvent::ToolStart {
            tool_call_id: "r1".into(),
            tool_name: "rpc_lookup".into(),
            arguments: json!({"id": 1}),
        },
    });
    state.handle_session_event(&loom_app_client::SessionEventParams {
        session_id: "s-lookup".into(),
        log_epoch: 1,
        seq: 3,
        event_id: "e3".into(),
        timestamp: 0,
        execution: None,
        frame: None,
        event: SessionEvent::ToolStart {
            tool_call_id: "r2".into(),
            tool_name: "rpc_lookup".into(),
            arguments: json!({"id": 2}),
        },
    });
    assert_eq!(state.transcript.cells().len(), 1);
    let text = lines_text(
        &state
            .transcript
            .render_visible(80, 20, &Theme::dark(), state.options),
    );
    assert!(text.contains("External lookups"), "{text}");
    assert!(text.contains("(2 calls"), "{text}");
}

#[test]
fn per_block_disclosure_via_click_select_keys_alt_e_and_global_clear() {
    let theme = Theme::dark();
    let output = (0..8)
        .map(|i| format!("row {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let snap = empty_snapshot(vec![
        SnapshotMessage {
            entry_id: Some("a1".into()),
            message: Message::new(
                loom_app_client::Role::Assistant,
                vec![ContentBlock::ToolCall {
                    id: "t1".into(),
                    name: "query_db".into(),
                    arguments: json!({"table": "a"}),
                    arguments_error: None,
                }],
            ),
        },
        SnapshotMessage {
            entry_id: Some("r1".into()),
            message: Message::tool_results(vec![ContentBlock::ToolResult {
                tool_call_id: "t1".into(),
                tool_name: Some("query_db".into()),
                content: vec![ContentBlock::Text { text: output }],
                is_error: false,
                synthetic: false,
                failure: None,
            }]),
        },
        SnapshotMessage {
            entry_id: Some("c1".into()),
            message: Message::user("[compaction summary]\nsummary body"),
        },
    ]);
    let mut state = AppState::from_snapshot_with_renderers(
        &snap,
        lookup_registry(),
        TranscriptItemRendererRegistry::new(),
    );
    state.terminal_mode = TerminalMode::Fullscreen;
    let scene = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);

    let tool_cell_id = state.transcript.cells()[1].id();
    let summary_cell_id = state.transcript.cells()[2].id();

    // Find rendered row of the tool header.
    let tool_row_offset = scene
        .transcript
        .rows
        .iter()
        .position(|r| r.cell_id == Some(tool_cell_id) && r.line_index == Some(0))
        .expect("tool header row visible");
    let click_y = scene.transcript.area.y + tool_row_offset as u16;
    let click_x = scene.transcript.area.x + 2;

    // Plain left-click toggles tool cell open.
    state.handle_term(TermInput::Mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: click_x,
        row: click_y,
        modifiers: KeyModifiers::NONE,
    }));
    state.handle_term(TermInput::Mouse(MouseInput {
        action: MouseAction::Up(MouseButton::Left),
        column: click_x,
        row: click_y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(
        state.transcript.cell_expanded_override(tool_cell_id),
        Some(true)
    );

    // Drag across the header does NOT toggle it back.
    state.handle_term(TermInput::Mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: click_x,
        row: click_y,
        modifiers: KeyModifiers::NONE,
    }));
    state.handle_term(TermInput::Mouse(MouseInput {
        action: MouseAction::Drag(MouseButton::Left),
        column: click_x + 4,
        row: click_y,
        modifiers: KeyModifiers::NONE,
    }));
    state.handle_term(TermInput::Mouse(MouseInput {
        action: MouseAction::Up(MouseButton::Left),
        column: click_x + 4,
        row: click_y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(
        state.transcript.cell_expanded_override(tool_cell_id),
        Some(true)
    );

    // Global Ctrl+O clears per-cell tool override so global toggle wins.
    state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Char('o'),
        KeyModifiers::CONTROL,
    )));
    assert!(state.options.tools_expanded);
    assert_eq!(state.transcript.cell_expanded_override(tool_cell_id), None);

    // Alt+O still resolves to ToggleChildPanel; Alt+E binds ToggleFocusedCell.
    let keymap = default_keymap();
    assert_eq!(
        keymap.resolve(
            &[loom_tui::Context::Global],
            KeyStroke::new(KeyCode::Char('o'), KeyModifiers::ALT)
        ),
        Some(Action::ToggleChildPanel)
    );
    assert_eq!(
        keymap.resolve(
            &[loom_tui::Context::Global],
            KeyStroke::new(KeyCode::Char('e'), KeyModifiers::ALT)
        ),
        Some(Action::ToggleFocusedCell)
    );

    // Alt+E toggles the most recent collapsible cell (compaction summary defaults expanded).
    state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Char('e'),
        KeyModifiers::ALT,
    )));
    assert_eq!(
        state.transcript.cell_expanded_override(summary_cell_id),
        Some(false)
    );
    let collapsed_summary = lines_text(&state.transcript.render_visible(
        80,
        24,
        &theme,
        state.options,
    ));
    assert!(
        collapsed_summary.contains("── compaction summary ── (click or Alt+E to expand)"),
        "{collapsed_summary}"
    );

    // Space / Enter in select mode toggles the focused collapsible cell.
    let _ = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::F(2),
        KeyModifiers::NONE,
    )));
    state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::End,
        KeyModifiers::NONE,
    )));
    assert_eq!(
        state.select_mode.cursor().map(|p| p.cell_id),
        Some(summary_cell_id)
    );
    state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Char(' '),
        KeyModifiers::NONE,
    )));
    assert_eq!(
        state.transcript.cell_expanded_override(summary_cell_id),
        Some(true)
    );
    state.handle_term(TermInput::Key(KeyStroke::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    )));
    assert_eq!(
        state.transcript.cell_expanded_override(summary_cell_id),
        Some(false)
    );
}

#[test]
fn inline_commit_boundary_prevents_coalescing_or_popping_committed_cells() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = Transcript::new().with_tool_renderers(lookup_registry());

    // Finalized tool cell committed to inline scrollback.
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "c1".into(),
        tool_name: "query_db".into(),
        arguments: json!({"table": "users"}),
    });
    transcript.apply_event(&SessionEvent::ToolEnd {
        tool_call_id: "c1".into(),
        tool_name: "query_db".into(),
        result: ToolResult::text("rows-1"),
        is_error: false,
        error: None,
        duration_ms: Some(10),
        truncated: None,
    });
    let (_, next, content) = transcript.commit_finalized_lines(0, false, 80, &theme, options);
    assert_eq!(next, 1);
    assert!(content);
    let committed_id = transcript.cells()[0].id();

    // A subsequent matching tool call must NOT coalesce into the committed cell.
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "c2".into(),
        tool_name: "fetch_record".into(),
        arguments: json!({"id": "ord-1"}),
    });
    assert_eq!(transcript.cells().len(), 2);
    assert_eq!(transcript.cells()[0].id(), committed_id);
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::Tool { .. }
    ));
    assert!(matches!(
        transcript.cells()[1].kind(),
        CellKind::Tool { .. }
    ));

    // Commit the second tool cell and an intervening finalized thinking-only assistant cell.
    transcript.apply_event(&SessionEvent::ToolEnd {
        tool_call_id: "c2".into(),
        tool_name: "fetch_record".into(),
        result: ToolResult::text("rows-2"),
        is_error: false,
        error: None,
        duration_ms: Some(10),
        truncated: None,
    });
    transcript.apply_event(&SessionEvent::MessageEnd {
        message_id: "m-think".into(),
        message: Message::new(
            loom_app_client::Role::Assistant,
            vec![ContentBlock::Thinking {
                thinking: "already committed thought".into(),
                signature: None,
            }],
        ),
        context: None,
    });
    let (_, next2, _) = transcript.commit_finalized_lines(next, content, 80, &theme, options);
    assert_eq!(next2, 3);
    let committed_think_id = transcript.cells()[2].id();

    // A third matching tool call must NOT pop the committed thinking cell or
    // mutate the committed tool cell behind it.
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "c3".into(),
        tool_name: "query_db".into(),
        arguments: json!({"table": "audit"}),
    });
    assert_eq!(transcript.cells().len(), 4);
    assert_eq!(transcript.cells()[2].id(), committed_think_id);
    assert!(matches!(
        transcript.cells()[1].kind(),
        CellKind::Tool { .. }
    ));
    assert!(matches!(
        transcript.cells()[3].kind(),
        CellKind::Tool { .. }
    ));

    // Uncommitted matching calls after the boundary still coalesce normally.
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "c4".into(),
        tool_name: "fetch_record".into(),
        arguments: json!({"id": "ord-2"}),
    });
    assert_eq!(transcript.cells().len(), 4);
    assert!(matches!(
        transcript.cells()[3].kind(),
        CellKind::ActivityGroup { .. }
    ));

    // Replacing the snapshot resets the commit boundary back to 0.
    transcript.replace_snapshot(&empty_snapshot(Vec::new()));
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "n1".into(),
        tool_name: "query_db".into(),
        arguments: json!({"table": "fresh"}),
    });
    transcript.apply_event(&SessionEvent::ToolStart {
        tool_call_id: "n2".into(),
        tool_name: "fetch_record".into(),
        arguments: json!({"id": "new-1"}),
    });
    assert_eq!(transcript.cells().len(), 1);
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::ActivityGroup { .. }
    ));
}
