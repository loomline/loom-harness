mod app_support;

use app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{
    ClientEvent, ExtensionUiResolveResult, ExtensionUiShowParams, UiDocument, UiListItem, UiNode,
};
use loom_tui::{AppState, RpcOutcome, Theme, display_width, render_frame};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

const REQUEST: &str = "req-1";

fn show(request_id: &str, document: UiDocument) -> ClientEvent {
    ClientEvent::ExtensionUiShow(ExtensionUiShowParams {
        session_id: SESSION.to_string(),
        request_id: request_id.to_string(),
        extension: "demo-ext".to_string(),
        generation: 1,
        document,
    })
}

fn draw(state: &mut AppState, width: u16, height: u16, theme: &Theme) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, theme))
        .expect("draw frame");
    terminal
}

fn buffer_lines(terminal: &Terminal<TestBackend>, width: u16, height: u16) -> Vec<String> {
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

fn render_lines(state: &mut AppState, width: u16, height: u16) -> Vec<String> {
    let theme = Theme::dark();
    let terminal = draw(state, width, height, &theme);
    buffer_lines(&terminal, width, height)
}

fn render_snapshot(state: &mut AppState, width: u16, height: u16) -> String {
    render_lines(state, width, height).join("\n")
}

fn char_offset(line: &str, needle: &str) -> u16 {
    let byte = line.find(needle).expect("needle in line");
    line[..byte].chars().count() as u16
}

fn all_kinds_document() -> UiDocument {
    UiDocument {
        title: Some("Custom Panel".to_string()),
        body: vec![
            UiNode::Text {
                text: "Hello \u{1b}[31mred\u{1b}[0m".to_string(),
                link: Some("https://example.com/docs".to_string()),
            },
            UiNode::Row {
                children: vec![
                    UiNode::Confirm {
                        id: "alpha".to_string(),
                        label: "Alpha".to_string(),
                        default: Some(true),
                    },
                    UiNode::Confirm {
                        id: "beta".to_string(),
                        label: "Beta".to_string(),
                        default: None,
                    },
                ],
            },
            UiNode::Form {
                fields: vec![
                    UiNode::Select {
                        id: "color".to_string(),
                        label: "Color".to_string(),
                        options: vec!["red".into(), "green".into(), "blue".into()],
                        default: Some("green".to_string()),
                    },
                    UiNode::Input {
                        id: "name".to_string(),
                        label: "Name".to_string(),
                        placeholder: Some("type name".to_string()),
                        default: Some("Ada".to_string()),
                        secret: false,
                        multiline: false,
                    },
                ],
                submit_label: Some("Apply".to_string()),
            },
            UiNode::List {
                items: vec![UiListItem {
                    label: "First".to_string(),
                    detail: Some("detail one".to_string()),
                    link: Some("https://example.com".to_string()),
                }],
            },
            UiNode::Progress {
                label: Some("Loading".to_string()),
                current: 3,
                total: Some(4),
            },
        ],
        actions: Vec::new(),
    }
}

#[test]
fn renders_every_node_kind_and_focus_moves_between_controls() {
    let mut state = new_state();
    state.handle_client_event(show(REQUEST, all_kinds_document()));
    let theme = Theme::dark();

    let terminal = draw(&mut state, 80, 24, &theme);
    let lines = buffer_lines(&terminal, 80, 24);
    let text = lines.join("\n");
    assert!(text.contains("Custom Panel"), "{text}");
    assert!(text.contains("Hello red"), "{text}");
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(text.contains("https://example.com/docs"), "{text}");
    assert!(text.contains("› Alpha: [x]    Beta: [ ]"), "{text}");
    assert!(text.contains("  Color: ‹green›"), "{text}");
    assert!(text.contains("  Name:"), "{text}");
    assert!(text.contains("Ada"), "{text}");
    assert!(text.contains("[ Apply ]"), "{text}");
    assert!(text.contains("• First — detail one"), "{text}");
    assert!(text.contains("https://example.com"), "{text}");
    assert!(text.contains("Loading"), "{text}");
    assert!(text.contains("3/4"), "{text}");
    assert!(text.contains('█'), "{text}");
    assert!(text.contains('░'), "{text}");
    assert!(text.contains("Enter next/submit"), "{text}");
    assert!(!terminal.backend().cursor_visible());

    // The focused confirm row uses the selection style.
    let alpha_line = lines
        .iter()
        .position(|line| line.contains("Alpha: [x]"))
        .expect("alpha row");
    let alpha_col = char_offset(&lines[alpha_line], "Alpha");
    let cell = &terminal.backend().buffer()[(alpha_col, alpha_line as u16)];
    assert_eq!(cell.bg, theme.selection.bg.unwrap_or_default());

    // Tab moves focus: beta, color, name.
    press(&mut state, key(KeyCode::Tab));
    let text = render_snapshot(&mut state, 80, 24);
    assert!(text.contains("  Alpha: [x]"), "{text}");
    assert!(text.contains("› Beta: [ ]"), "{text}");
    press(&mut state, key(KeyCode::Tab));
    let text = render_snapshot(&mut state, 80, 24);
    assert!(text.contains("› Color: ‹green›"), "{text}");
    press(&mut state, key(KeyCode::Tab));
    let terminal = draw(&mut state, 80, 24, &theme);
    let lines = buffer_lines(&terminal, 80, 24);
    let text = lines.join("\n");
    assert!(text.contains("› Name:"), "{text}");
    assert!(terminal.backend().cursor_visible());
    let name_line = lines
        .iter()
        .position(|line| line.contains("› Name:"))
        .expect("name label");
    assert!(
        text.lines()
            .nth(name_line + 1)
            .unwrap_or_default()
            .contains("Ada")
    );

    type_text(&mut state, "!");
    let text = render_snapshot(&mut state, 80, 24);
    assert!(text.contains("Ada!"), "{text}");
    // Shift+Tab wraps back to the previous control.
    press(&mut state, key(KeyCode::BackTab));
    let text = render_snapshot(&mut state, 80, 24);
    assert!(text.contains("› Color: ‹green›"), "{text}");
}

#[test]
fn form_focus_editing_and_secret_masking() {
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: Some("Secret form".to_string()),
            body: vec![UiNode::Form {
                fields: vec![
                    UiNode::Input {
                        id: "token".to_string(),
                        label: "Token".to_string(),
                        placeholder: Some("paste token".to_string()),
                        default: Some("hunter2".to_string()),
                        secret: true,
                        multiline: false,
                    },
                    UiNode::Input {
                        id: "plain".to_string(),
                        label: "Plain".to_string(),
                        placeholder: Some("placeholder text".to_string()),
                        default: Some("visible".to_string()),
                        secret: false,
                        multiline: false,
                    },
                ],
                submit_label: Some("Send".to_string()),
            }],
            actions: Vec::new(),
        },
    ));
    let theme = Theme::dark();
    let terminal = draw(&mut state, 80, 16, &theme);
    let text = buffer_lines(&terminal, 80, 16).join("\n");
    assert!(text.contains("Secret form"), "{text}");
    assert!(text.contains("› Token:"), "{text}");
    assert!(text.contains("•••••••"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
    assert!(text.contains("visible"), "{text}");
    assert!(text.contains("[ Send ]"), "{text}");
    assert!(terminal.backend().cursor_visible());

    press(&mut state, key(KeyCode::Tab));
    let text = render_snapshot(&mut state, 80, 16);
    assert!(text.contains("› Plain:"), "{text}");
    assert!(!text.contains("hunter2"), "{text}");
    type_text(&mut state, "!");
    press(&mut state, key(KeyCode::Enter));
    // Submit waits for server confirmation; this test verifies rendering
    // stayed masked through focus changes and submit.
    assert!(state.modals.has_extension_ui(REQUEST));
    let text = render_snapshot(&mut state, 80, 16);
    assert!(!text.contains("hunter2"), "{text}");
    state.apply_rpc(RpcOutcome::ExtensionUiResolved {
        session_id: SESSION.to_string(),
        request_id: REQUEST.to_string(),
        result: Ok(ExtensionUiResolveResult {
            request_id: REQUEST.to_string(),
            resolved: true,
        }),
    });
    assert!(state.modals.is_empty());
}

#[test]
fn long_extension_ui_scrolls_with_modal_keys() {
    let items: Vec<UiListItem> = (1..=60)
        .map(|index| UiListItem {
            label: format!("row {index}"),
            detail: Some(format!("detail {index}")),
            link: None,
        })
        .collect();
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: Some("Long".to_string()),
            body: vec![UiNode::List { items }],
            actions: Vec::new(),
        },
    ));

    let text = render_snapshot(&mut state, 80, 12);
    assert!(text.contains("Long"), "{text}");
    assert!(text.contains("row 1 "), "{text}");
    assert!(!text.contains("row 60 "), "{text}");

    press(&mut state, key(KeyCode::PageDown));
    let text = render_snapshot(&mut state, 80, 12);
    assert!(!text.contains("row 1 "), "{text}");
    assert!(text.contains("row 11 "), "{text}");

    press(&mut state, key(KeyCode::End));
    let text = render_snapshot(&mut state, 80, 12);
    assert!(text.contains("row 60 "), "{text}");

    press(&mut state, key(KeyCode::Home));
    let text = render_snapshot(&mut state, 80, 12);
    assert!(text.contains("row 1 "), "{text}");
    assert!(!text.contains("row 60 "), "{text}");
}

