use std::sync::Arc;

use loom_app_client::{
    ContentBlock, Message, Role, SessionInfo, SessionStatus, Snapshot, SnapshotMessage,
};
use ratatui::text::Line;
use serde_json::Value;

use crate::app::AppState;
use crate::diff::{DiffLayout, DiffRenderOptions, render_file_diff_with_options};
use crate::input::{KeyStroke, TermInput};
use crate::selection::{SelectionPoint, TranscriptSelection, line_text};
use crate::theme::Theme;
use crate::tool::{ToolRenderer, ToolRendererRegistry, ToolView, dim_span};
use crate::transcript::{NoticeLevel, RenderOptions, Transcript};

struct StaticDiffRenderer {
    old: String,
    new: String,
    path: String,
}

impl ToolRenderer for StaticDiffRenderer {
    fn render_header(
        &self,
        _name: &str,
        _arguments: &Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        crate::width::wrap_line(Line::from(dim_span(&self.path, theme)), width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        _expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        render_file_diff_with_options(
            &self.old,
            &self.new,
            Some(&self.path),
            theme,
            width,
            &DiffRenderOptions {
                layout: view.diff_layout,
                file_path: Some(&self.path),
                ..DiffRenderOptions::default()
            },
        )
    }
}

fn transcript_with_diff(
    old: &str,
    new: &str,
    path: &str,
    layout: DiffLayout,
    width: usize,
    theme: &Theme,
) -> (Transcript, Vec<String>) {
    let mut registry = ToolRendererRegistry::new();
    registry.register(
        "edit",
        Arc::new(StaticDiffRenderer {
            old: old.to_string(),
            new: new.to_string(),
            path: path.to_string(),
        }),
    );
    let snapshot = Snapshot {
        session_id: "s1".to_string(),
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
        messages: vec![
            SnapshotMessage {
                entry_id: None,
                message: Message::new(
                    Role::Assistant,
                    vec![ContentBlock::ToolCall {
                        id: "c1".to_string(),
                        name: "edit".to_string(),
                        arguments: Value::Null,
                        arguments_error: None,
                    }],
                ),
            },
            SnapshotMessage {
                entry_id: None,
                message: Message::tool_results(vec![ContentBlock::ToolResult {
                    tool_call_id: "c1".to_string(),
                    tool_name: Some("edit".to_string()),
                    content: vec![ContentBlock::Text {
                        text: "ok".to_string(),
                    }],
                    is_error: false,
                    synthetic: false,
                    failure: None,
                }]),
            },
        ],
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
    };
    let mut transcript = Transcript::from_snapshot(&snapshot).with_tool_renderers(registry);
    let rows = transcript.render_rows(
        width,
        100,
        theme,
        RenderOptions {
            diff_layout: layout,
            ..RenderOptions::default()
        },
    );
    let cell_id = transcript.cells()[1].id();
    let lines = rows
        .into_iter()
        .filter(|r| r.cell_id == Some(cell_id))
        .map(|r| line_text(&r.line))
        .collect();
    (transcript, lines)
}

#[test]
fn unified_diff_copy_strips_line_number_gutters_and_continuations() {
    let theme = Theme::dark();
    let old = "let first = 1;\nlet second = \"old value\";\n";
    let new = "let first = 1;\nlet second = \"new value\";\n";
    let (transcript, lines) =
        transcript_with_diff(old, new, "src/lib.rs", DiffLayout::Unified, 80, &theme);
    let raw = lines.join("\n");
    assert!(raw.contains('│'), "expected gutter divider in {raw:?}");

    let cell_id = transcript.cells()[1].id();
    let first_diff_line = lines
        .iter()
        .position(|line| line.contains("let first"))
        .expect("context line");
    let last_diff_line = lines.len() - 1;
    let last_len = lines[last_diff_line].chars().count();
    let mut sel = TranscriptSelection::new();
    sel.set_range(
        SelectionPoint {
            cell_id,
            line_index: first_diff_line,
            char_offset: 0,
        },
        SelectionPoint {
            cell_id,
            line_index: last_diff_line,
            char_offset: last_len,
        },
    );
    let copied = sel.text(&transcript);
    assert!(!copied.contains('│'), "gutter divider leaked: {copied:?}");
    assert!(copied.contains(" let first = 1;"), "{copied:?}");
    assert!(
        copied.contains("-let second = \"old value\";"),
        "{copied:?}"
    );
    assert!(
        copied.contains("+let second = \"new value\";"),
        "{copied:?}"
    );

    // Selecting strictly inside the gutter copies nothing.
    let mut gutter_only = TranscriptSelection::new();
    gutter_only.set_range(
        SelectionPoint {
            cell_id,
            line_index: first_diff_line,
            char_offset: 2,
        },
        SelectionPoint {
            cell_id,
            line_index: first_diff_line,
            char_offset: 6,
        },
    );
    assert_eq!(gutter_only.text(&transcript), "");
}

#[test]
fn split_diff_copy_extracts_only_starting_column_without_interleaving() {
    let theme = Theme::dark();
    let old = "fn alpha() {}\nfn old_only() {}\nfn omega() {}\n";
    let new = "fn alpha() {}\nfn new_one() {}\nfn new_two() {}\nfn omega() {}\n";
    let (transcript, lines) =
        transcript_with_diff(old, new, "src/lib.rs", DiffLayout::Split, 120, &theme);
    let cell_id = transcript.cells()[1].id();
    let first_diff_line = lines
        .iter()
        .position(|line| line.contains("fn alpha"))
        .expect("context line");
    let last_diff_line = lines
        .iter()
        .rposition(|line| line.contains("fn omega"))
        .expect("omega line");
    let divider_col = lines[first_diff_line]
        .chars()
        .position(|c| c == '│')
        .expect("left gutter");
    let center_col = lines[first_diff_line]
        .chars()
        .enumerate()
        .skip(divider_col + 1)
        .find(|(_, c)| *c == '│')
        .map(|(i, _)| i)
        .expect("center divider");
    let last_len = lines[last_diff_line].chars().count();

    // Drag starting in the left column extracts only old lines and skips empty filler.
    let mut left_sel = TranscriptSelection::new();
    left_sel.set_range(
        SelectionPoint {
            cell_id,
            line_index: first_diff_line,
            char_offset: 0,
        },
        SelectionPoint {
            cell_id,
            line_index: last_diff_line,
            char_offset: last_len,
        },
    );
    let left_text = left_sel.text(&transcript);
    assert!(!left_text.contains('│'), "{left_text:?}");
    assert!(!left_text.contains("new_one"), "{left_text:?}");
    assert!(!left_text.contains("new_two"), "{left_text:?}");
    assert_eq!(
        left_text,
        " fn alpha() {}\n-fn old_only() {}\n fn omega() {}"
    );

    // Drag starting in the right column extracts only new lines.
    let mut right_sel = TranscriptSelection::new();
    right_sel.set_range(
        SelectionPoint {
            cell_id,
            line_index: first_diff_line,
            char_offset: center_col + 2,
        },
        SelectionPoint {
            cell_id,
            line_index: last_diff_line,
            char_offset: last_len,
        },
    );
    let right_text = right_sel.text(&transcript);
    assert!(!right_text.contains('│'), "{right_text:?}");
    assert!(!right_text.contains("old_only"), "{right_text:?}");
    assert_eq!(
        right_text,
        " fn alpha() {}\n+fn new_one() {}\n+fn new_two() {}\n fn omega() {}"
    );

    // Starting on a non-split header line entering a split diff defaults to right column.
    let mut all_sel = TranscriptSelection::new();
    all_sel.set_range(
        SelectionPoint {
            cell_id,
            line_index: 0,
            char_offset: 0,
        },
        SelectionPoint {
            cell_id,
            line_index: lines.len() - 1,
            char_offset: lines.last().unwrap().chars().count(),
        },
    );
    let all_text = all_sel.text(&transcript);
    assert!(all_text.contains("+fn new_one() {}"), "{all_text:?}");
    assert!(!all_text.contains("-fn old_only() {}"), "{all_text:?}");
}

#[test]
fn plain_color_depth_strips_diff_chrome_and_leaves_non_diff_untouched() {
    let plain = Theme::plain();
    let old = "a = 1\n";
    let new = "a = 2\n";
    let (transcript, lines) =
        transcript_with_diff(old, new, "test.py", DiffLayout::Unified, 80, &plain);
    let diff_idx = lines.iter().position(|l| l.contains("-a = 1")).unwrap();
    let cell_id = transcript.cells()[1].id();
    let mut sel = TranscriptSelection::new();
    sel.set_range(
        SelectionPoint {
            cell_id,
            line_index: diff_idx,
            char_offset: 0,
        },
        SelectionPoint {
            cell_id,
            line_index: diff_idx + 1,
            char_offset: lines[diff_idx + 1].chars().count(),
        },
    );
    let copied = sel.text(&transcript);
    assert!(!copied.contains('│'), "{copied:?}");
    assert_eq!(copied, "-a = 1\n+a = 2");

    // Non-diff notice containing box drawing char stays untouched.
    let mut notice_t = Transcript::new();
    notice_t.push_notice("  1 │ keep me verbatim", NoticeLevel::Dim);
    let rows = notice_t.render_rows(80, 20, &plain, RenderOptions::default());
    let nid = notice_t.cells()[0].id();
    let ntext = line_text(&rows[0].line);
    let mut nsel = TranscriptSelection::new();
    nsel.set_range(
        SelectionPoint {
            cell_id: nid,
            line_index: 0,
            char_offset: 0,
        },
        SelectionPoint {
            cell_id: nid,
            line_index: 0,
            char_offset: ntext.chars().count(),
        },
    );
    assert_eq!(nsel.text(&notice_t), "  1 │ keep me verbatim");
}

#[test]
fn diff_slash_command_cycles_sets_validates_and_invalidates_cells() {
    let snapshot = Snapshot {
        session_id: "s1".to_string(),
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
        messages: vec![SnapshotMessage {
            entry_id: None,
            message: Message::assistant_text("hello"),
        }],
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
    };
    let mut state = AppState::from_snapshot(&snapshot);
    let theme = Theme::dark();
    state
        .transcript
        .render_rows(80, 20, &theme, state.render_options());
    assert!(state.transcript.cells()[0].is_cached());
    assert_eq!(state.options.diff_layout, DiffLayout::Auto);

    let submit = |state: &mut AppState, cmd: &str| {
        state.composer.set_text(cmd);
        let _ = state.handle_term(TermInput::Key(KeyStroke::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::NONE,
        )));
    };

