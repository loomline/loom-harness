use loom_app_client::{ContextUsage, SessionInfo, SessionStatus, SessionUsageSummary, Snapshot};
use ratatui::layout::Rect;
use ratatui::text::Span;

use super::composer::{composer_window, compute_layout};
use super::footer::{compose_footer, footer_line};
use super::format::{
    activity_label, compact_tokens, format_cache_hit, format_context_usage, format_cost,
    format_timestamp, spans_width, spinner_frame, truncate_spans,
};
use super::modal::{modal_max_height, modal_rect, modal_width};
use crate::app::{Activity, AppState, TabBarState, TabSummary};
use crate::theme::Theme;

fn area(width: u16, height: u16) -> Rect {
    Rect::new(0, 0, width, height)
}

fn spans_text(spans: &[Span<'static>]) -> String {
    spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect::<String>()
}

fn test_state() -> AppState {
    let snapshot = Snapshot {
        session_id: "session-1".to_string(),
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
        messages: Vec::new(),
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
    AppState::from_snapshot(&snapshot).with_workspace("/work")
}

#[test]
fn token_compaction_formats_k_and_m_suffixes() {
    assert_eq!(compact_tokens(0), "0");
    assert_eq!(compact_tokens(999), "999");
    assert_eq!(compact_tokens(1_000), "1k");
    assert_eq!(compact_tokens(1_500), "1.5k");
    assert_eq!(compact_tokens(64_000), "64k");
    assert_eq!(compact_tokens(999_999), "999.9k");
    assert_eq!(compact_tokens(1_000_000), "1M");
    assert_eq!(compact_tokens(1_500_000), "1.5M");
}

#[test]
fn context_usage_formats_tokens_and_percent() {
    assert_eq!(
        format_context_usage(&ContextUsage {
            prompt_tokens: 40,
            context_window: 64_000,
            ..Default::default()
        }),
        "ctx 40/64k 0%"
    );
    assert_eq!(
        format_context_usage(&ContextUsage {
            prompt_tokens: 100,
            context_window: 1_000,
            ..Default::default()
        }),
        "ctx 100/1k 10%"
    );
    assert_eq!(
        format_context_usage(&ContextUsage {
            prompt_tokens: 12,
            context_window: 0,
            ..Default::default()
        }),
        "ctx 12/0 0%"
    );
}

#[test]
fn cost_formats_with_four_decimals_and_handles_non_finite() {
    assert_eq!(format_cost(0.0), "$0.0000");
    assert_eq!(format_cost(0.0012), "$0.0012");
    assert_eq!(format_cost(0.0123), "$0.0123");
    assert_eq!(format_cost(2.5), "$2.5000");
    assert_eq!(format_cost(f64::NAN), "$?");
    assert_eq!(format_cost(f64::INFINITY), "$?");
}

#[test]
fn spinner_and_activity_labels_cover_all_variants() {
    let frames: Vec<&str> = (0..11).map(spinner_frame).collect();
    assert_eq!(frames[0], "⠋");
    assert_eq!(frames[3], "⠸");
    assert_eq!(frames[9], "⠏");
    assert_eq!(frames[10], frames[0]);

    assert_eq!(activity_label(Activity::Idle), None);
    assert_eq!(
        activity_label(Activity::Working),
        Some("working".to_string())
    );
    assert_eq!(
        activity_label(Activity::Retrying {
            attempt: 2,
            delay_ms: 500,
            started_at: std::time::Instant::now(),
            status_code: None,
        }),
        Some("retrying 2 in 1s".to_string())
    );
    assert_eq!(
        activity_label(Activity::Retrying {
            attempt: 2,
            delay_ms: 12_000,
            started_at: std::time::Instant::now(),
            status_code: Some(429),
        }),
        Some("retrying 2 in 12s · HTTP 429".to_string())
    );
    assert_eq!(
        activity_label(Activity::Compacting),
        Some("compacting".to_string())
    );
}

#[test]
fn timestamps_format_utc_dates_and_leap_days() {
    assert_eq!(format_timestamp(0), "1970-01-01 00:00");
    assert_eq!(format_timestamp(1_700_000_000_000), "2023-11-14 22:13");
    assert_eq!(format_timestamp(1_709_164_800_000), "2024-02-29 00:00");
    assert_eq!(format_timestamp(86_399_999), "1970-01-01 23:59");
}

#[test]
fn truncate_spans_fits_width_and_marks_cut_with_ellipsis() {
    let spans = vec![Span::raw("hello"), Span::raw(" world")];
    assert_eq!(spans_width(&spans), 11);
    assert_eq!(spans_text(&truncate_spans(&spans, 11)), "hello world");
    assert_eq!(spans_text(&truncate_spans(&spans, 20)), "hello world");
    assert_eq!(spans_text(&truncate_spans(&spans, 5)), "hell…");
    assert_eq!(spans_width(&truncate_spans(&spans, 5)), 5);
    assert_eq!(spans_text(&truncate_spans(&spans, 1)), "…");
    assert!(truncate_spans(&spans, 0).is_empty());
}

#[test]
fn compose_footer_aligns_truncates_and_never_exceeds_width() {
    let left = vec![Span::raw("left")];
    let right = vec![Span::raw("right")];
    let full = compose_footer(left.clone(), right.clone(), 20);
    assert_eq!(spans_text(&full), format!("left{}right", " ".repeat(11)));
    assert_eq!(spans_width(&full), 20);

    let tight = compose_footer(left.clone(), right.clone(), 8);
    assert_eq!(spans_text(&tight), "l… right");
    assert_eq!(spans_width(&tight), 8);

    let narrow = compose_footer(left.clone(), right.clone(), 5);
    assert_eq!(spans_text(&narrow), "l… r…");
    assert_eq!(spans_width(&narrow), 5);

    let one = compose_footer(left.clone(), right.clone(), 1);
    assert_eq!(spans_width(&one), 1);

    let left_only = compose_footer(left, Vec::new(), 4);
    assert_eq!(spans_text(&left_only), "left");
    let right_only = compose_footer(Vec::new(), right, 8);
    assert_eq!(spans_text(&right_only), "   right");
    assert!(compose_footer(vec![Span::raw("x")], vec![Span::raw("y")], 0).is_empty());
}

#[test]
fn footer_line_combines_hint_status_and_activity_within_width() {
    let theme = Theme::dark();
    let mut state = test_state();
    let mut info = SessionInfo::default();
    info.name = Some("demo".to_string());
    info.model = Some("claude-sonnet".to_string());
    info.permission_mode = Some("default".to_string());
    info.thinking_level = Some("off".to_string());
    state.info = info;
    fn footer_desc(id: &str, text: &str) -> loom_app_client::UiDescriptor {
        loom_app_client::UiDescriptor {
            extension: "host".to_string(),
            id: id.to_string(),
            slot: loom_app_client::UiSlot::Footer,
            text: text.to_string(),
            title: None,
            detail: None,
            level: None,
            progress: None,
            custom_type: None,
            ephemeral: false,
            ttl_ms: None,
            lines: Vec::new(),
        }
    }
    state.set_ui_descriptors(
        &[
            footer_desc("model", "claude-sonnet"),
            footer_desc("permission", "default"),
            footer_desc("plan", "plan"),
            footer_desc("thinking", "thinking: off"),
        ],
        &[],
    );
    state.context = Some(ContextUsage {
        prompt_tokens: 40,
        context_window: 64_000,
        ..Default::default()
    });
    state.usage = Some(SessionUsageSummary {
        input_tokens: 10,
        output_tokens: 5,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
        reasoning_tokens: None,
        cost_usd: Some(0.0012),
    });
    state.activity = Activity::Retrying {
        attempt: 2,
        delay_ms: 500,
        started_at: std::time::Instant::now(),
        status_code: Some(429),
    };
    state.spinner_tick = 3;
    state.status_hint = Some("press Ctrl+C again to quit".to_string());

    let line = footer_line(&state, 160, &theme);
    let text = spans_text(&line.spans);
    assert!(text.starts_with("press Ctrl+C again to quit · demo · claude-sonnet"));
    assert!(text.contains("· plan · thinking: off"));
    assert!(text.contains("ctx 40/64k 0%"));
    assert!(
        !text.contains('$'),
        "footer must not show USD cost: {text:?}"
    );
    assert_eq!(spans_width(&line.spans), 160);

    // When the composer is collapsed on tiny viewports, activity still surfaces
    // in the footer row.
    let collapsed = super::footer::footer_line_with_composer(&state, 160, false, &theme);
    let collapsed_text = spans_text(&collapsed.spans);
    assert!(
        collapsed_text.contains("⠸ retrying 2 in 1s · HTTP 429"),
        "{collapsed_text:?}"
    );

    let narrow = footer_line(&state, 20, &theme);
    assert!(spans_width(&narrow.spans) <= 20);
}

#[test]
fn composer_window_keeps_cursor_visible_for_all_positions() {
    assert_eq!(composer_window(10, 0, 4), (0, 4));
    assert_eq!(composer_window(10, 3, 4), (0, 4));
    assert_eq!(composer_window(10, 4, 4), (1, 4));
    assert_eq!(composer_window(10, 9, 4), (6, 4));
    assert_eq!(composer_window(3, 2, 8), (0, 3));
    assert_eq!(composer_window(0, 0, 4), (0, 0));
    assert_eq!(composer_window(5, 0, 0), (0, 0));
    assert_eq!(composer_window(3, 99, 2), (1, 2));

    for total in 1..12 {
        for cursor in 0..total {
            for rows in 1..6 {
                let (offset, visible) = composer_window(total, cursor, rows);
                assert!(visible <= rows && visible <= total);
                assert!(offset + visible <= total);
                assert!(cursor >= offset && cursor < offset + visible);
            }
        }
    }
}

#[test]
fn compute_layout_splits_frame_and_handles_tiny_areas() {
    let base = compute_layout(area(80, 24), false, 1);
    assert_eq!(base.footer, Some(Rect::new(0, 23, 80, 1)));
    assert_eq!(base.composer, Some(Rect::new(0, 20, 80, 3)));
    assert_eq!(base.transcript, Rect::new(0, 0, 80, 20));
    assert_eq!(base.attachments, None);

    let with_attachments = compute_layout(area(80, 24), true, 1);
    assert_eq!(with_attachments.footer, Some(Rect::new(0, 23, 80, 1)));
    assert_eq!(with_attachments.attachments, Some(Rect::new(0, 22, 80, 1)));
    assert_eq!(with_attachments.composer, Some(Rect::new(0, 19, 80, 3)));
    assert_eq!(with_attachments.transcript, Rect::new(0, 0, 80, 19));

    let capped = compute_layout(area(80, 40), false, 20);
    assert_eq!(capped.footer, Some(Rect::new(0, 39, 80, 1)));
    assert_eq!(capped.composer, Some(Rect::new(0, 29, 80, 10)));
    assert_eq!(capped.transcript, Rect::new(0, 0, 80, 29));

    let tiny = compute_layout(area(5, 1), false, 1);
    assert_eq!(tiny.footer, Some(Rect::new(0, 0, 5, 1)));
    assert!(tiny.composer.is_none());
    assert_eq!(tiny.transcript.height, 0);

    let zero = compute_layout(area(0, 0), true, 1);
    assert!(zero.attachments.is_none());
    assert!(zero.composer.is_none());
    assert!(zero.footer.is_none());
    assert_eq!(zero.transcript, Rect::new(0, 0, 0, 0));
}

#[test]
fn compute_layout_places_footer_above_agent_strip_and_below_editor() {
    let layout = super::composer::compute_layout_with_queue(area(80, 24), true, 1, false, 3, 2, 0);
    let (composer, below, footer, strip) = (
        layout.composer.expect("composer"),
        layout.below_editor.expect("below_editor"),
        layout.footer.expect("footer"),
        layout.agent_strip.expect("agent_strip"),
    );
    assert!(composer.bottom() <= below.y);
    assert_eq!(below.bottom(), footer.y);
    assert_eq!(footer.bottom(), strip.y);
    assert_eq!(strip.bottom(), 24);
    assert_eq!(layout.attachments.map(|r| r.bottom()), Some(below.y));
    let tiny = super::composer::compute_layout_with_queue(area(80, 1), false, 1, false, 3, 2, 0);
    assert_eq!(tiny.footer, Some(Rect::new(0, 0, 80, 1)));
    assert_eq!(tiny.agent_strip, None);
    assert_eq!(tiny.below_editor, None);
}

#[test]
fn modal_geometry_clamps_for_tiny_terminals() {
    assert_eq!(modal_width(area(100, 24)), 80);
    assert_eq!(modal_width(area(40, 12)), 36);
    assert_eq!(modal_width(area(10, 12)), 10);
    assert_eq!(modal_width(area(0, 12)), 0);
    assert_eq!(modal_max_height(area(80, 24)), 22);
    assert_eq!(modal_max_height(area(80, 12)), 10);
    assert_eq!(modal_max_height(area(80, 4)), 4);
    assert_eq!(modal_max_height(area(80, 1)), 1);
    assert_eq!(modal_max_height(area(80, 0)), 0);

    for (width, height) in [(0, 0), (1, 1), (2, 2), (3, 3), (4, 4), (10, 5), (40, 12)] {
        let outer = area(width, height);
        for desired in [0u16, 1, 5, 30, u16::MAX] {
            let rect = modal_rect(outer, desired);
            assert!(rect.width <= width);
            assert!(rect.height <= height);
            assert!(rect.x >= outer.x);
            assert!(rect.y >= outer.y);
            if width > 0 {
                assert!(rect.x + rect.width <= outer.x + outer.width);
                assert!(rect.width >= 1);
            }
            if height > 0 {
                assert!(rect.y + rect.height <= outer.y + outer.height);
                assert!(rect.height >= 1);
            }
        }
    }
    assert_eq!(modal_rect(area(80, 24), 10), Rect::new(2, 7, 76, 10));
    assert_eq!(modal_rect(area(100, 24), 10), Rect::new(10, 7, 80, 10));
}

#[test]
fn inline_live_composes_file_search_popup_with_highlight_and_selection() {
    use super::inline::compose_inline_live;
    use crate::app::RpcOutcome;
    use crate::file_search::FILE_SEARCH_DEBOUNCE_TICKS;
    use loom_app_client::{FileSearchMatch, FileSearchResult};

    let mut state = test_state();
    state.composer.set_text("@ma");
    let _ = state.sync_file_search();
    let search_id = state
        .file_search
        .active_search_id()
        .expect("search id")
        .to_string();
    let mut effects = Vec::new();
    for _ in 0..FILE_SEARCH_DEBOUNCE_TICKS {
        effects.extend(state.handle_tick());
    }
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, crate::app::Effect::FileSearch { .. }))
    );
    state.apply_rpc(RpcOutcome::FileSearch {
        search_id: search_id.clone(),
        query: "ma".to_string(),
        result: Ok(FileSearchResult {
            search_id: search_id.clone(),
            query: "ma".to_string(),
            matches: vec![
                FileSearchMatch {
                    path: "src/main.rs".to_string(),
                    score: 10,
                    indices: vec![0, 1, 4],
                },
                FileSearchMatch {
                    path: "src/lib.rs".to_string(),
                    score: 9,
                    indices: vec![0, 1, 2],
                },
            ],
            truncated: false,
        }),
    });
    state.file_search.move_selection(1);

    let theme = Theme::dark();
    let live = compose_inline_live(&mut state, 0, false, 80, 24, &theme);
    let lines: Vec<String> = (0..live.height)
        .map(|y| {
            (0..80)
                .map(|x| live.buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let text = lines.join("\n");
    assert!(text.contains("Files"), "{text}");
    assert!(text.contains("src/main.rs"), "{text}");
    assert!(text.contains("src/lib.rs"), "{text}");
    assert!(text.contains("› "), "{text}");

    let first_y = lines
        .iter()
        .position(|line| line.contains("src/main.rs"))
        .expect("unselected row");
    let first_x = char_offset(&lines[first_y], "src/main.rs");
    let cell = &live.buffer[(first_x, first_y as u16)];
    assert_eq!(cell.fg, theme.accent.fg.unwrap_or_default());
    let selected_y = lines
        .iter()
        .position(|line| line.contains("src/lib.rs"))
        .expect("selected row");
    let selected_x = char_offset(&lines[selected_y], "src/lib.rs");
    let selected_cell = &live.buffer[(selected_x, selected_y as u16)];
    assert_eq!(selected_cell.bg, theme.selection.bg.unwrap_or_default());

    // Tiny inline live regions stay bounded and do not panic.
    for (width, height) in [(10, 4), (4, 2), (0, 0)] {
        let _ = compose_inline_live(&mut state, 0, false, width, height, &theme);
    }
}

#[test]
fn inline_live_shows_vim_mode_and_handles_tiny_widths() {
    use super::inline::compose_inline_live;
    use crate::input::{KeyStroke, TermInput};
    use crate::vim::VimSettings;

    let mut state = test_state();
    state.set_vim_settings(VimSettings::enabled(true));
    let theme = Theme::dark();
    let flush = |state: &mut AppState| -> String {
        let live = compose_inline_live(state, 0, false, 80, 8, &theme);
        (0..live.height)
            .map(|y| {
                (0..80)
                    .map(|x| live.buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    let normal = flush(&mut state);
    assert!(normal.contains("NORMAL"), "{normal}");
    let _ = state.handle_term(TermInput::Key(KeyStroke::char('i')));
    let insert = flush(&mut state);
    assert!(insert.contains("INSERT"), "{insert}");
    assert!(!insert.contains("NORMAL"), "{insert}");
    let _ = state.handle_term(TermInput::Key(KeyStroke::new(
        crossterm::event::KeyCode::Esc,
        crossterm::event::KeyModifiers::NONE,
    )));
    let _ = state.handle_term(TermInput::Key(KeyStroke::char('v')));
    let visual = flush(&mut state);
    assert!(visual.contains("VISUAL"), "{visual}");

    for (width, height) in [(12, 4), (6, 3), (2, 2), (1, 1), (0, 0)] {
        let _ = compose_inline_live(&mut state, 0, false, width, height, &theme);
    }
}

#[test]
fn inline_live_composes_extension_ui_modal_with_cursor() {
    use super::inline::compose_inline_live;
    use loom_app_client::{ClientEvent, ExtensionUiShowParams, UiDocument, UiNode};

    let mut state = test_state();
    state.handle_client_event(ClientEvent::ExtensionUiShow(ExtensionUiShowParams {
        session_id: "session-1".to_string(),
        request_id: "req-1".to_string(),
        extension: "demo-ext".to_string(),
        generation: 1,
        document: UiDocument {
            title: Some("Inline Panel".to_string()),
            body: vec![
                UiNode::Text {
                    text: "Pick a value".to_string(),
                    link: None,
                },
                UiNode::Input {
                    id: "name".to_string(),
                    label: "Name".to_string(),
                    placeholder: None,
                    default: Some("Ada".to_string()),
                    secret: false,
                    multiline: false,
                },
            ],
            actions: Vec::new(),
        },
    }));
    let theme = Theme::dark();
    let live = compose_inline_live(&mut state, 0, false, 80, 24, &theme);
    let lines: Vec<String> = (0..live.height)
        .map(|y| {
            (0..80)
                .map(|x| live.buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let text = lines.join("\n");
    assert!(text.contains("Inline Panel"), "{text}");
    assert!(text.contains("Pick a value"), "{text}");
    assert!(text.contains("› Name:"), "{text}");
    assert!(text.contains("Ada"), "{text}");
    assert!(live.cursor.is_some());

    for (width, height) in [(10, 4), (4, 2), (0, 0)] {
        let _ = compose_inline_live(&mut state, 0, false, width, height, &theme);
    }
}

fn char_offset(line: &str, needle: &str) -> u16 {
    let byte = line.find(needle).expect("needle in line");
    line[..byte].chars().count() as u16
}

#[test]
fn inline_live_renders_search_footer_and_cursor_when_active() {
    use super::inline::compose_inline_live;

    let theme = Theme::dark();
    let mut state = test_state();
    state.search.open();
    state.search.push_str("needle");
    let live = compose_inline_live(&mut state, 0, false, 80, 24, &theme);
    let lines: Vec<String> = (0..live.height)
        .map(|y| {
            (0..80)
                .map(|x| live.buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect();
    let text = lines.join("\n");
    assert!(text.contains("find: needle"), "{text}");
    assert!(text.contains("[0/0]"), "{text}");
    let cursor = live.cursor.expect("search cursor");
    assert!(
        lines[cursor.y as usize].contains("find: needle"),
        "cursor row: {:?}",
        lines[cursor.y as usize]
    );
    assert_eq!(cursor.x, "find: needle".len() as u16);

    for (width, height) in [(12, 4), (4, 2), (0, 0)] {
        let _ = compose_inline_live(&mut state, 0, false, width, height, &theme);
    }
    state.search.reset();
    let live = compose_inline_live(&mut state, 0, false, 80, 24, &theme);
    let normal: String = (0..live.height)
        .map(|y| {
            (0..80)
                .map(|x| live.buffer[(x, y)].symbol())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(!normal.contains("find: needle"), "{normal}");
}

fn tab_summary(
    id: &str,
    label: &str,
    connection: &str,
    active: bool,
    unread: bool,
    disconnected: bool,
) -> TabSummary {
    TabSummary {
        id: id.to_string(),
        label: label.to_string(),
        connection_label: connection.to_string(),
        active,
        unread,
        disconnected,
        running: false,
        approval_needed: false,
        errored: false,
        reconnecting: false,
    }
}

fn multi_tab_state() -> AppState {
    let mut state = test_state();
    let bar = TabBarState::new(vec![
        tab_summary("tab-1", "main", "local", true, false, false),
        tab_summary("tab-2", "work", "remote", false, true, false),
        tab_summary("tab-3", "review", "local", false, false, true),
    ]);
    state.set_tab_bar(Some(bar));
    state
}

fn buffer_row_text(buffer: &ratatui::buffer::Buffer, y: u16, width: u16) -> String {
    (0..width)
        .map(|x| buffer[(x, y)].symbol())
        .collect::<String>()
        .trim_end()
        .to_string()
}

#[test]
fn tab_bar_renders_labels_active_unread_and_disconnected_markers() {
    use super::scene::compose;

    let theme = Theme::dark();
    let mut state = multi_tab_state();
    let scene = compose(&mut state, area(80, 24), &theme);
    let tab_bar = scene.tab_bar.expect("tab bar region");
    assert_eq!(tab_bar.area, Rect::new(0, 0, 80, 1));
    assert_eq!(scene.transcript.area.y, 1);
    let text: String = tab_bar.lines[0]
        .spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect();
    assert!(text.contains("main @ local"), "{text}");
    assert!(text.contains("* work @ remote"), "{text}");
    assert!(text.contains("review @ local (disconnected)"), "{text}");
    assert!(text.contains("│"), "{text}");

    let active_span = tab_bar.lines[0]
        .spans
        .iter()
        .find(|span| span.content.contains("main @ local"))
        .expect("active tab span");
    assert_eq!(active_span.style, theme.selection);
    let inactive_span = tab_bar.lines[0]
        .spans
        .iter()
        .find(|span| span.content.contains("work @ remote"))
        .expect("inactive tab span");
    assert_eq!(inactive_span.style, theme.footer);
    let unread_span = tab_bar.lines[0]
        .spans
        .iter()
        .find(|span| span.content == "*")
        .expect("unread marker span");
    assert_eq!(unread_span.style, theme.warning);
}

#[test]
fn single_tab_has_no_tab_bar_and_scene_is_unchanged() {
    use super::scene::compose;

    let theme = Theme::dark();
    let mut plain = test_state();
    let baseline = compose(&mut plain, area(60, 12), &theme);
    assert!(baseline.tab_bar.is_none());

    let mut single = test_state();
    single.set_tab_bar(Some(TabBarState::new(vec![tab_summary(
        "tab-1", "main", "local", true, false, false,
    )])));
    let with_bar = compose(&mut single, area(60, 12), &theme);
    assert!(with_bar.tab_bar.is_none());
    assert_eq!(with_bar.transcript.area, baseline.transcript.area);
    assert_eq!(with_bar.composer, baseline.composer);
    assert_eq!(with_bar.footer, baseline.footer);
}

#[test]
fn tab_bar_tiny_widths_do_not_panic() {
    use super::inline::compose_inline_live;
    use super::scene::compose;

    let theme = Theme::dark();
    for width in [0, 1, 2, 4, 8, 12, 20] {
        for height in [0, 1, 2, 3] {
            let mut state = multi_tab_state();
            let scene = compose(&mut state, area(width, height), &theme);
            if width == 0 || height == 0 {
                assert!(scene.tab_bar.is_none());
            }
            let _ = compose_inline_live(&mut state, 0, false, width, height, &theme);
        }
    }
}

#[test]
fn inline_live_renders_tab_bar_when_multiple_tabs_exist() {
    use super::inline::compose_inline_live;

    let theme = Theme::dark();
    let mut state = multi_tab_state();
    let live = compose_inline_live(&mut state, 0, false, 70, 10, &theme);
    let row = buffer_row_text(&live.buffer, 0, 70);
    assert!(row.contains("main @ local"), "{row}");
    assert!(row.contains("* work @ remote"), "{row}");
    assert!(row.contains("(disconnected)"), "{row}");

    let mut single = test_state();
    single.set_tab_bar(Some(TabBarState::new(vec![tab_summary(
        "tab-1", "main", "local", true, false, false,
    )])));
    let live = compose_inline_live(&mut single, 0, false, 70, 10, &theme);
    let row = buffer_row_text(&live.buffer, 0, 70);
    assert!(!row.contains("main @ local"), "{row}");
}

#[test]
fn inline_live_renders_header_and_widget_descriptors() {
    use super::inline::compose_inline_live;
    use loom_app_client::{UiDescriptor, UiDescriptorProgress, UiSlot};

    let mut state = test_state();
    state.set_ui_descriptors(
        &[
            UiDescriptor {
                extension: "ext".to_string(),
                id: "header".to_string(),
                slot: UiSlot::Header,
                text: "HEADER TEXT".to_string(),
                title: None,
                detail: None,
                level: None,
                progress: None,
                custom_type: None,
                ephemeral: false,
                ttl_ms: None,
                lines: Vec::new(),
            },
            UiDescriptor {
                extension: "ext".to_string(),
                id: "widget".to_string(),
                slot: UiSlot::Widget,
                text: "WIDGET TEXT".to_string(),
                title: Some("Widget".to_string()),
                detail: None,
                level: None,
                progress: Some(UiDescriptorProgress {
                    current: 2,
                    total: Some(5),
                }),
                custom_type: None,
                ephemeral: false,
                ttl_ms: None,
                lines: Vec::new(),
            },
        ],
        &[],
    );
    let theme = Theme::dark();
    let live = compose_inline_live(&mut state, 0, false, 80, 8, &theme);
    let header = buffer_row_text(&live.buffer, 0, 80);
    let widget = buffer_row_text(&live.buffer, 1, 80);
    assert!(header.contains("HEADER TEXT"), "{header}");
    assert!(
        widget.contains("Widget: WIDGET TEXT [███░░░░░] 2/5"),
        "{widget}"
    );

    for (width, height) in [(10, 1), (4, 2), (0, 0)] {
        let _ = compose_inline_live(&mut state, 0, false, width, height, &theme);
    }
}

#[test]
fn footer_renders_generic_metadata_entries() {
    let theme = Theme::dark();
    let mut state = test_state();
    state.info.metadata.insert(
        "footer".to_string(),
        serde_json::json!(["branch: main", "tag: demo"]),
    );
    let line = footer_line(&state, 120, &theme);
    let text = spans_text(&line.spans);
    assert!(text.contains("branch: main"), "{text}");
    assert!(text.contains("tag: demo"), "{text}");
}

#[test]
fn inline_approval_modal_populates_and_rebuilds_cached_args() {
    use super::inline::compose_inline_live;
    use crate::app::{Modal, modal_for_interaction};
    use loom_app_client::PendingInteraction;

    let mut state = test_state();
    let interaction = PendingInteraction::tool_approval(
        "i-inline",
        "call-inline",
        "write",
        serde_json::json!({ "content": "z".repeat(4096) }),
        None,
    );
    state.modals.push(modal_for_interaction(&interaction));
    let theme = Theme::dark();

    let _ = compose_inline_live(&mut state, 0, false, 80, 24, &theme);
    let (width_1, ptr_1) = match state.modals.top() {
        Some(Modal::Approval {
            cached_args: Some((w, lines)),
            ..
        }) => (*w, lines.as_ptr()),
        other => panic!("expected inline render to populate cached_args, got {other:?}"),
    };
    assert_eq!(width_1, 72);

    let _ = compose_inline_live(&mut state, 0, false, 80, 24, &theme);
    let (width_2, ptr_2) = match state.modals.top() {
        Some(Modal::Approval {
            cached_args: Some((w, lines)),
            ..
        }) => (*w, lines.as_ptr()),
        other => panic!("expected inline redraw to keep cached_args, got {other:?}"),
    };
    assert_eq!((width_2, ptr_2), (width_1, ptr_1));

    let _ = compose_inline_live(&mut state, 0, false, 50, 24, &theme);
    let width_3 = match state.modals.top() {
        Some(Modal::Approval {
            cached_args: Some((w, _)),
            ..
        }) => *w,
        other => panic!("expected inline resize to rebuild cached_args, got {other:?}"),
    };
    assert_eq!(width_3, 42);
}

#[test]
fn cache_hit_formats_only_when_reported_and_non_empty() {
    assert_eq!(
        format_cache_hit(&ContextUsage {
            prompt_tokens: 1_000,
            context_window: 200_000,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
        }),
        None
    );
    assert_eq!(
        format_cache_hit(&ContextUsage {
            prompt_tokens: 0,
            context_window: 200_000,
            cache_read_input_tokens: Some(0),
            cache_creation_input_tokens: None,
        }),
        None
    );
    assert_eq!(
        format_cache_hit(&ContextUsage {
            prompt_tokens: 1_000,
            context_window: 200_000,
            cache_read_input_tokens: Some(820),
            cache_creation_input_tokens: Some(100),
        })
        .as_deref(),
        Some("cache 82%")
    );
    assert_eq!(
        format_cache_hit(&ContextUsage {
            prompt_tokens: 1_000,
            context_window: 200_000,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: Some(500),
        })
        .as_deref(),
        Some("cache 0%")
    );
}

#[test]
fn footer_hides_session_id_when_disabled_and_separates_status_hint() {
    let theme = Theme::dark();
    let mut state = test_state();
    state.show_session_id = false;
    state.info.metadata.insert(
        "footer".to_string(),
        serde_json::json!(["~/w/loom-harness", "main*"]),
    );
    state.context = Some(ContextUsage {
        prompt_tokens: 10_000,
        context_window: 200_000,
        cache_read_input_tokens: Some(8_000),
        cache_creation_input_tokens: None,
    });
    state.pause_reason = Some("approval".to_string());
    state.status_hint = Some("prompt queued".to_string());

    let line = footer_line(&state, 160, &theme);
    let text = spans_text(&line.spans);
    assert!(text.contains("paused: approval · prompt queued"));
    assert!(text.contains("~/w/loom-harness · main*"));
    assert!(text.contains("ctx 10k/200k 5% · cache 80%"));
    assert!(!text.contains("demo"));
}

#[test]
fn visible_input_window_keeps_cursor_and_tail_in_view() {
    let (shown, cursor) = super::pickers::visible_input_window("abcdefghij", 10, 6);
    assert!(shown.starts_with('…'));
    assert!(shown.ends_with('j'));
    assert!(cursor < 6);

    let (mid, mid_cursor) = super::pickers::visible_input_window("abcdefghij", 7, 6);
    assert!(mid.starts_with('…'));
    assert!(mid.ends_with('…'));
    assert!(mid_cursor < 6);
}

#[test]
fn file_palette_shows_searching_during_debounce_window() {
    use super::inline::compose_inline_live;

    let mut state = test_state();
    state.composer.set_text("@ma");
    let _ = state.sync_file_search();
    assert!(state.file_search.is_searching());
    assert!(!state.file_search.is_loading());

    let live = compose_inline_live(&mut state, 0, false, 80, 24, &Theme::dark());
    let rendered = (0..live.height)
        .map(|y| buffer_row_text(&live.buffer, y, 80))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("Searching files…"), "{rendered}");
    assert!(!rendered.contains("No matching files"), "{rendered}");
}

#[test]
fn tab_bar_anchors_active_tab_and_compacts_path_connection_labels() {
    use super::tab_bar::tab_bar_line;

    let theme = Theme::dark();
    let mut state = test_state();
    state.set_tab_bar(Some(TabBarState::new(vec![
        tab_summary(
            "tab-1",
            "alpha",
            "/Users/alice/workspace/very-long-project-one",
            false,
            false,
            false,
        ),
        tab_summary("tab-2", "beta", "remote-host", false, false, false),
        tab_summary("tab-3", "gamma", "local", false, false, false),
        tab_summary(
            "tab-4",
            "delta",
            "/srv/work/active-repo",
            true,
            false,
            false,
        ),
        tab_summary("tab-5", "epsilon", "local", false, false, false),
    ])));

    let line = tab_bar_line(&state, 42, &theme).expect("tab bar");
    let text = spans_text(&line.spans);
    assert!(text.contains("delta @ active-repo"), "{text}");
    assert!(!text.contains("/srv/work/active-repo"), "{text}");
    assert!(text.contains('‹'), "expected left overflow marker: {text}");
    assert!(text.contains('›'), "expected right overflow marker: {text}");
    assert!(crate::width::display_width(&text) <= 42, "{text}");
}

#[test]
fn inline_live_reserves_command_completion_height_and_hides_cursor_on_strip_focus() {
    use super::inline::compose_inline_live;
    use loom_app_client::{
        CommandCompleteResult, CommandInfo, CommandKind, CommandOutputAction, TriggerItem,
        TriggerKind,
    };

    let mut state = test_state();
    state.set_capabilities(loom_app_client::ServerCapabilities {
        methods: vec![loom_app_client::methods::COMMAND_COMPLETE.to_string()],
        ..loom_app_client::ServerCapabilities::default()
    });
    state.set_commands(vec![CommandInfo {
        name: "deploy".to_string(),
        description: "Deploy".to_string(),
        kind: CommandKind::Extension,
        source: Some("ext".to_string()),
        argument_hint: Some("<env>".to_string()),
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: true,
        keybinding_hint: None,
    }]);
    state.composer.set_text("/deploy ");
    let _ = state.sync_mentions();
    state.command_completion.apply_result(
        "deploy",
        "",
        Ok(CommandCompleteResult {
            items: vec![
                TriggerItem {
                    kind: TriggerKind::Custom,
                    id: "staging".to_string(),
                    label: "staging".to_string(),
                    insert_text: "staging".to_string(),
                    description: "Staging env".to_string(),
                    disambiguator: None,
                    color: None,
                    group: None,
                },
                TriggerItem {
                    kind: TriggerKind::Custom,
                    id: "production".to_string(),
                    label: "production".to_string(),
                    insert_text: "production".to_string(),
                    description: "Prod env".to_string(),
                    disambiguator: None,
                    color: None,
                    group: None,
                },
            ],
            truncated: false,
        }),
    );

    let live = compose_inline_live(&mut state, 0, false, 80, 24, &Theme::dark());
    let rendered = (0..live.height)
        .map(|y| buffer_row_text(&live.buffer, y, 80))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("/deploy"), "{rendered}");
    assert!(rendered.contains("staging"), "{rendered}");
    assert!(rendered.contains("production"), "{rendered}");
    assert!(live.cursor.is_some());

    state.agent_strip.focused = true;
    let focused_live = compose_inline_live(&mut state, 0, false, 80, 24, &Theme::dark());
    assert!(focused_live.cursor.is_none());
}

#[test]
fn toggle_tools_in_inline_mode_sets_status_hint() {
    use crate::input::{KeyStroke, TermInput};
    use crate::term::TerminalMode;

    let mut state = test_state();
    state.terminal_mode = TerminalMode::Inline;
    state.handle_term(TermInput::Key(KeyStroke::ctrl('o')));
    assert!(state.options.tools_expanded);
    let hint = state.status_hint.as_deref().unwrap_or_default();
    assert!(hint.contains("expanded"), "{hint}");
    assert!(hint.contains("new output"), "{hint}");
    assert!(hint.contains("Alt+I"), "{hint}");
}
