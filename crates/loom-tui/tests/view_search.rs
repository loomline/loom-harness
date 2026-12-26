mod app_support;

use app_support::*;
use loom_app_client::{SessionHistoryResult, SnapshotMessage};
use loom_tui::{RpcOutcome, Scene, Theme, compose};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Rect;
use ratatui::text::Line;
use serde_json::json;

fn line_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn compose_scene(state: &mut loom_tui::AppState, width: u16, height: u16) -> Scene {
    compose(state, Rect::new(0, 0, width, height), &Theme::dark())
}

#[test]
fn active_search_renders_footer_position_cursor_and_match_highlights() {
    let theme = Theme::dark();
    let snap = snapshot_with(vec![
        entry("u1", user_message("alpha needle beta")),
        entry("a1", assistant_message("plain text")),
        entry("u2", user_message("second needle")),
    ]);
    let mut state = state_with(&snap);
    press(&mut state, ctrl('f'));
    type_text(&mut state, "needle");

    let scene = compose(&mut state, Rect::new(0, 0, 60, 12), &theme);
    let footer = scene.footer.as_ref().expect("footer region");
    let footer_text = line_text(&footer.lines[0]);
    assert!(footer_text.starts_with("find: needle"), "{footer_text}");
    assert!(footer_text.contains("[1/2]"), "{footer_text}");
    let cursor = scene.cursor.expect("search cursor");
    assert_eq!(cursor.y, footer.area.y);
    assert_eq!(
        cursor.x,
        footer.area.x + ("find: ".len() + "needle".len()) as u16
    );

    let collect_match_styles = |scene: &Scene| {
        let mut styles = Vec::new();
        for row in &scene.transcript.rows {
            for span in &row.line.spans {
                if span.content.as_ref() == "needle" {
                    styles.push(span.style);
                }
            }
        }
        styles
    };
    let styles = collect_match_styles(&scene);
    assert_eq!(
        styles.len(),
        2,
        "both visible query occurrences highlighted"
    );
    assert_eq!(styles[0].bg, theme.selection.bg, "current match emphasized");
    assert_ne!(styles[1].bg, theme.selection.bg, "other match subtle");
    assert_eq!(styles[1].fg, theme.warning.fg);
    assert!(
        styles[1]
            .add_modifier
            .contains(ratatui::style::Modifier::UNDERLINED)
    );

    // Navigating moves the emphasized style to the next match.
    press(&mut state, key(crossterm::event::KeyCode::Enter));
    let scene = compose(&mut state, Rect::new(0, 0, 60, 12), &theme);
    let footer_text = line_text(&scene.footer.as_ref().expect("footer").lines[0]);
    assert!(footer_text.contains("[2/2]"), "{footer_text}");
    let styles = collect_match_styles(&scene);
    assert_ne!(styles[0].bg, theme.selection.bg);
    assert_eq!(styles[1].bg, theme.selection.bg);

    // Closing search restores plain rows and the normal footer.
    press(&mut state, key(crossterm::event::KeyCode::Esc));
    let scene = compose(&mut state, Rect::new(0, 0, 60, 12), &theme);
    let footer_text = line_text(&scene.footer.as_ref().expect("footer").lines[0]);
    assert!(!footer_text.contains("find:"), "{footer_text}");
    let mut unsplit_match = false;
    for row in &scene.transcript.rows {
        for span in &row.line.spans {
            if span.content.as_ref() == "alpha needle beta" {
                unsplit_match = true;
            }
        }
    }
    assert!(unsplit_match, "search inactive must not split row spans");
}