#[test]
fn row_falls_back_to_vertical_layout_when_narrow() {
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: Some("Narrow".to_string()),
            body: vec![UiNode::Row {
                children: vec![
                    UiNode::Confirm {
                        id: "alpha".to_string(),
                        label: "Alpha long label".to_string(),
                        default: Some(true),
                    },
                    UiNode::Confirm {
                        id: "beta".to_string(),
                        label: "Beta long label".to_string(),
                        default: None,
                    },
                ],
            }],
            actions: Vec::new(),
        },
    ));
    let lines = render_lines(&mut state, 30, 12);
    let text = lines.join("\n");
    assert!(text.contains("Alpha long label"), "{text}");
    assert!(text.contains("Beta long label"), "{text}");
    let alpha = lines
        .iter()
        .position(|line| line.contains("Alpha long label"))
        .expect("alpha");
    let beta = lines
        .iter()
        .position(|line| line.contains("Beta long label"))
        .expect("beta");
    assert_ne!(alpha, beta);
}

#[test]
fn tiny_terminals_render_extension_ui_without_panicking() {
    let documents = vec![
        all_kinds_document(),
        UiDocument {
            title: None,
            body: vec![UiNode::Text {
                text: "long ".repeat(80),
                link: Some("https://example.com/very/long/path".to_string()),
            }],
            actions: Vec::new(),
        },
        UiDocument {
            title: Some("Form".to_string()),
            body: vec![UiNode::Form {
                fields: vec![
                    UiNode::Input {
                        id: "token".to_string(),
                        label: "Token".to_string(),
                        placeholder: Some("hidden".to_string()),
                        default: Some("secret".to_string()),
                        secret: true,
                        multiline: false,
                    },
                    UiNode::Input {
                        id: "notes".to_string(),
                        label: "Notes".to_string(),
                        placeholder: None,
                        default: None,
                        secret: false,
                        multiline: true,
                    },
                ],
                submit_label: Some("Submit".to_string()),
            }],
            actions: Vec::new(),
        },
    ];
    let sizes = [
        (1, 1),
        (2, 2),
        (3, 3),
        (4, 4),
        (6, 3),
        (10, 5),
        (20, 6),
        (40, 12),
    ];
    for (index, document) in documents.into_iter().enumerate() {
        for (width, height) in sizes {
            let mut state = new_state();
            state.handle_client_event(show(&format!("req-{index}"), document.clone()));
            let text = render_snapshot(&mut state, width, height);
            assert!(!text.contains('\u{1b}'), "{text:?}");
            assert!(display_width(text.lines().next().unwrap_or_default()) <= width as usize);
        }
    }
}

