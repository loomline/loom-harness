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
