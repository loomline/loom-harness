mod app_support;

use app_support::*;
use loom_app_client::{
    ContentBlock, ContextTrust, Message, MessageProvenance, Role, SessionEvent, ThemeDescriptor,
    ToolResult, ToolUpdate, UiRenderDescriptor, UiRenderKind,
};
use loom_tui::theme::{parse_color, resolve_theme_descriptor};
use loom_tui::{AppState, Theme, render_frame};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::Color;
use serde_json::json;

fn draw_buffer(
    state: &mut AppState,
    width: u16,
    height: u16,
    theme: &Theme,
) -> ratatui::buffer::Buffer {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, theme))
        .expect("draw frame");
    terminal.backend().buffer().clone()
}

fn buffer_text(buf: &ratatui::buffer::Buffer) -> String {
    let area = buf.area;
    (0..area.height)
        .map(|y| {
            let mut line = String::new();
            for x in 0..area.width {
                line.push_str(buf[(x, y)].symbol());
            }
            line.trim_end_matches(' ').to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn find_fg_for_substring(buf: &ratatui::buffer::Buffer, needle: &str) -> Option<Color> {
    let area = buf.area;
    for y in 0..area.height {
        let row: String = (0..area.width).map(|x| buf[(x, y)].symbol()).collect();
        if let Some(byte_idx) = row.find(needle) {
            let col = row[..byte_idx].chars().count() as u16;
            if col < area.width {
                return Some(buf[(col, y)].fg);
            }
        }
    }
    None
}

#[test]
fn tool_render_descriptor_preserves_tool_chrome_and_shows_title_label_accent() {
    let mut snap = snapshot();
    snap.ui_render_descriptors = vec![UiRenderDescriptor {
        extension: "ext".to_string(),
        kind: UiRenderKind::Tool,
        custom_type: "weather".to_string(),
        fallback_text: "NYC: 72F sunny".to_string(),
        title: Some("WeatherCard".to_string()),
        label: Some("ext-label".to_string()),
        accent: Some("#ff8800".to_string()),
        structured_content: Some(json!({"temp": 72})),
        slots: None,
        group_key: None,
        group_label: None,
    }];
    let mut state = state_with(&snap);
    state.options.tools_expanded = true;

    state.handle_session_event(&event(
        11,
        SessionEvent::ToolStart {
            tool_call_id: "c1".to_string(),
            tool_name: "weather".to_string(),
            arguments: json!({"city": "NYC"}),
        },
    ));
    state.handle_session_event(&event(
        11,
        SessionEvent::ToolUpdate {
            tool_call_id: "c1".to_string(),
            tool_name: "weather".to_string(),
            update: ToolUpdate::Progress {
                data: json!("fetching forecast"),
            },
        },
    ));
    let theme = Theme::dark();
    let running_buf = draw_buffer(&mut state, 100, 14, &theme);
    let running_text = buffer_text(&running_buf);
    assert!(
        running_text.contains('⠋'),
        "running marker lost: {running_text}"
    );
    assert!(
        running_text.contains("fetching forecast"),
        "progress lost: {running_text}"
    );
    assert!(
        running_text.contains("WeatherCard"),
        "descriptor title missing: {running_text}"
    );
    assert!(
        running_text.contains("ext-label"),
        "descriptor label missing: {running_text}"
    );
    assert!(
        running_text.contains("NYC: 72F sunny"),
        "descriptor fallback missing: {running_text}"
    );

    state.handle_session_event(&event(
        12,
        SessionEvent::ToolEnd {
            tool_call_id: "c1".to_string(),
            tool_name: "weather".to_string(),
            result: ToolResult::text("raw body output"),
            is_error: false,
            error: None,
            duration_ms: Some(420),
            truncated: None,
        },
    ));
    let done_buf = draw_buffer(&mut state, 100, 16, &theme);
    let done_text = buffer_text(&done_buf);
    assert!(done_text.contains('✓'), "done marker lost: {done_text}");
    assert!(done_text.contains("420 ms"), "duration lost: {done_text}");
    assert!(
        done_text.contains("raw body output"),
        "expanded output lost: {done_text}"
    );
    assert!(done_text.contains("WeatherCard"), "{done_text}");
    assert!(done_text.contains("ext-label"), "{done_text}");
    assert!(done_text.contains("NYC: 72F sunny"), "{done_text}");
    assert_eq!(
        find_fg_for_substring(&done_buf, "WeatherCard"),
        Some(Color::Rgb(255, 136, 0)),
        "tool descriptor title must honor accent color"
    );

    state.handle_session_event(&event(
        13,
        SessionEvent::ToolStart {
            tool_call_id: "c2".to_string(),
            tool_name: "weather".to_string(),
            arguments: json!({"city": "LA"}),
        },
    ));
    state.handle_session_event(&event(
        14,
        SessionEvent::ToolEnd {
            tool_call_id: "c2".to_string(),
            tool_name: "weather".to_string(),
            result: ToolResult::error("boom"),
            is_error: true,
            error: None,
            duration_ms: Some(15),
            truncated: None,
        },
    ));
    let err_buf = draw_buffer(&mut state, 100, 22, &theme);
    let err_text = buffer_text(&err_buf);
    assert!(err_text.contains('✗'), "error marker lost: {err_text}");
    assert!(err_text.contains("boom"), "error output lost: {err_text}");
}

#[test]
fn rendered_message_cell_honors_accent_title_and_label() {
    let mut snap = snapshot();
    snap.ui_render_descriptors = vec![UiRenderDescriptor {
        extension: "ext".to_string(),
        kind: UiRenderKind::Message,
        custom_type: "summary".to_string(),
        fallback_text: "body line".to_string(),
        title: Some("SummaryTitle".to_string()),
        label: Some("plugin".to_string()),
        accent: Some("#00cc88".to_string()),
        structured_content: None,
        slots: None,
        group_key: None,
        group_label: None,
    }];
    snap.messages = vec![entry(
        "m1",
        Message::new(Role::User, vec![ContentBlock::custom("summary", json!({}))]).with_provenance(
            MessageProvenance {
                source: "extension:ext".to_string(),
                trust: ContextTrust::Trusted,
                kind: "custom".to_string(),
            },
        ),
    )];
    let mut state = state_with(&snap);
    let buf = draw_buffer(&mut state, 80, 12, &Theme::dark());
    let text = buffer_text(&buf);
    assert!(text.contains("SummaryTitle"), "{text}");
    assert!(text.contains("plugin"), "{text}");
    assert!(text.contains("body line"), "{text}");
    assert!(text.contains("┃"), "accent bar missing: {text}");
    assert_eq!(
        find_fg_for_substring(&buf, "SummaryTitle"),
        Some(Color::Rgb(0, 204, 136))
    );
}

#[test]
fn tool_descriptor_update_changing_only_title_or_accent_invalidates_cell() {
    let mut snap = snapshot();
    snap.ui_render_descriptors = vec![UiRenderDescriptor {
        extension: "ext".to_string(),
        kind: UiRenderKind::Tool,
        custom_type: "ping".to_string(),
        fallback_text: "same fallback".to_string(),
        title: Some("OldTitle".to_string()),
        label: None,
        accent: Some("#112233".to_string()),
        structured_content: None,
        slots: None,
        group_key: None,
        group_label: None,
    }];
    let mut state = state_with(&snap);
    state.handle_session_event(&event(
        11,
        SessionEvent::ToolStart {
            tool_call_id: "c1".to_string(),
            tool_name: "ping".to_string(),
            arguments: json!({}),
        },
    ));
    let theme = Theme::dark();
    let before = buffer_text(&draw_buffer(&mut state, 80, 12, &theme));
    assert!(before.contains("OldTitle"), "{before}");

    state.handle_session_event(&event(
        12,
        SessionEvent::UiDescriptors {
            descriptors: vec![],
            render_descriptors: vec![UiRenderDescriptor {
                extension: "ext".to_string(),
                kind: UiRenderKind::Tool,
                custom_type: "ping".to_string(),
                fallback_text: "same fallback".to_string(),
                title: Some("NewTitle".to_string()),
                label: None,
                accent: Some("#44aaee".to_string()),
                structured_content: None,
                slots: None,
                group_key: None,
                group_label: None,
            }],
        },
    ));
    let after_buf = draw_buffer(&mut state, 80, 12, &theme);
    let after = buffer_text(&after_buf);
    assert!(after.contains("NewTitle"), "{after}");
    assert!(!after.contains("OldTitle"), "{after}");
    assert_eq!(
        find_fg_for_substring(&after_buf, "NewTitle"),
        Some(Color::Rgb(68, 170, 238))
    );
}

#[test]
fn theme_descriptor_resolution_overrides_valid_colors_and_ignores_malformed_fields() {
    assert_eq!(parse_color("#ff8800"), Some(Color::Rgb(255, 136, 0)));
    assert_eq!(parse_color("#0f8"), Some(Color::Rgb(0, 255, 136)));
    assert_eq!(parse_color("Cyan"), Some(Color::Cyan));
    assert_eq!(parse_color("ansi:196"), Some(Color::Indexed(196)));
    assert_eq!(parse_color("#12345"), None);
    assert_eq!(parse_color("not-a-color"), None);

    let light = Theme::light();
    let parsed = Theme::from_descriptor_data(
        &json!({
            "base": "light",
            "accent": "#cc3300",
            "fg": "#111111",
            "bg": "#fafafa",
            "muted": "dark_gray",
            "error": "#aa0000",
            "warning": 42,
            "success": "not-valid",
            "border": "#cccccc",
            "surface": "#eeeeee"
        }),
        Theme::dark(),
    );
    assert_eq!(parsed.accent.fg, Some(Color::Rgb(204, 51, 0)));
    assert_eq!(parsed.base.fg, Some(Color::Rgb(17, 17, 17)));
    assert_eq!(parsed.base.bg, Some(Color::Rgb(250, 250, 250)));
    assert_eq!(parsed.dim.fg, Some(Color::DarkGray));
    assert_eq!(parsed.error.fg, Some(Color::Rgb(170, 0, 0)));
    assert_eq!(parsed.warning, light.warning);
    assert_eq!(parsed.success, light.success);
    assert_eq!(parsed.border.fg, Some(Color::Rgb(204, 204, 204)));
    assert_eq!(parsed.code_block.bg, Some(Color::Rgb(238, 238, 238)));
    assert_eq!(parsed.selection.bg, Some(Color::Rgb(238, 238, 238)));
}

#[test]
fn app_state_stores_snapshot_themes_and_applies_themes_changed_event() {
    let mut snap = snapshot();
    snap.themes = vec![ThemeDescriptor {
        name: "Ocean".to_string(),
        description: Some("Ocean dark".to_string()),
        data: json!({"base": "dark", "accent": "#38bdf8"}),
    }];
    let mut state = state_with(&snap);
    state.set_theme_name(Some("ocean".to_string()));
    assert_eq!(state.themes.len(), 1);
    assert_eq!(
        state.resolved_theme(Theme::dark()).accent.fg,
        Some(Color::Rgb(56, 189, 248))
    );

    state.handle_session_event(&event(
        10,
        SessionEvent::ThemesChanged {
            themes: vec![ThemeDescriptor {
                name: "OCEAN".to_string(),
                description: None,
                data: json!({"base": "dark", "accent": "#fb7185"}),
            }],
        },
    ));
    assert_eq!(
        state.resolved_theme(Theme::dark()).accent.fg,
        Some(Color::Rgb(251, 113, 133))
    );
    assert_eq!(
        resolve_theme_descriptor(Some("missing"), &state.themes, Theme::light()),
        Theme::light()
    );
}

#[test]
fn parse_color_rejects_non_ascii_hex_without_panicking() {
    assert_eq!(parse_color("#aébcd"), None);
    assert_eq!(parse_color("#ééé"), None);
    assert_eq!(parse_color("#éé"), None);
    assert_eq!(parse_color("#aé"), None);
}

#[test]
fn resolved_theme_ignores_non_object_descriptor_data() {
    for data in [json!([]), json!(null), json!("accent"), json!(42)] {
        let mut snap = snapshot();
        snap.themes = vec![ThemeDescriptor {
            name: "bad".to_string(),
            description: None,
            data,
        }];
        let mut state = state_with(&snap);
        state.set_theme_name(Some("bad".to_string()));
        assert_eq!(state.resolved_theme(Theme::dark()), Theme::dark());
        assert_eq!(state.resolved_theme(Theme::light()), Theme::light());
    }
}

#[test]
fn resolve_theme_descriptor_prefers_exact_match_before_case_insensitive() {
    let descriptors = vec![
        ThemeDescriptor {
            name: "Ocean".to_string(),
            description: None,
            data: json!({"accent": "#ff0000"}),
        },
        ThemeDescriptor {
            name: "ocean".to_string(),
            description: None,
            data: json!({"accent": "#00ff00"}),
        },
    ];
    assert_eq!(
        resolve_theme_descriptor(Some("ocean"), &descriptors, Theme::dark())
            .accent
            .fg,
        Some(Color::Rgb(0, 255, 0))
    );
    assert_eq!(
        resolve_theme_descriptor(Some("Ocean"), &descriptors, Theme::dark())
            .accent
            .fg,
        Some(Color::Rgb(255, 0, 0))
    );
    assert_eq!(
        resolve_theme_descriptor(Some("OCEAN"), &descriptors, Theme::dark())
            .accent
            .fg,
        Some(Color::Rgb(255, 0, 0))
    );
}