#[test]
fn footer_shows_history_loading_and_no_match_states() {
    let mut snap = snapshot_with(vec![entry("u1", user_message("latest"))]);
    snap.history_cursor = Some("e1".to_string());
    let mut state = state_with(&snap);
    press(&mut state, ctrl('f'));
    let effects = press(&mut state, ch('z'));
    assert!(matches!(
        effects.as_slice(),
        [loom_tui::Effect::LoadHistory { .. }]
    ));
    assert!(state.history_loading);
    let scene = compose_scene(&mut state, 60, 12);
    let footer_text = line_text(&scene.footer.as_ref().expect("footer").lines[0]);
    assert!(footer_text.contains("[0/0]"), "{footer_text}");
    assert!(footer_text.contains("loading history..."), "{footer_text}");

    // Once history is exhausted the footer reports no matches.
    state.history_loading = false;
    state.history_cursor = None;
    let scene = compose_scene(&mut state, 60, 12);
    let footer_text = line_text(&scene.footer.as_ref().expect("footer").lines[0]);
    assert!(footer_text.contains("no matches"), "{footer_text}");
}

#[test]
fn match_in_collapsed_tool_output_highlights_the_visible_cell() {
    let theme = Theme::dark();
    let snap = snapshot_with(vec![
        entry("u1", user_message("run a command")),
        entry(
            "a1",
            loom_app_client::Message::assistant(vec![loom_app_client::ContentBlock::tool_call(
                "c1",
                "bash",
                json!({"command": "echo secret"}),
            )]),
        ),
        entry(
            "t1",
            loom_app_client::Message::tool_results(vec![
                loom_app_client::ContentBlock::tool_result(
                    "c1",
                    Some("bash".to_string()),
                    vec![loom_app_client::ContentBlock::text(
                        "collapsed hidden output",
                    )],
                    false,
                ),
            ]),
        ),
    ]);
    let mut state = state_with(&snap);
    press(&mut state, ctrl('f'));
    type_text(&mut state, "hidden output");
    assert_eq!(state.search.match_count(), 1);

    let scene = compose(&mut state, Rect::new(0, 0, 60, 12), &theme);
    let mut highlighted = false;
    for row in &scene.transcript.rows {
        if row
            .line
            .spans
            .iter()
            .any(|span| span.style.bg == theme.selection.bg)
        {
            highlighted = true;
        }
    }
    assert!(
        highlighted,
        "collapsed tool cell must visibly indicate the hidden match"
    );
    let footer_text = line_text(&scene.footer.as_ref().expect("footer").lines[0]);
    assert!(footer_text.contains("[1/1]"), "{footer_text}");
}

#[test]
fn jump_to_backfilled_match_scrolls_into_view() {
    let recent: Vec<SnapshotMessage> = (0..8)
        .map(|index| {
            let mut snap_entry = entry(
                &format!("r{index}"),
                user_message(&format!("recent message {index}")),
            );
            snap_entry.entry_id = Some(format!("r{index}"));
            snap_entry
        })
        .collect();
    let mut snap = snapshot_with(recent);
    snap.history_cursor = Some("old-1".to_string());
    let mut state = state_with(&snap);
    press(&mut state, ctrl('f'));
    let effects = press(&mut state, ch('z'));
    assert!(matches!(
        effects.as_slice(),
        [loom_tui::Effect::LoadHistory { .. }]
    ));
    for character in "ebra".chars() {
        press(&mut state, ch(character));
    }
    assert_eq!(state.search.query(), "zebra");
    assert!(state.search.matches().is_empty());

    let older = SessionHistoryResult {
        session_id: SESSION.to_string(),
        leaf: None,
        messages: vec![
            entry("old-1", user_message("older filler one")),
            entry("old-2", user_message("the zebra line")),
            entry("old-3", user_message("older filler two")),
        ],
        next_cursor: None,
        child_event_cursor: None,
    };
    let effects = state.apply_rpc(RpcOutcome::History {
        session_id: SESSION.to_string(),
        before_entry_id: Some("old-1".to_string()),
        result: Ok(older),
    });
    assert!(effects.is_empty());
    assert_eq!(state.search.selected_position(), Some((1, 1)));

    let scene = compose_scene(&mut state, 40, 8);
    assert!(!scene.transcript.following, "jump leaves follow-tail mode");
    let visible: Vec<String> = scene
        .transcript
        .rows
        .iter()
        .map(|row| line_text(&row.line))
        .collect();
    assert!(
        visible.iter().any(|text| text.contains("the zebra line")),
        "matched backfilled row should be visible: {visible:?}"
    );
    let cursor = scene.cursor.expect("search cursor visible");
    assert_eq!(scene.footer.as_ref().expect("footer").area.y, cursor.y);
}

