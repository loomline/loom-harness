mod common;
mod transcript_support;

use common::{assert_fits, assert_no_control, lines_to_text};
use loom_app_client::{ContentBlock, Message, Role};
use loom_protocol::SnapshotMessage;
use loom_tui::{
    CellKind, GenericToolRenderer, RenderOptions, Theme, ToolRenderer, ToolRendererRegistry,
    ToolView, Transcript, TranscriptItem, TranscriptItemRenderer, TranscriptItemRendererRegistry,
};
use ratatui::text::Line;
use serde_json::json;
use std::sync::Arc;
use transcript_support::*;

struct SessionMarkerRenderer;

impl ToolRenderer for SessionMarkerRenderer {
    fn render_header(
        &self,
        name: &str,
        arguments: &serde_json::Value,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        GenericToolRenderer.render_header(name, arguments, theme, width)
    }

    fn render_output(
        &self,
        view: &ToolView<'_>,
        expanded: bool,
        theme: &Theme,
        width: usize,
    ) -> Vec<Line<'static>> {
        GenericToolRenderer.render_output(view, expanded, theme, width)
    }

    fn subagent_session_id(&self, _tool_name: &str, output: &str) -> Option<String> {
        output.lines().rev().find_map(|line| {
            line.trim()
                .strip_prefix("subagent session:")
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_string)
        })
    }
}

fn session_marker_renderers() -> ToolRendererRegistry {
    let mut registry = ToolRendererRegistry::new();
    registry.register("delegating", Arc::new(SessionMarkerRenderer));
    registry.register_namespace("team", Arc::new(SessionMarkerRenderer));
    registry
}

/// Test-side host classifier for framed notification messages. The frontend
/// itself carries no parsing rules; hosts return generic items.
struct TestNotificationRenderer;

impl TranscriptItemRenderer for TestNotificationRenderer {
    fn classify(&self, message: &Message) -> Option<TranscriptItem> {
        if message.role != Role::User {
            return None;
        }
        let text = message.content.iter().find_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })?;
        let rest = text.strip_prefix("[subagent notification: ")?;
        let (header, after) = match rest.split_once('\n') {
            Some((header, after)) => (header, Some(after)),
            None => (rest, None),
        };
        let kind = header.strip_suffix(']').unwrap_or(header).trim();
        let after = after.unwrap_or("");
        let (child, definition, body) = parse_meta(after);
        let mut meta = Vec::new();
        if let Some(child) = &child {
            meta.push(format!("child: {child}"));
        }
        if let Some(definition) = &definition {
            meta.push(format!("definition: {definition}"));
        }
        Some(TranscriptItem {
            custom_type: "notification".to_string(),
            header: format!("subagent notification: {kind}"),
            meta,
            text: body.to_string(),
            child_session_id: child,
        })
    }
}

fn parse_meta(after: &str) -> (Option<String>, Option<String>, &str) {
    let mut cursor = after;
    let mut child = None;
    let mut definition = None;
    if let Some((line, rest)) = cursor.split_once('\n')
        && let Some(value) = line.strip_prefix("child: ")
    {
        child = Some(value.trim().to_string());
        cursor = rest;
    }
    if let Some((line, rest)) = cursor.split_once('\n')
        && let Some(value) = line.strip_prefix("definition: ")
    {
        definition = Some(value.trim().to_string());
        cursor = rest;
    }
    let body = cursor.strip_prefix('\n').unwrap_or(cursor);
    (child, definition, body)
}

fn item_renderers() -> TranscriptItemRendererRegistry {
    TranscriptItemRendererRegistry::new().with_renderer(Arc::new(TestNotificationRenderer))
}

fn notification_message(
    kind: &str,
    child: Option<&str>,
    definition: Option<&str>,
    body: &str,
) -> Message {
    let mut text = format!("[subagent notification: {kind}]");
    if let Some(child) = child {
        text.push_str(&format!("\nchild: {child}"));
    }
    if let Some(definition) = definition {
        text.push_str(&format!("\ndefinition: {definition}"));
    }
    if !body.is_empty() {
        text.push_str(&format!("\n\n{body}"));
    }
    Message::user(text)
}

fn snapshot_message(message: Message) -> SnapshotMessage {
    SnapshotMessage {
        entry_id: None,
        message,
    }
}