#[test]
fn modal_editor_cursor_navigation_matches_rendered_modal_width() {
    let theme = Theme::dark();

    // At viewport width 120, composer_width is 116 while modal_content_width is 76.
    // An 80-char single-line draft wraps to row 1 at width 76 (col 4), so pressing Up
    // must move the cursor back to row 0.
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: Some("Wrap check".to_string()),
            body: vec![UiNode::Input {
                id: "note".to_string(),
                label: "Note".to_string(),
                placeholder: None,
                default: None,
                secret: false,
                multiline: false,
            }],
            actions: Vec::new(),
        },
    ));
    let _ = draw(&mut state, 120, 24, &theme);
    type_text(&mut state, &"a".repeat(80));
    let before = draw(&mut state, 120, 24, &theme)
        .get_cursor_position()
        .expect("cursor before Up");
    press(&mut state, key(KeyCode::Up));
    let after = draw(&mut state, 120, 24, &theme)
        .get_cursor_position()
        .expect("cursor after Up");
    assert_eq!(
        after.y + 1,
        before.y,
        "expected Up to move cursor one wrapped row up at width 120 (before={before:?}, after={after:?})"
    );

    // Same check for AskUser modal at viewport width 40 (composer_width 36 vs modal content width 32).
    let mut ask_state = new_state();
    ask_state
        .modals
        .push(loom_tui::app::modal_for_interaction(&user_input(
            "ask-1",
            "enter text",
        )));
    let _ = draw(&mut ask_state, 40, 24, &theme);
    type_text(&mut ask_state, &"b".repeat(34));
    let before = draw(&mut ask_state, 40, 24, &theme)
        .get_cursor_position()
        .expect("ask cursor before Up");
    press(&mut ask_state, key(KeyCode::Up));
    let after = draw(&mut ask_state, 40, 24, &theme)
        .get_cursor_position()
        .expect("ask cursor after Up");
    assert_eq!(
        after.y + 1,
        before.y,
        "expected Up to move cursor one wrapped row up at width 40 (before={before:?}, after={after:?})"
    );
}

