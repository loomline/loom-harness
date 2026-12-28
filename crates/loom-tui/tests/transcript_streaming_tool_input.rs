mod transcript_support;

use loom_app_client::{Message, Role, ToolResult};
use loom_protocol::{MessageDelta, SessionEvent};
use loom_tui::{CellKind, RenderOptions, Theme, ToolStatus, Transcript};
use serde_json::json;
use transcript_support::*;

#[test]
fn streaming_tool_call_deltas_show_progress_and_transition_without_duplicate() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&message_start("a1", Role::Assistant)));
    assert!(transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "a1".to_string(),
        delta: MessageDelta::ToolCallStart {
            index: 0,
            id: "call-stream".to_string(),
            name: "search".to_string(),
        },
    }));
    assert!(transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "a1".to_string(),
        delta: MessageDelta::ToolCallArgsDelta {
            index: 0,
            delta: "{\"query\":\"hello\"}".to_string(),
        },
    }));

    let theme = Theme::dark();
    let streaming_lines = render_all_with(&mut transcript, 80, &theme, RenderOptions::default());
    let streaming_text = streaming_lines
        .iter()
        .map(|line| {
            line.spans
                .iter()
                .map(|span| span.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(streaming_text.contains("search"), "{streaming_text}");
    assert!(streaming_text.contains("17 bytes"), "{streaming_text}");
    assert_eq!(
        transcript
            .cells()
            .iter()
            .filter(
                |c| matches!(c.kind(), CellKind::Tool { call_id, .. } if call_id == "call-stream")
            )
            .count(),
        1
    );

    // Oversized delta keeps byte count accurate while bounding stored preview text.
    let huge = "x".repeat(4096);
    assert!(transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "a1".to_string(),
        delta: MessageDelta::ToolCallArgsDelta {
            index: 0,
            delta: huge,
        },
    }));
    match transcript.cells()[1].kind() {
        CellKind::Tool {
            progress: Some(progress),
            ..
        } => {
            assert!(progress.contains("4113 bytes"), "{progress}");
            assert!(
                progress.len() < 300,
                "preview must stay bounded: {progress}"
            );
        }
        other => panic!("expected streaming tool cell, got {other:?}"),
    }

    // MessageEnd, ToolStart, and ToolEnd reuse the same cell without duplicating.
    let msg = Message::assistant(vec![tool_call(
        "call-stream",
        "search",
        json!({"query": "hello"}),
    )]);
    assert!(transcript.apply_event(&message_end("a1", msg)));
    assert!(transcript.apply_event(&tool_start(
        "call-stream",
        "search",
        json!({"query": "hello"})
    )));
    assert!(transcript.apply_event(&tool_end(
        "call-stream",
        "search",
        ToolResult::text("done"),
        false,
        None,
        Some(9),
        None,
    )));
    let tool_cells: Vec<_> = transcript
        .cells()
        .iter()
        .filter(|c| matches!(c.kind(), CellKind::Tool { call_id, .. } if call_id == "call-stream"))
        .collect();
    assert_eq!(tool_cells.len(), 1, "must not duplicate streamed tool cell");
    assert!(tool_cells[0].is_finalized());
    match tool_cells[0].kind() {
        CellKind::Tool {
            status,
            progress,
            output,
            ..
        } => {
            assert_eq!(*status, ToolStatus::Done);
            assert!(progress.is_none());
            assert_eq!(output, "done");
        }
        other => panic!("expected done tool cell, got {other:?}"),
    }

    // If MessageEnd omits a streamed tool call (aborted stream), finalize it instead of leaving it spinning.
    assert!(transcript.apply_event(&message_start("a2", Role::Assistant)));
    assert!(transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "a2".to_string(),
        delta: MessageDelta::ToolCallStart {
            index: 0,
            id: "call-aborted".to_string(),
            name: "fetch".to_string(),
        },
    }));
    assert!(transcript.apply_event(&message_end("a2", Message::assistant_text("cancelled"))));
    let aborted = transcript
        .cells()
        .iter()
        .find(|c| matches!(c.kind(), CellKind::Tool { call_id, .. } if call_id == "call-aborted"))
        .expect("aborted tool cell");
    assert!(aborted.is_finalized());
    match aborted.kind() {
        CellKind::Tool { progress, .. } => assert!(progress.is_none()),
        other => panic!("expected tool cell, got {other:?}"),
    }
}

