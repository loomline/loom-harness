mod common;
mod transcript_support;

use common::{assert_fits, assert_no_control, lines_to_text};
use loom_core::{Message, Role};
use loom_protocol::SnapshotMessage;
use loom_tui::{
    CellKind, GenericToolRenderer, RenderOptions, Theme, ToolRenderer, ToolRendererRegistry,
    Transcript,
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
        view: &loom_tui::ToolView<'_>,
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
        text.push_str(&format!("\n{definition}"));
    }
    if !body.is_empty() {
        text.push('\n');
        text.push_str(body);
    }
    Message::user(text)
}

fn snapshot_message(message: Message) -> SnapshotMessage {
    SnapshotMessage {
        entry_id: None,
        message,
    }
}

#[test]
fn snapshot_reconstructs_notification_cell_and_preserves_normal_user() {
    let messages = vec![
        Message::user("plain prompt"),
        notification_message(
            "completed",
            Some("child-1"),
            Some("definition: explore"),
            "findings: parser fixed",
        ),
    ];
    let transcript = Transcript::from_snapshot(&snapshot(messages));
    assert_eq!(transcript.cells().len(), 2);
    match transcript.cells()[0].kind() {
        CellKind::User { text, attachments } => {
            assert_eq!(text, "plain prompt");
            assert!(attachments.is_empty());
        }
        other => panic!("expected user cell, got {other:?}"),
    }
    match transcript.cells()[1].kind() {
        CellKind::SubagentNotification {
            kind,
            child_session_id,
            definition,
            text,
        } => {
            assert_eq!(kind, "completed");
            assert_eq!(child_session_id.as_deref(), Some("child-1"));
            assert_eq!(definition.as_deref(), Some("explore"));
            assert_eq!(text, "findings: parser fixed");
        }
        other => panic!("expected subagent notification cell, got {other:?}"),
    }
}

#[test]
fn notification_renders_dim_header_metadata_and_body_without_user_marker() {
    let theme = Theme::dark();
    let messages = vec![
        Message::user("plain prompt"),
        notification_message(
            "failed",
            Some("child-2"),
            Some("definition: reviewer"),
            "review stopped: timeout",
        ),
    ];
    let mut transcript = Transcript::from_snapshot(&snapshot(messages));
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

    let cells = transcript.cells();
    let user_lines = render_all_with(
        &mut Transcript::from_snapshot(&snapshot(vec![Message::user("plain prompt")])),
        80,
        &theme,
        RenderOptions::default(),
    );
    assert_eq!(cells.len(), 2);
    assert!(user_lines[0].spans[0].content.starts_with("› "));

    let mut notification_only = Transcript::from_snapshot(&snapshot(vec![notification_message(
        "failed",
        Some("child-2"),
        Some("definition: reviewer"),
        "review stopped: timeout",
    )]));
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
    for span in &header.spans {
        assert_eq!(span.style.fg, theme.dim.fg);
    }
}

#[test]
fn notification_body_and_metadata_wrap_and_sanitize_at_narrow_width() {
    let long_body = format!("start\u{1b}[31mred\u{1b}[0m {}", "word ".repeat(20));
    let message = notification_message(
        "completed\u{1b}[0m",
        Some("child-long-id-123"),
        Some("definition: a-very-long-definition-name"),
        &long_body,
    );
    let mut transcript = Transcript::from_snapshot(&snapshot(vec![message]));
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
    assert!(text.contains("a-very-long-definiti"), "{text}");
}

#[test]
fn live_message_start_and_end_produce_one_notification_cell() {
    let mut transcript = Transcript::new();
    let notification = notification_message(
        "completed",
        Some("child-live"),
        Some("definition: worker"),
        "live result",
    );
    assert!(!transcript.apply_event(&message_start("n1", Role::User)));
    assert!(transcript.apply_event(&message_end("n1", notification)));
    assert_eq!(transcript.cells().len(), 1);
    match transcript.cells()[0].kind() {
        CellKind::SubagentNotification {
            kind,
            child_session_id,
            definition,
            text,
        } => {
            assert_eq!(kind, "completed");
            assert_eq!(child_session_id.as_deref(), Some("child-live"));
            assert_eq!(definition.as_deref(), Some("worker"));
            assert_eq!(text, "live result");
        }
        other => panic!("expected notification cell, got {other:?}"),
    }

    // A later normal user message still becomes a normal user cell.
    assert!(!transcript.apply_event(&message_start("u2", Role::User)));
    assert!(transcript.apply_event(&message_end("u2", Message::user("next prompt"))));
    assert_eq!(transcript.cells().len(), 2);
    match transcript.cells()[1].kind() {
        CellKind::User { text, .. } => assert_eq!(text, "next prompt"),
        other => panic!("expected user cell, got {other:?}"),
    }
}