#[test]
fn tab_and_backtab_scroll_focused_extension_form_control_into_view() {
    let input_fields: Vec<UiNode> = (1..=12)
        .map(|index| UiNode::Input {
            id: format!("field_{index}"),
            label: format!("Field {index}"),
            placeholder: None,
            default: Some(format!("val-{index}")),
            secret: false,
            multiline: false,
        })
        .collect();
    let mut state = new_state();
    state.handle_client_event(show(
        REQUEST,
        UiDocument {
            title: Some("Tall form".to_string()),
            body: vec![UiNode::Form {
                fields: input_fields,
                submit_label: Some("Save".to_string()),
            }],
            actions: Vec::new(),
        },
    ));
    let theme = Theme::dark();

    let text = render_snapshot(&mut state, 80, 10);
    assert!(text.contains("› Field 1:"), "{text}");
    assert!(!text.contains("Field 12:"), "{text}");

    for _ in 0..11 {
        press(&mut state, key(KeyCode::Tab));
    }
    let terminal = draw(&mut state, 80, 10, &theme);
    let text = buffer_lines(&terminal, 80, 10).join("\n");
    assert!(
        text.contains("› Field 12:"),
        "expected Tab to scroll Field 12 into view:\n{text}"
    );
    assert!(
        terminal.backend().cursor_visible(),
        "expected cursor visible for focused Field 12:\n{text}"
    );

    // Manual PageUp after Tab scrolls up relative to the synced offset, not from 0.
    press(&mut state, key(KeyCode::PageUp));
    let after_page_up = render_snapshot(&mut state, 80, 10);
    assert!(!after_page_up.contains("› Field 12:"), "{after_page_up}");
    assert!(
        !after_page_up.contains("Field 1:"),
        "expected PageUp from bottom to land in the middle, not top:\n{after_page_up}"
    );

    // Wrapping Tab from Field 12 back to Field 1 scrolls back to the top.
    press(&mut state, key(KeyCode::Tab));
    let text = render_snapshot(&mut state, 80, 10);
    assert!(
        text.contains("› Field 1:"),
        "expected Tab wrap to scroll Field 1 into view:\n{text}"
    );

    // BackTab from Field 1 wraps to Field 12 and scrolls back to the bottom.
    press(&mut state, key(KeyCode::BackTab));
    let text = render_snapshot(&mut state, 80, 10);
    assert!(
        text.contains("› Field 12:"),
        "expected BackTab wrap to scroll Field 12 into view:\n{text}"
    );

    // Non-input controls (Confirm, no cursor) also scroll into view on Tab/BackTab.
    let confirm_fields: Vec<UiNode> = (1..=16)
        .map(|index| UiNode::Confirm {
            id: format!("opt_{index}"),
            label: format!("Option {index}"),
            default: Some(false),
        })
        .collect();
    let mut confirm_state = new_state();
    confirm_state.handle_client_event(show(
        "req-confirm",
        UiDocument {
            title: Some("Many toggles".to_string()),
            body: confirm_fields,
            actions: Vec::new(),
        },
    ));
    let text = render_snapshot(&mut confirm_state, 80, 10);
    assert!(text.contains("› Option 1:"), "{text}");
    assert!(!text.contains("Option 16:"), "{text}");

    for _ in 0..15 {
        press(&mut confirm_state, key(KeyCode::Tab));
    }
    let text = render_snapshot(&mut confirm_state, 80, 10);
    assert!(
        text.contains("› Option 16:"),
        "expected Tab to scroll Option 16 into view:\n{text}"
    );
}
