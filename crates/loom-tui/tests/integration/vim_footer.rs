use crate::app_support::*;
use crossterm::event::KeyCode;
use loom_tui::{AppState, KeyStroke, Theme, VimSettings, display_width, render_frame};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

fn render_snapshot(state: &mut AppState, width: u16, height: u16) -> String {
    let theme = Theme::dark();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, &theme))
        .expect("draw frame");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            let mut line = String::new();
            for x in 0..width {
                line.push_str(buffer[(x, y)].symbol());
            }
            let line = line.trim_end_matches(' ').to_string();
            assert!(display_width(&line) <= width as usize);
            line
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn vim_state() -> AppState {
    let mut state = new_state();
    state.set_vim_settings(VimSettings::enabled(true));
    state
}

fn esc() -> KeyStroke {
    key(KeyCode::Esc)
}

#[test]
fn disabled_footer_matches_default_without_mode_label() {
    let mut default_state = new_state();
    let mut disabled = new_state();
    disabled.set_vim_settings(VimSettings::enabled(false));
    let expected = render_snapshot(&mut default_state, 80, 8);
    let actual = render_snapshot(&mut disabled, 80, 8);
    assert_eq!(actual, expected);
    let footer = actual.lines().last().unwrap();
    for label in ["NORMAL", "INSERT", "VISUAL"] {
        assert!(!footer.contains(label), "{footer:?}");
    }
}

#[test]
fn vim_mode_labels_are_shown_in_fullscreen_footer() {
    let mut state = vim_state();
    let normal = render_snapshot(&mut state, 80, 8);
    assert!(normal.lines().last().unwrap().contains("NORMAL"));
    insta::assert_snapshot!("vim_footer_normal", normal);

    press(&mut state, ch('i'));
    let insert = render_snapshot(&mut state, 80, 8);
    assert!(insert.lines().last().unwrap().contains("INSERT"));
    insta::assert_snapshot!("vim_footer_insert", insert);

    press(&mut state, esc());
    press(&mut state, ch('v'));
    let visual = render_snapshot(&mut state, 80, 8);
    assert!(visual.lines().last().unwrap().contains("VISUAL"));
    insta::assert_snapshot!("vim_footer_visual", visual);
}

#[test]
fn vim_mode_label_handles_tiny_widths() {
    let mut state = vim_state();
    for (width, height) in [(20, 6), (8, 4), (4, 3), (2, 2), (1, 1)] {
        let text = render_snapshot(&mut state, width, height);
        assert!(
            text.lines()
                .all(|line| display_width(line) <= width as usize)
        );
    }
}