#[test]
fn streaming_delta_ignores_out_of_bounds_block_indices() {
    let mut transcript = Transcript::new();
    assert!(!transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "a1".to_string(),
        delta: MessageDelta::ToolCallStart {
            index: 100_000,
            id: "call-huge".to_string(),
            name: "fetch".to_string(),
        },
    }));
    assert!(!transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "a1".to_string(),
        delta: MessageDelta::TextDelta {
            index: 100_000,
            delta: "boom".to_string(),
        },
    }));
    assert!(transcript.cells().is_empty());
}

#[test]
fn message_end_for_different_id_preserves_active_streamed_tool_cell() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&message_start("m1", Role::Assistant)));
    assert!(transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "m1".to_string(),
        delta: MessageDelta::ToolCallStart {
            index: 0,
            id: "call-m1".to_string(),
            name: "search".to_string(),
        },
    }));

    // An unrelated MessageEnd(m2) must not steal m1's active cell or finalize call-m1.
    assert!(transcript.apply_event(&message_end("m2", Message::assistant_text("other"))));
    let cell_m1 = transcript
        .cells()
        .iter()
        .find(|c| matches!(c.kind(), CellKind::Tool { call_id, .. } if call_id == "call-m1"))
        .expect("call-m1 cell");
    assert!(!cell_m1.is_finalized());
    match cell_m1.kind() {
        CellKind::Tool { status, .. } => assert_eq!(*status, ToolStatus::Running),
        other => panic!("expected running tool cell, got {other:?}"),
    }

    // When MessageEnd(m1) arrives, it reconciles call-m1 cleanly.
    assert!(transcript.apply_event(&message_end("m1", Message::assistant_text("aborted m1"))));
    let cell_m1 = transcript
        .cells()
        .iter()
        .find(|c| matches!(c.kind(), CellKind::Tool { call_id, .. } if call_id == "call-m1"))
        .expect("call-m1 cell");
    assert!(cell_m1.is_finalized());
    match cell_m1.kind() {
        CellKind::Tool {
            status, progress, ..
        } => {
            assert_eq!(*status, ToolStatus::Done);
            assert!(progress.is_none());
        }
        other => panic!("expected finalized tool cell, got {other:?}"),
    }
}

#[test]
fn descriptor_matched_message_end_reconciles_streamed_tool_calls() {
    use loom_app_client::{ContentBlock, ContextTrust, MessageProvenance};
    use loom_protocol::ui_descriptors::{UiRenderDescriptor, UiRenderKind};
    use std::collections::BTreeMap;

    let mut descriptors = BTreeMap::new();
    let desc = UiRenderDescriptor {
        extension: "ext".to_string(),
        kind: UiRenderKind::Message,
        custom_type: "summary_card".to_string(),
        fallback_text: "Summary card".to_string(),
        title: Some("Summary".to_string()),
        label: None,
        accent: None,
        structured_content: None,
        slots: None,
        group_key: None,
        group_label: None,
    };
    descriptors.insert(
        (
            "ext".to_string(),
            UiRenderKind::Message,
            "summary_card".to_string(),
        ),
        desc,
    );
    let mut transcript = Transcript::new();
    transcript.set_render_descriptors(descriptors);

    assert!(transcript.apply_event(&message_start("m1", Role::Assistant)));
    assert!(transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "m1".to_string(),
        delta: MessageDelta::ToolCallStart {
            index: 0,
            id: "call-desc".to_string(),
            name: "search".to_string(),
        },
    }));
    let mut msg = Message::assistant(vec![ContentBlock::Custom {
        kind: "summary_card".to_string(),
        data: json!({"ok": true}),
    }]);
    msg.provenance = Some(MessageProvenance {
        source: "extension:ext".to_string(),
        kind: "summary_card".to_string(),
        trust: ContextTrust::Trusted,
    });
    assert!(transcript.apply_event(&message_end("m1", msg)));

    let cell = transcript
        .cells()
        .iter()
        .find(|c| matches!(c.kind(), CellKind::Tool { call_id, .. } if call_id == "call-desc"))
        .expect("call-desc cell");
    assert!(cell.is_finalized());
    match cell.kind() {
        CellKind::Tool {
            status, progress, ..
        } => {
            assert_eq!(*status, ToolStatus::Done);
            assert!(progress.is_none());
        }
        other => panic!("expected finalized tool cell, got {other:?}"),
    }
}