fn classified(messages: Vec<Message>) -> Transcript {
    Transcript::from_snapshot_with_item_renderers(&snapshot(messages), item_renderers())
}

#[test]
fn snapshot_reconstructs_custom_item_and_preserves_normal_user() {
    let messages = vec![
        Message::user("plain prompt"),
        notification_message(
            "completed",
            Some("child-1"),
            Some("explore"),
            "findings: parser fixed",
        ),
    ];
    let transcript = classified(messages);
    assert_eq!(transcript.cells().len(), 2);
    match transcript.cells()[0].kind() {
        CellKind::User { text, attachments } => {
            assert_eq!(text, "plain prompt");
            assert!(attachments.is_empty());
        }
        other => panic!("expected user cell, got {other:?}"),
    }
    match transcript.cells()[1].kind() {
        CellKind::CustomItem {
            custom_type,
            header,
            meta,
            text,
            child_session_id,
        } => {
            assert_eq!(custom_type, "notification");
            assert_eq!(header, "subagent notification: completed");
            assert_eq!(
                meta,
                &vec![
                    "child: child-1".to_string(),
                    "definition: explore".to_string()
                ]
            );
            assert_eq!(text, "findings: parser fixed");
            assert_eq!(child_session_id.as_deref(), Some("child-1"));
        }
        other => panic!("expected custom item cell, got {other:?}"),
    }
}

#[test]
fn framing_without_host_renderer_stays_an_ordinary_user_message() {
    let transcript = Transcript::from_snapshot(&snapshot(vec![notification_message(
        "completed",
        Some("child-1"),
        None,
        "done",
    )]));
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::User { .. }
    ));
}

#[test]
fn custom_item_renders_dim_header_metadata_and_body_without_user_marker() {
    let theme = Theme::dark();
    let messages = vec![
        Message::user("plain prompt"),
        notification_message(
            "failed",
            Some("child-2"),
            Some("reviewer"),
            "review stopped: timeout",
        ),
    ];
    let mut transcript = classified(messages);
    let lines = render_all_with(&mut transcript, 80, &theme, RenderOptions::default());
    let text = lines_to_text(&lines);
    assert!(text.contains("› plain prompt"), "{text}");
    assert!(
        text.contains("── subagent notification: failed ──"),
        "{text}"
    );
    assert!(text.contains("child: child-2"), "{text}");
    assert!(text.contains("definition: reviewer"), "{text}");
    assert!(text.contains("review stopped: timeout"), "{text}");
    assert_eq!(transcript.cells().len(), 2);

    let mut notification_only = classified(vec![notification_message(
        "failed",
        Some("child-2"),
        Some("reviewer"),
        "review stopped: timeout",
    )]);
    let notification_lines =
        render_all_with(&mut notification_only, 80, &theme, RenderOptions::default());
    let notification_text = lines_to_text(&notification_lines);
    assert!(
        !notification_text
            .lines()
            .any(|line| line.trim_start().starts_with('›') || line.trim_start().starts_with('>')),
        "{notification_text}"
    );
    let header = &notification_lines[0];
    assert_eq!(header.style.fg, theme.dim.fg);
}

#[test]
fn custom_item_body_and_metadata_wrap_and_sanitize_at_narrow_width() {
    let long_body = format!("start\u{1b}[31mred\u{1b}[0m {}", "word ".repeat(20));
    let message = notification_message(
        "completed\u{1b}[0m",
        Some("child-long-id-123"),
        Some("a-very-long-definition-name"),
        &long_body,
    );
    let mut transcript = classified(vec![message]);
    let lines = render_all_with(
        &mut transcript,
        20,
        &Theme::dark(),
        RenderOptions::default(),
    );
    assert_fits(&lines, 20);
    assert_no_control(&lines);
    let text = lines_to_text(&lines);
    assert!(text.contains("subagent"), "{text}");
    assert!(text.contains("notification:"), "{text}");
    assert!(text.contains("startred"), "{text}");
    assert!(text.contains("child-long-id-123"), "{text}");
}