#[test]
fn notification_detection_requires_user_role_and_first_text_block_prefix() {
    // Notifications are user-role only.
    let assistant = Message::assistant_text("[subagent notification: completed]\nchild: x");
    let transcript = Transcript::from_snapshot(&snapshot(vec![assistant]));
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::Assistant { .. }
    ));

    // A user message with other text before the framing stays a normal user cell.
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&message_end(
        "u1",
        Message::user("prefix [subagent notification: completed]"),
    )));
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::User { .. }
    ));

    // Missing header details still parse with the body fallback.
    let bare = notification_message("started", None, None, "no metadata");
    let transcript = Transcript::from_snapshot(&snapshot(vec![bare]));
    match transcript.cells()[0].kind() {
        CellKind::SubagentNotification {
            kind,
            child_session_id,
            definition,
            text,
        } => {
            assert_eq!(kind, "started");
            assert_eq!(child_session_id, &None);
            assert_eq!(definition, &None);
            assert_eq!(text, "no metadata");
        }
        other => panic!("expected notification cell, got {other:?}"),
    }
}

#[test]
fn latest_child_session_id_prefers_newest_registered_output_or_notification() {
    let mut transcript = Transcript::from_snapshot(&snapshot(vec![
        Message::assistant(vec![tool_call("d1", "delegating", json!({"goal": "one"}))]),
        Message::tool_results(vec![tool_result(
            "d1",
            Some("delegating"),
            vec![text_block(
                "started\nsubagent session: child-delegating\nmore output",
            )],
            false,
        )]),
    ]));
    transcript.set_tool_renderers(session_marker_renderers());
    assert_eq!(
        transcript.latest_subagent_session_id().as_deref(),
        Some("child-delegating")
    );

    // A newer namespace-registered result with multiple session lines uses the
    // last line.
    assert!(transcript.apply_event(&tool_end(
        "d2",
        "team:run",
        loom_core::ToolResult::text(
            "subagent session: child-first\nsubagent session: child-second"
        ),
        false,
        None,
        None,
        None,
    )));
    // d2 has no matching call; it still creates a tool cell with output.
    assert_eq!(
        transcript.latest_subagent_session_id().as_deref(),
        Some("child-second")
    );

    // A newer notification overrides earlier tool output.
    assert!(transcript.apply_event(&message_end(
        "n1",
        notification_message("completed", Some("child-notified"), None, "done"),
    )));
    assert_eq!(
        transcript.latest_subagent_session_id().as_deref(),
        Some("child-notified")
    );

    // Notifications without a child field fall back to earlier references.
    assert!(transcript.apply_event(&message_end(
        "n2",
        notification_message("started", None, None, "no child"),
    )));
    assert_eq!(
        transcript.latest_subagent_session_id().as_deref(),
        Some("child-notified")
    );

    let empty = Transcript::new();
    assert_eq!(empty.latest_subagent_session_id(), None);
}

#[test]
fn history_reconstruction_matches_snapshot_notification_cells() {
    let messages = vec![
        snapshot_message(Message::user("child prompt")),
        snapshot_message(notification_message(
            "completed",
            Some("child-3"),
            Some("definition: worker"),
            "done",
        )),
    ];
    let transcript = Transcript::from_snapshot_messages(&messages);
    assert_eq!(transcript.cells().len(), 2);
    assert!(matches!(
        transcript.cells()[0].kind(),
        CellKind::User { .. }
    ));
    match transcript.cells()[1].kind() {
        CellKind::SubagentNotification {
            child_session_id, ..
        } => {
            assert_eq!(child_session_id.as_deref(), Some("child-3"));
        }
        other => panic!("expected notification cell, got {other:?}"),
    }
    assert_eq!(
        transcript.latest_subagent_session_id().as_deref(),
        Some("child-3")
    );
}

#[test]
fn notification_body_lines_starting_with_headers_stay_in_body() {
    for body in [
        "definition: body mentions a definition",
        "child: body mentions a child",
        "definition: body\nchild: still body text",
        "child: body text\ndefinition: still body",
    ] {
        // With both metadata headers, only the leading header lines are
        // consumed and body lines that look like headers stay intact.
        let framed = format!(
            "[subagent notification: completed]\nchild: child-1\ndefinition: worker\n{body}"
        );
        let transcript = Transcript::from_snapshot(&snapshot(vec![Message::user(framed)]));
        match transcript.cells()[0].kind() {
            CellKind::SubagentNotification {
                kind,
                child_session_id,
                definition,
                text,
            } => {
                assert_eq!(kind, "completed");
                assert_eq!(child_session_id.as_deref(), Some("child-1"));
                assert_eq!(definition.as_deref(), Some("worker"));
                assert_eq!(text, body);
            }
            other => panic!("expected notification cell, got {other:?}"),
        }

        // Without metadata headers, the first body line is not stolen for
        // metadata even when it starts with a header prefix.
        let bare = format!("[subagent notification: completed]\n{body}");
        let transcript = Transcript::from_snapshot(&snapshot(vec![Message::user(bare)]));
        match transcript.cells()[0].kind() {
            CellKind::SubagentNotification {
                kind,
                child_session_id,
                definition,
                text,
            } => {
                assert_eq!(kind, "completed");
                assert_eq!(child_session_id, &None);
                assert_eq!(definition, &None);
                assert_eq!(text, body);
            }
            other => panic!("expected notification cell, got {other:?}"),
        }
    }
}