    submit(&mut state, "/diff");
    assert_eq!(state.options.diff_layout, DiffLayout::Unified);
    assert!(!state.transcript.cells()[0].is_cached());
    assert_eq!(state.status_hint.as_deref(), Some("diff layout: unified"));

    submit(&mut state, "/diff");
    assert_eq!(state.options.diff_layout, DiffLayout::Split);

    submit(&mut state, "/diff");
    assert_eq!(state.options.diff_layout, DiffLayout::Auto);

    submit(&mut state, "/diff SPLIT");
    assert_eq!(state.options.diff_layout, DiffLayout::Split);

    submit(&mut state, "/diff bogus");
    assert_eq!(state.options.diff_layout, DiffLayout::Split);
    let last_rows = state
        .transcript
        .render_rows(80, 20, &theme, state.render_options());
    let rendered = last_rows
        .iter()
        .map(|r| line_text(&r.line))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        rendered.contains("usage: /diff [auto|unified|split]"),
        "{rendered}"
    );
}

#[test]
fn split_diff_detection_skips_dim_pipe_token_in_left_column() {
    use crate::diff::{LineChrome, detect_diff_chrome};
    use ratatui::text::{Line, Span};

    let theme = Theme::dark();
    let lines = vec![Line::from(vec![
        Span::styled("1 │ ", theme.dim),
        Span::styled("left", theme.base),
        Span::styled(" │ ", theme.dim),
        Span::styled("note", theme.base),
        Span::styled(" │ ", theme.border),
        Span::styled("1 │ ", theme.dim),
        Span::styled("right", theme.base),
    ])];
    let chrome = detect_diff_chrome(&lines, &theme).expect("split chrome detected");
    match chrome[0] {
        Some(LineChrome::Split {
            left_start,
            left_end,
            right_start,
            left_empty,
            right_empty,
        }) => {
            assert!(!left_empty);
            assert!(!right_empty);
            let full: Vec<char> = line_text(&lines[0]).chars().collect();
            let left: String = full[left_start..left_end].iter().collect();
            let right: String = full[right_start..].iter().collect();
            assert_eq!(left, "left │ note");
            assert_eq!(right, "right");
        }
        other => panic!("expected LineChrome::Split, got {other:?}"),
    }
}