#[test]
fn live_message_end_classifies_through_host_renderer() {
    let mut transcript = Transcript::new();
    transcript.set_item_renderers(item_renderers());
    let notification = notification_message(
        "completed",
        Some("child-live"),
        Some("worker"),
        "live result",
    );
    assert!(!transcript.apply_event(&message_start("n1", Role::User)));
    assert!(transcript.apply_event(&message_end("n1", notification)));
    assert_eq!(transcript.cells().len(), 1);
    match transcript.cells()[0].kind() {
        CellKind::CustomItem {
            header,
            child_session_id,
            text,
            ..
        } => {
            assert_eq!(header, "subagent notification: completed");
            assert_eq!(child_session_id.as_deref(), Some("child-live"));
            assert_eq!(text, "live result");
        }
        other => panic!("expected custom item cell, got {other:?}"),
    }

    assert!(!transcript.apply_event(&message_start("u2", Role::User)));
    assert!(transcript.apply_event(&message_end("u2", Message::user("next prompt"))));
    assert_eq!(transcript.cells().len(), 2);
    match transcript.cells()[1].kind() {
        CellKind::User { text, .. } => assert_eq!(text, "next prompt"),
        other => panic!("expected user cell, got {other:?}"),
    }
}

#[test]
fn classification_requires_user_role_and_registered_renderer() {
    let assistant = Message::assistant_text("[subagent notification: completed]\nchild: x");
    let transcript = classified(vec![assistant]);
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::Assistant { .. }
    ));

    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&message_end(
        "u1",
        Message::user("prefix [subagent notification: completed]"),
    )));
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::User { .. }
    ));
}

#[test]
fn latest_child_session_id_prefers_newest_item_or_registered_tool_output() {
    let mut transcript = Transcript::from_snapshot_with_item_renderers(
        &snapshot(vec![
            Message::assistant(vec![tool_call("d1", "delegating", json!({"goal": "one"}))]),
            Message::tool_results(vec![tool_result(
                "d1",
                Some("delegating"),
                vec![text_block(
                    "started\nsubagent session: child-delegating\nmore output",
                )],
                false,
            )]),
        ]),
        item_renderers(),
    );
    transcript.set_tool_renderers(session_marker_renderers());
    assert_eq!(
        transcript.latest_child_session_id().as_deref(),
        Some("child-delegating")
    );

    assert!(transcript.apply_event(&message_end(
        "n1",
        notification_message("completed", Some("child-notified"), None, "done"),
    )));
    assert_eq!(
        transcript.latest_child_session_id().as_deref(),
        Some("child-notified")
    );

    let empty = Transcript::new();
    assert_eq!(empty.latest_child_session_id(), None);
}

#[test]
fn history_reconstruction_matches_snapshot_custom_items() {
    let messages = vec![
        snapshot_message(Message::user("child prompt")),
        snapshot_message(notification_message(
            "completed",
            Some("child-3"),
            None,
            "done",
        )),
    ];
    let transcript =
        Transcript::from_snapshot_messages_with_item_renderers(&messages, item_renderers());
    assert_eq!(transcript.cells().len(), 2);
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::User { .. }
    ));
    match transcript.cells()[1].kind() {
        CellKind::CustomItem {
            child_session_id, ..
        } => {
            assert_eq!(child_session_id.as_deref(), Some("child-3"));
        }
        other => panic!("expected custom item cell, got {other:?}"),
    }
}

#[test]
fn latest_child_session_id_ignores_non_registered_tool_output() {
    let transcript = Transcript::from_snapshot(&snapshot(vec![
        Message::assistant(vec![tool_call("b1", "plain_tool", json!({"query": "hi"}))]),
        Message::tool_results(vec![tool_result(
            "b1",
            Some("plain_tool"),
            vec![text_block("subagent session: child-from-plain")],
            false,
        )]),
    ]));
    assert_eq!(transcript.latest_child_session_id(), None);

    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&tool_end(
        "b2",
        "worker",
        loom_app_client::ToolResult::text("subagent session: child-from-worker"),
        false,
        None,
        None,
        None,
    )));
    assert_eq!(transcript.latest_child_session_id(), None);

    transcript.set_tool_renderers(session_marker_renderers());
    assert_eq!(transcript.latest_child_session_id(), None);

    assert!(transcript.apply_event(&tool_end(
        "d1",
        "delegating",
        loom_app_client::ToolResult::text("subagent session: child-from-renderer"),
        false,
        None,
        None,
        None,
    )));
    assert_eq!(
        transcript.latest_child_session_id().as_deref(),
        Some("child-from-renderer")
    );
}