fn single_notification_cell(text: &str) -> (String, Option<String>, Option<String>, String) {
    let transcript = Transcript::from_snapshot(&snapshot(vec![Message::user(text)]));
    assert_eq!(transcript.cells().len(), 1);
    match transcript.cells()[0].kind() {
        CellKind::SubagentNotification {
            kind,
            child_session_id,
            definition,
            text,
        } => (
            kind.clone(),
            child_session_id.clone(),
            definition.clone(),
            text.clone(),
        ),
        other => panic!("expected notification cell, got {other:?}"),
    }
}

#[test]
fn canonical_frame_preserves_whitespace_definition_and_header_like_body() {
    let framed = "[subagent notification: completed]\nchild: child-1\ndefinition: code reviewer\n\nfirst body line\ndefinition: body definition\nchild: body child";
    let (kind, child, definition, body) = single_notification_cell(framed);
    assert_eq!(kind, "completed");
    assert_eq!(child.as_deref(), Some("child-1"));
    assert_eq!(definition.as_deref(), Some("code reviewer"));
    assert_eq!(
        body,
        "first body line\ndefinition: body definition\nchild: body child"
    );

    // A canonical child frame without a definition keeps a body first line
    // starting with `definition:` intact.
    let no_definition =
        "[subagent notification: completed]\nchild: child-1\n\ndefinition: body token\nmore body";
    let (_, child, definition, body) = single_notification_cell(no_definition);
    assert_eq!(child.as_deref(), Some("child-1"));
    assert_eq!(definition, None);
    assert_eq!(body, "definition: body token\nmore body");

    // A canonical bare frame preserves body lines starting with headers.
    for body_token in ["definition: token\nmore", "child: token\nmore"] {
        let bare = format!("[subagent notification: completed]\n\n{body_token}");
        let (kind, child, definition, body) = single_notification_cell(&bare);
        assert_eq!(kind, "completed");
        assert_eq!(child, None);
        assert_eq!(definition, None);
        assert_eq!(body, body_token);
    }
}

#[test]
fn legacy_frame_preserves_header_like_body_prose() {
    // Bare frames: a single body line resembling a header is body, not metadata.
    let (_, child, definition, body) =
        single_notification_cell("[subagent notification: completed]\nchild: token");
    assert!(child.is_none() && definition.is_none());
    assert_eq!(body, "child: token");

    let (_, child, definition, body) =
        single_notification_cell("[subagent notification: completed]\ndefinition: token");
    assert!(child.is_none() && definition.is_none());
    assert_eq!(body, "definition: token");

    // A legacy child frame whose body begins with a definition-like line keeps
    // that line in the body when no body line follows it.
    let (_, child, definition, body) = single_notification_cell(
        "[subagent notification: completed]\nchild: child-1\ndefinition: body token",
    );
    assert_eq!(child.as_deref(), Some("child-1"));
    assert_eq!(definition, None);
    assert_eq!(body, "definition: body token");

    // Legacy definition headers accept interior whitespace when a body follows.
    let framed = "[subagent notification: completed]\nchild: child-1\ndefinition: code reviewer\ndefinition: body line\nmore";
    let (_, child, definition, body) = single_notification_cell(framed);
    assert_eq!(child.as_deref(), Some("child-1"));
    assert_eq!(definition.as_deref(), Some("code reviewer"));
    assert_eq!(body, "definition: body line\nmore");

    // A legacy child body line starting with `child:` stays in the body.
    let (_, child, definition, body) = single_notification_cell(
        "[subagent notification: completed]\nchild: child-1\nchild: body token\nmore",
    );
    assert_eq!(child.as_deref(), Some("child-1"));
    assert_eq!(definition, None);
    assert_eq!(body, "child: body token\nmore");
}

#[test]
fn malformed_header_without_bracket_preserves_body() {
    let framed = "[subagent notification: completed\nchild: child-1\nbody line";
    let (kind, child, definition, body) = single_notification_cell(framed);
    assert_eq!(kind, "completed");
    assert_eq!(child, None);
    assert_eq!(definition, None);
    assert_eq!(body, "child: child-1\nbody line");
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
    assert_eq!(transcript.latest_subagent_session_id(), None);

    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&tool_end(
        "b2",
        "worker",
        loom_core::ToolResult::text("subagent session: child-from-worker"),
        false,
        None,
        None,
        None,
    )));
    assert_eq!(transcript.latest_subagent_session_id(), None);

    // Even with renderers installed, an unregistered tool's output is ignored.
    transcript.set_tool_renderers(session_marker_renderers());
    assert_eq!(transcript.latest_subagent_session_id(), None);

    // A registered renderer's session line after unrelated output still wins.
    assert!(transcript.apply_event(&tool_end(
        "d1",
        "delegating",
        loom_core::ToolResult::text("subagent session: child-from-renderer"),
        false,
        None,
        None,
        None,
    )));
    assert_eq!(
        transcript.latest_subagent_session_id().as_deref(),
        Some("child-from-renderer")
    );
}
