mod app_support;

use app_support::*;
use loom_app_client::{
    ExtensionStateLevel, ExtensionStateSnapshot, ExtensionStateStatus, SessionEvent,
};
use loom_tui::{AppState, Theme, display_width, render_frame};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

fn ext_state(
    extension: &str,
    key: &str,
    revision: u64,
    status: Option<ExtensionStateStatus>,
) -> ExtensionStateSnapshot {
    ExtensionStateSnapshot {
        extension: extension.to_string(),
        key: key.to_string(),
        revision,
        value: json!({}),
        status,
    }
}

fn status(text: &str, level: ExtensionStateLevel) -> ExtensionStateStatus {
    ExtensionStateStatus {
        text: text.to_string(),
        level,
    }
}

fn render_lines(state: &mut AppState, width: u16, height: u16, theme: &Theme) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, theme))
        .expect("draw frame");
    let buffer = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            let mut line = String::new();
            for x in 0..width {
                line.push_str(buffer[(x, y)].symbol());
            }
            let line = line.trim_end_matches(' ').to_string();
            assert!(
                display_width(&line) <= width as usize,
                "rendered line exceeds width {width}: {line:?}"
            );
            line
        })
        .collect()
}

fn render_footer(state: &mut AppState, width: u16, theme: &Theme) -> String {
    render_lines(state, width, 8, theme)
        .last()
        .cloned()
        .unwrap_or_default()
}

#[test]
fn footer_renders_only_status_entries_in_extension_key_order() {
    let mut snap = snapshot();
    snap.extension_states = vec![
        ext_state(
            "zeta",
            "goal",
            2,
            Some(status("active 2/5", ExtensionStateLevel::Success)),
        ),
        ext_state("middle", "hidden", 1, None),
        ext_state(
            "alpha",
            "lint",
            1,
            Some(status("3 warnings", ExtensionStateLevel::Warning)),
        ),
    ];
    let mut state = state_with(&snap);
    let theme = Theme::dark();
    let footer = render_footer(&mut state, 120, &theme);

    let lint = footer
        .find("lint: 3 warnings")
        .expect("lint status rendered");
    let goal = footer
        .find("goal: active 2/5")
        .expect("goal status rendered");
    assert!(
        lint < goal,
        "footer must be ordered by extension and key: {footer:?}"
    );
    assert!(!footer.contains("hidden"), "{footer:?}");
    assert!(!footer.contains("middle"), "{footer:?}");
}

#[test]
fn footer_updates_from_events_and_matches_default_when_no_status_is_set() {
    let theme = Theme::dark();
    let mut state = new_state();
    let baseline = render_lines(&mut state, 160, 8, &theme);

    state.handle_session_event(&event(
        11,
        SessionEvent::ExtensionState {
            extension: "loom-goal".to_string(),
            key: "goal".to_string(),
            revision: 1,
            value: json!({"status": "active"}),
            status: Some(status("active 2/5", ExtensionStateLevel::Success)),
        },
    ));
    let with_status = render_footer(&mut state, 160, &theme);
    assert!(with_status.contains("goal: active 2/5"), "{with_status:?}");

    // A newer state without a status clears the footer entry.
    state.handle_session_event(&event(
        12,
        SessionEvent::ExtensionState {
            extension: "loom-goal".to_string(),
            key: "goal".to_string(),
            revision: 2,
            value: json!({"status": "running"}),
            status: None,
        },
    ));
    assert_eq!(render_lines(&mut state, 160, 8, &theme), baseline);

    // Stale revision carrying a status must not resurrect the footer entry.
    state.handle_session_event(&event(
        13,
        SessionEvent::ExtensionState {
            extension: "loom-goal".to_string(),
            key: "goal".to_string(),
            revision: 1,
            value: json!({"status": "stale"}),
            status: Some(status("stale", ExtensionStateLevel::Error)),
        },
    ));
    assert_eq!(render_lines(&mut state, 160, 8, &theme), baseline);
}

#[test]
fn footer_sanitizes_and_truncates_extension_status_text() {
    let mut snap = snapshot();
    snap.extension_states = vec![ext_state(
        "loom-goal",
        "goal",
        1,
        Some(status(
            "active\nline\u{1b}[31mRED\u{202e}",
            ExtensionStateLevel::Warning,
        )),
    )];
    let mut state = state_with(&snap);
    let theme = Theme::dark();
    let footer = render_footer(&mut state, 160, &theme);
    assert!(
        footer.contains("goal: active lineRED"),
        "newlines must flatten and escapes/bidi must strip: {footer:?}"
    );
    assert!(!footer.contains('\u{1b}'));
    assert!(!footer.contains('\u{202e}'));

    let mut long = state_with(&snap);
    long.extension_states[0].status =
        Some(status(&"active ".repeat(40), ExtensionStateLevel::Warning));
    long.session_id = "s".to_string();
    long.info = loom_app_client::SessionInfo::default();
    long.ui_descriptors.clear();
    long.context = None;
    long.usage = None;
    for width in [10u16, 20, 30, 40] {
        let lines = render_lines(&mut long, width, 8, &theme);
        let footer = lines.last().expect("footer line");
        assert!(display_width(footer) <= width as usize);
    }
    let footer = render_footer(&mut long, 30, &theme);
    assert!(
        footer.contains("goal:") || footer.contains("goa"),
        "{footer:?}"
    );
    assert!(
        footer.ends_with('…'),
        "long status must be truncated: {footer:?}"
    );
}

#[test]
fn footer_styles_status_text_by_level() {
    let theme = Theme::dark();
    let cases = [
        (ExtensionStateLevel::Info, theme.footer.fg),
        (ExtensionStateLevel::Warning, theme.warning.fg),
        (ExtensionStateLevel::Error, theme.error.fg),
        (ExtensionStateLevel::Success, theme.success.fg),
    ];
    for (level, expected) in cases {
        let mut snap = snapshot();
        snap.extension_states = vec![ext_state(
            "loom-goal",
            "goal",
            1,
            Some(status("MARK", level)),
        )];
        let mut state = state_with(&snap);
        let mut terminal = Terminal::new(TestBackend::new(160, 8)).expect("test terminal");
        terminal
            .draw(|frame| render_frame(frame, &mut state, &theme))
            .expect("draw frame");
        let buffer = terminal.backend().buffer();
        let mut found = None;
        for x in 0..160u16 {
            if buffer[(x, 7)].symbol() == "M" {
                found = Some(buffer[(x, 7)].fg);
            }
        }
        assert_eq!(found, expected, "level {level:?} must use its theme style");
    }
}
