mod app_support;

use app_support::*;
use loom_app_client::{
    ClientEvent, SessionEvent, UiDescriptor, UiDescriptorLevel, UiDescriptorProgress,
    UiRenderDescriptor, UiRenderKind, UiSlot,
};
use loom_app_client::{ContentBlock, ContextTrust, Message, MessageProvenance, Role};
use loom_tui::{AppState, Theme, display_width, render_frame};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

fn descriptor(extension: &str, id: &str, slot: UiSlot, text: &str) -> UiDescriptor {
    UiDescriptor {
        extension: extension.to_string(),
        id: id.to_string(),
        slot,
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

fn render_descriptor(
    extension: &str,
    kind: UiRenderKind,
    custom_type: &str,
    fallback_text: &str,
) -> UiRenderDescriptor {
    UiRenderDescriptor {
        extension: extension.to_string(),
        kind,
        custom_type: custom_type.to_string(),
        fallback_text: fallback_text.to_string(),
        title: Some("Descriptor".to_string()),
        label: None,
        accent: None,
        structured_content: Some(json!({"rich": true})),
        slots: None,
        group_key: None,
        group_label: None,
    }
}

fn extension_message(source: &str, kind: &str, custom_type: &str) -> Message {
    Message::new(
        Role::User,
        vec![ContentBlock::custom(custom_type, json!({"rich": true}))],
    )
    .with_provenance(MessageProvenance {
        source: source.to_string(),
        trust: ContextTrust::Trusted,
        kind: kind.to_string(),
    })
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

#[test]
fn snapshot_hydrates_descriptors_and_replacement_event_swaps_them() {
    let mut snap = snapshot();
    snap.ui_descriptors = vec![
        descriptor("zeta", "goal", UiSlot::Footer, "zeta goal"),
        descriptor("alpha", "lint", UiSlot::Status, "alpha lint"),
    ];
    snap.ui_render_descriptors = vec![
        render_descriptor("ext", UiRenderKind::Message, "card", "card fallback"),
        render_descriptor("ext", UiRenderKind::Entry, "row", "row fallback"),
    ];
    let mut state = state_with(&snap);
    let keys: Vec<_> = state.ui_descriptors.keys().cloned().collect();
    assert_eq!(
        keys,
        vec![
            ("alpha".to_string(), "lint".to_string()),
            ("zeta".to_string(), "goal".to_string())
        ]
    );
    assert!(
        state
            .render_descriptor("ext", UiRenderKind::Message, "card")
            .is_some()
    );
    assert_eq!(
        state
            .descriptors_in_slot(UiSlot::Footer)
            .iter()
            .map(|d| d.text.as_str())
            .collect::<Vec<_>>(),
        vec!["zeta goal"]
    );

    state.handle_session_event(&event(
        11,
        SessionEvent::UiDescriptors {
            descriptors: vec![descriptor("ext", "toast", UiSlot::Toast, "saved")],
            render_descriptors: vec![],
        },
    ));
    assert_eq!(state.ui_descriptors.len(), 1);
    assert!(state.ui_render_descriptors.is_empty());
    assert!(
        state
            .ui_descriptors
            .contains_key(&("ext".to_string(), "toast".to_string()))
    );

    state.handle_client_event(ClientEvent::Disconnected(None));
    assert!(state.ui_descriptors.is_empty());
    assert!(state.ui_render_descriptors.is_empty());
}

#[test]
fn header_widget_footer_status_and_toast_render_plain_fallback_text() {
    let mut snap = snapshot();
    let mut header = descriptor("ext", "header", UiSlot::Header, "HEADER TEXT");
    header.level = Some(UiDescriptorLevel::Warning);
    let mut widget = descriptor("ext", "widget", UiSlot::Widget, "WIDGET TEXT");
    widget.title = Some("Widget".to_string());
    widget.progress = Some(UiDescriptorProgress {
        current: 2,
        total: Some(5),
    });
    let mut footer = descriptor("ext", "footer", UiSlot::Footer, "FOOTER TEXT");
    footer.level = Some(UiDescriptorLevel::Success);
    let status = descriptor("ext", "status", UiSlot::Status, "STATUS TEXT");
    let toast = descriptor("ext", "toast", UiSlot::Toast, "TOAST\u{1b}[31m TEXT");
    snap.ui_descriptors = vec![toast, status, footer, widget, header];
    let mut state = state_with(&snap);
    let theme = Theme::dark();
    let lines = render_lines(&mut state, 200, 12, &theme);
    assert!(
        lines[0].contains("HEADER TEXT"),
        "header row must render fallback text: {lines:?}"
    );
    assert!(
        lines[1].contains("Widget: WIDGET TEXT [███░░░░░] 2/5"),
        "widget row must render title, fallback text, and progress: {lines:?}"
    );
    let footer_line = lines.last().expect("footer line");
    assert!(
        footer_line.contains("FOOTER TEXT"),
        "footer descriptor rendered: {footer_line:?}"
    );
    assert!(
        !footer_line.contains("STATUS TEXT") && !footer_line.contains("TOAST TEXT"),
        "status and toast descriptors must not merge into the footer row: {footer_line:?}"
    );
    let status_row = lines
        .iter()
        .find(|line| line.contains("STATUS TEXT"))
        .unwrap_or_else(|| panic!("status descriptor rendered on its own row: {lines:?}"));
    let toast_row = lines
        .iter()
        .find(|line| line.contains("TOAST TEXT"))
        .unwrap_or_else(|| panic!("toast descriptor rendered on its own row: {lines:?}"));
    assert_ne!(status_row, toast_row);
    assert!(!status_row.contains('\u{1b}'), "{status_row:?}");
    assert!(!toast_row.contains('\u{1b}'), "{toast_row:?}");
}

#[test]
fn descriptor_slots_render_on_their_own_rows_in_extension_id_order() {
    let mut snap = snapshot();
    snap.ui_descriptors = vec![
        descriptor("zeta", "z", UiSlot::Footer, "zeta text"),
        descriptor("alpha", "b", UiSlot::Status, "alpha b"),
        descriptor("alpha", "a", UiSlot::Toast, "alpha a"),
    ];
    let mut state = state_with(&snap);
    let theme = Theme::dark();
    let lines = render_lines(&mut state, 160, 8, &theme);
    let footer = lines.last().expect("footer line");
    assert!(footer.contains("zeta text"), "{footer:?}");
    assert!(
        !footer.contains("alpha a") && !footer.contains("alpha b"),
        "only footer-slot descriptors render in the footer: {footer:?}"
    );
    let status = lines
        .iter()
        .find(|line| line.contains("alpha b"))
        .expect("status rendered");
    let toast = lines
        .iter()
        .find(|line| line.contains("alpha a"))
        .expect("toast rendered");
    assert!(!status.contains("alpha a"), "{status:?}");
    assert!(!toast.contains("alpha b"), "{toast:?}");
}

#[test]
fn message_and_entry_render_descriptors_prefer_plain_text_fallback() {
    let mut snap = snapshot();
    snap.ui_render_descriptors = vec![
        render_descriptor("ext", UiRenderKind::Message, "card", "card plain fallback"),
        render_descriptor("ext", UiRenderKind::Entry, "row", "entry plain fallback"),
        render_descriptor("ext", UiRenderKind::Message, "stale", "stale fallback"),
    ];
    snap.messages = vec![
        entry("m1", extension_message("extension:ext", "custom", "card")),
        entry(
            "e1",
            extension_message("extension:ext:entry", "custom", "row"),
        ),
        entry("u1", user_message("normal user text")),
    ];
    let mut state = state_with(&snap);
    let theme = Theme::dark();
    let lines = render_lines(&mut state, 100, 20, &theme);
    let joined = lines.join("\n");
    assert!(joined.contains("Descriptor"), "{joined:?}");
    assert!(joined.contains("card plain fallback"), "{joined:?}");
    assert!(joined.contains("entry plain fallback"), "{joined:?}");
    assert!(joined.contains("normal user text"), "{joined:?}");
    assert!(
        !joined.contains("rich"),
        "structured content must not be rendered as the fallback: {joined:?}"
    );
}

#[test]
fn replacement_render_descriptors_update_existing_cells() {
    let mut snap = snapshot();
    snap.ui_render_descriptors = vec![render_descriptor(
        "ext",
        UiRenderKind::Message,
        "card",
        "old fallback",
    )];
    snap.messages = vec![entry(
        "m1",
        extension_message("extension:ext", "custom", "card"),
    )];
    let mut state = state_with(&snap);
    assert!(render(&mut state).contains("old fallback"));
    state.handle_session_event(&event(
        11,
        SessionEvent::UiDescriptors {
            descriptors: vec![],
            render_descriptors: vec![render_descriptor(
                "ext",
                UiRenderKind::Message,
                "card",
                "new fallback",
            )],
        },
    ));
    let text = render(&mut state);
    assert!(text.contains("new fallback"), "{text:?}");
    assert!(!text.contains("old fallback"), "{text:?}");
}

#[test]
fn tool_render_descriptor_replaces_tool_rendering_with_fallback() {
    let mut snap = snapshot();
    snap.ui_render_descriptors = vec![render_descriptor(
        "ext",
        UiRenderKind::Tool,
        "goal_card",
        "tool fallback text",
    )];
    snap.messages = vec![
        entry(
            "m1",
            Message::new(
                Role::Assistant,
                vec![ContentBlock::tool_call(
                    "call-1",
                    "goal_card",
                    json!({"goal": "ship"}),
                )],
            ),
        ),
        entry(
            "m2",
            Message::tool_results(vec![ContentBlock::tool_result(
                "call-1",
                Some("goal_card".to_string()),
                vec![ContentBlock::text("raw tool output")],
                false,
            )]),
        ),
    ];
    let mut state = state_with(&snap);
    let theme = Theme::dark();
    let joined = render_lines(&mut state, 100, 12, &theme).join("\n");
    assert!(
        joined.contains("tool fallback text"),
        "tool descriptor fallback must be preferred: {joined:?}"
    );
}

#[test]
fn descriptor_detail_is_rendered_sanitized_in_slots() {
    let mut snap = snapshot();
    let mut widget = descriptor("ext", "widget", UiSlot::Widget, "Syncing");
    widget.title = Some("Status".to_string());
    widget.detail = Some("batch\u{1b}[31m 2 of 3".to_string());
    widget.progress = Some(UiDescriptorProgress {
        current: 2,
        total: Some(3),
    });
    let mut footer = descriptor("ext", "footer", UiSlot::Footer, "Mode");
    footer.detail = Some("read-only".to_string());
    snap.ui_descriptors = vec![widget, footer];

    let mut state = state_with(&snap);
    let theme = Theme::dark();
    let lines = render_lines(&mut state, 160, 10, &theme);
    let widget_row = lines
        .iter()
        .find(|line| line.contains("Syncing"))
        .expect("widget row");
    assert!(
        widget_row.contains("batch 2 of 3"),
        "expected sanitized detail in widget row: {widget_row:?}"
    );
    assert!(
        !widget_row.contains('\u{1b}'),
        "ANSI escape must be sanitized from detail: {widget_row:?}"
    );
    let footer_row = lines.last().expect("footer row");
    assert!(
        footer_row.contains("read-only"),
        "expected detail in footer row: {footer_row:?}"
    );
}