#[test]
fn tiny_terminals_compose_search_safely() {
    let snap = snapshot_with(vec![entry("u1", user_message("needle value"))]);
    let mut state = state_with(&snap);
    press(&mut state, ctrl('f'));
    type_text(&mut state, "needle");
    let theme = Theme::dark();
    for width in 1..=12u16 {
        for height in 1..=8u16 {
            let area = Rect::new(0, 0, width, height);
            let scene = compose(&mut state, area, &theme);
            if let Some(footer) = &scene.footer {
                for line in &footer.lines {
                    assert!(
                        loom_tui::display_width(&line_text(line)) <= footer.area.width as usize,
                        "footer overflow at {width}x{height}"
                    );
                }
            }
            if let Some(cursor) = scene.cursor {
                assert!(
                    cursor.x < width,
                    "cursor x out of bounds at {width}x{height}"
                );
                assert!(
                    cursor.y < height,
                    "cursor y out of bounds at {width}x{height}"
                );
            }
            let mut terminal =
                Terminal::new(TestBackend::new(width, height)).expect("test terminal");
            terminal
                .draw(|frame| loom_tui::render_frame(frame, &mut state, &theme))
                .expect("draw frame");
        }
    }
}

#[test]
fn search_jump_lands_on_wrapped_rendered_row_not_raw_newline_offset() {
    let body = format!("{} target_needle", "filler ".repeat(30));
    let snap = snapshot_with(vec![entry("u1", user_message(&body))]);
    let mut state = state_with(&snap);
    press(&mut state, ctrl('f'));
    type_text(&mut state, "target_needle");
    assert_eq!(state.search.match_count(), 1);

    let scene = compose_scene(&mut state, 24, 8);
    let visible: Vec<String> = scene
        .transcript
        .rows
        .iter()
        .map(|row| line_text(&row.line))
        .collect();
    assert!(
        visible.iter().any(|text| text.contains("target_needle")),
        "wrapped match should be scrolled into view: {visible:?}"
    );
}

#[test]
fn search_jump_accounts_for_rendered_headers_and_multiple_matches() {
    let summary = format!(
        "[compaction summary]\n{} first_hit {} second_hit",
        "alpha ".repeat(20),
        "beta ".repeat(25)
    );
    let snap = snapshot_with(vec![entry("u1", user_message(&summary))]);
    let mut state = state_with(&snap);
    press(&mut state, ctrl('f'));
    type_text(&mut state, "hit");
    assert_eq!(state.search.match_count(), 2);

    let scene = compose_scene(&mut state, 24, 8);
    let visible_first: Vec<String> = scene
        .transcript
        .rows
        .iter()
        .map(|row| line_text(&row.line))
        .collect();
    assert!(
        visible_first.iter().any(|text| text.contains("first_hit")),
        "first match in wrapped summary should be visible: {visible_first:?}"
    );

    press(&mut state, key(crossterm::event::KeyCode::Enter));
    let scene = compose_scene(&mut state, 24, 8);
    let visible_second: Vec<String> = scene
        .transcript
        .rows
        .iter()
        .map(|row| line_text(&row.line))
        .collect();
    assert!(
        visible_second
            .iter()
            .any(|text| text.contains("second_hit")),
        "second match in wrapped summary should be visible: {visible_second:?}"
    );
    assert!(
        !visible_second.iter().any(|text| text.contains("first_hit")),
        "viewport should advance past first match: {visible_second:?}"
    );
}
