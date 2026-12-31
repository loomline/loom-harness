mod common;
mod transcript_support;

use common::lines_to_text;
use loom_app_client::{
    CompactionOutcome, CompactionTrigger, ErrorKind, LoomError, MediaKind, Message, RetryOutcome,
    Role, ToolResult,
};
use loom_protocol::{MessageDelta, SessionEvent, SessionInfo, ToolUpdate};
use loom_tui::{
    AssistantPart, CellKind, NoticeLevel, RenderOptions, Theme, ToolStatus, Transcript,
};
use serde_json::json;
use transcript_support::*;

#[test]
fn snapshot_reconstructs_cells_in_order() {
    let messages = vec![
        Message::system("ignored instructions"),
        Message::new(
            Role::User,
            vec![
                text_block("hello"),
                media(MediaKind::Image, Some("shot.png")),
                media(MediaKind::Audio, None),
            ],
        ),
        Message::assistant(vec![
            thinking_block("plan"),
            text_block("**answer**"),
            tool_call("c1", "bash", bash_args("ls")),
            tool_call("c2", "read", json!({"path": "a.rs"})),
        ]),
        Message::tool_results(vec![
            tool_result("c1", Some("bash"), vec![text_block("out1")], false),
            tool_result(
                "c2",
                Some("read"),
                vec![text_block("err2"), media(MediaKind::Image, Some("x.png"))],
                true,
            ),
        ]),
    ];
    let mut sn = snapshot(messages);
    sn.status = loom_app_client::SessionStatus::Running;
    let transcript = Transcript::from_snapshot(&sn);
    assert_eq!(transcript.cells().len(), 4);

    match transcript.cells()[0].kind() {
        CellKind::User { text, attachments } => {
            assert_eq!(text, "hello");
            assert_eq!(attachments, &["[image: shot.png]", "[media: audio]"]);
        }
        other => panic!("unexpected first cell: {other:?}"),
    }
    match transcript.cells()[1].kind() {
        CellKind::Assistant { parts, .. } => {
            assert_eq!(
                parts,
                &[
                    AssistantPart::Thinking("plan".to_string()),
                    AssistantPart::Text("**answer**".to_string()),
                ]
            );
        }
        other => panic!("unexpected assistant cell: {other:?}"),
    }
    match transcript.cells()[2].kind() {
        CellKind::Tool {
            call_id,
            name,
            arguments,
            output,
            progress,
            status,
            is_error,
            error_kind: _,
            duration_ms,
            truncated,
            structured_output: _,
            render_text: _,
            started_at: _,
            live_output: _,
        } => {
            assert_eq!(call_id, "c1");
            assert_eq!(name, "bash");
            assert_eq!(arguments, &bash_args("ls"));
            assert_eq!(output, "out1");
            assert_eq!(progress, &None);
            assert_eq!(*status, ToolStatus::Done);
            assert!(!is_error);
            assert_eq!(*duration_ms, None);
            assert!(truncated.is_none());
        }
        other => panic!("unexpected tool cell: {other:?}"),
    }
    match transcript.cells()[3].kind() {
        CellKind::Tool {
            call_id,
            output,
            status,
            is_error,
            arguments,
            ..
        } => {
            assert_eq!(call_id, "c2");
            assert_eq!(output, "err2\n[image: x.png]");
            assert_eq!(*status, ToolStatus::Done);
            assert!(is_error);
            assert_eq!(arguments, &json!({"path": "a.rs"}));
        }
        other => panic!("unexpected tool cell: {other:?}"),
    }
}

#[test]
fn snapshot_missing_tool_result_appends_named_tool_cell() {
    let messages = vec![Message::tool_results(vec![tool_result(
        "missing",
        None,
        vec![text_block("oops")],
        true,
    )])];
    let mut transcript = Transcript::from_snapshot(&snapshot(messages));
    assert_eq!(transcript.cells().len(), 1);
    match transcript.cells()[0].kind() {
        CellKind::Tool {
            call_id,
            name,
            arguments,
            output,
            status,
            is_error,
            ..
        } => {
            assert_eq!(call_id, "missing");
            assert_eq!(name, "tool");
            assert_eq!(arguments, &serde_json::Value::Null);
            assert_eq!(output, "oops");
            assert_eq!(*status, ToolStatus::Done);
            assert!(is_error);
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    // Finalized orphan results ignore late output deltas, but remain indexed
    // so an explicit tool_start reuses the existing cell instead of duplicating.
    let orphan_id = transcript.cells()[0].id();
    assert!(!transcript.apply_event(&stdout_update("missing", " more")));
    assert!(!transcript.apply_event(&stderr_update("missing", " err")));
    assert!(transcript.cells()[0].is_finalized());
    match transcript.cells()[0].kind() {
        CellKind::Tool { output, status, .. } => {
            assert_eq!(output, "oops");
            assert_eq!(*status, ToolStatus::Done);
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    assert!(transcript.apply_event(&tool_start("missing", "bash", bash_args("ls"))));
    assert_eq!(transcript.cells().len(), 1);
    assert_eq!(transcript.cells()[0].id(), orphan_id);
}

#[test]
fn snapshot_handles_summaries_media_placeholders_and_running_tools() {
    let messages = vec![
        Message::user("[compaction summary]\n# Plan\nbody"),
        Message::user("[branch summary]\nold branch"),
        Message::user("plain"),
        Message::assistant(vec![
            tool_call("c1", "bash", bash_args("echo")),
            tool_call("c2", "read", json!({"path": "x"})),
        ]),
    ];
    let mut sn = snapshot(messages);
    sn.status = loom_app_client::SessionStatus::Running;
    let transcript = Transcript::from_snapshot(&sn);
    assert_eq!(transcript.cells().len(), 6);
    match transcript.cells()[0].kind() {
        CellKind::CompactionSummary { text, .. } => assert_eq!(text, "# Plan\nbody"),
        other => panic!("unexpected cell: {other:?}"),
    }
    match transcript.cells()[1].kind() {
        CellKind::BranchSummary { text, .. } => assert_eq!(text, "old branch"),
        other => panic!("unexpected cell: {other:?}"),
    }
    match transcript.cells()[2].kind() {
        CellKind::User { text, attachments } => {
            assert_eq!(text, "plain");
            assert!(attachments.is_empty());
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    match transcript.cells()[4].kind() {
        CellKind::Tool {
            call_id, status, ..
        } => {
            assert_eq!(call_id, "c1");
            assert_eq!(*status, ToolStatus::Running);
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    match transcript.cells()[5].kind() {
        CellKind::Tool { call_id, .. } => assert_eq!(call_id, "c2"),
        other => panic!("unexpected cell: {other:?}"),
    }

    let media_only = Transcript::from_snapshot(&snapshot(vec![Message::new(
        Role::User,
        vec![
            media(MediaKind::Image, None),
            media(MediaKind::Video, Some("clip")),
            media(MediaKind::File, None),
        ],
    )]));
    match media_only.cells()[0].kind() {
        CellKind::User { text, attachments } => {
            assert!(text.is_empty());
            assert_eq!(attachments, &["[image]", "[media: video]", "[media: file]"]);
        }
        other => panic!("unexpected cell: {other:?}"),
    }
}

#[test]
fn streaming_deltas_build_parts_and_message_end_finalizes() {
    let mut transcript = Transcript::new();
    assert!(!transcript.apply_event(&message_start("u1", Role::User)));
    assert!(!transcript.apply_event(&message_start("t1", Role::Tool)));
    assert!(transcript.apply_event(&message_start("a1", Role::Assistant)));
    assert!(transcript.apply_event(&thinking_delta("a1", 0, "think ")));
    assert!(transcript.apply_event(&thinking_delta("a1", 0, "more")));
    assert!(transcript.apply_event(&text_delta("a1", 1, "hello ")));
    assert!(transcript.apply_event(&text_delta("a1", 1, "world")));
    // Out-of-order index skips empty slots.
    assert!(transcript.apply_event(&text_delta("a1", 3, "late")));

    let ignored = [
        SessionEvent::MessageDelta {
            message_id: "a1".to_string(),
            delta: MessageDelta::ThinkingSignatureDelta {
                index: 0,
                delta: "sig".to_string(),
            },
        },
        SessionEvent::MessageDelta {
            message_id: "a1".to_string(),
            delta: MessageDelta::BlockEnd { index: 1 },
        },
    ];
    for event in &ignored {
        assert!(!transcript.apply_event(event));
    }

    assert!(transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "a1".to_string(),
        delta: MessageDelta::ToolCallStart {
            index: 2,
            id: "c1".to_string(),
            name: "bash".to_string(),
        },
    }));
    assert!(transcript.apply_event(&SessionEvent::MessageDelta {
        message_id: "a1".to_string(),
        delta: MessageDelta::ToolCallArgsDelta {
            index: 2,
            delta: "{}".to_string(),
        },
    }));

    assert_eq!(transcript.cells().len(), 2);
    let revision = transcript.cells()[0].revision();
    assert!(revision >= 5);
    match transcript.cells()[0].kind() {
        CellKind::Assistant { parts, .. } => {
            assert_eq!(
                parts,
                &[
                    AssistantPart::Thinking("think more".to_string()),
                    AssistantPart::Text("hello world".to_string()),
                    AssistantPart::Text("late".to_string()),
                ]
            );
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    assert!(matches!(
        transcript.cells()[1].kind(),
        CellKind::Tool {
            call_id,
            name,
            status: ToolStatus::Running,
            progress: Some(progress),
            ..
        } if call_id == "c1" && name == "bash" && progress.contains("2 bytes")
    ));

    let final_message = Message::assistant(vec![
        thinking_block("final think"),
        text_block("final text"),
        tool_call("c1", "bash", bash_args("ls")),
    ]);
    assert!(transcript.apply_event(&message_end("a1", final_message)));
    assert_eq!(transcript.cells().len(), 2);
    assert!(transcript.cells()[0].revision() > revision);
    match transcript.cells()[0].kind() {
        CellKind::Assistant { parts, .. } => assert_eq!(
            parts,
            &[
                AssistantPart::Thinking("final think".to_string()),
                AssistantPart::Text("final text".to_string()),
            ]
        ),
        other => panic!("unexpected cell: {other:?}"),
    }
}

#[test]
fn delta_at_same_index_replaces_other_block_kind() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&text_delta("m", 0, "abc")));
    assert!(transcript.apply_event(&thinking_delta("m", 0, "xyz")));
    match transcript.cells()[0].kind() {
        CellKind::Assistant { parts, .. } => {
            assert_eq!(parts, &[AssistantPart::Thinking("xyz".to_string())]);
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    assert!(transcript.apply_event(&text_delta("m", 0, "new")));
    match transcript.cells()[0].kind() {
        CellKind::Assistant { parts, .. } => {
            assert_eq!(parts, &[AssistantPart::Text("new".to_string())]);
        }
        other => panic!("unexpected cell: {other:?}"),
    }
}

#[test]
fn late_and_unstarted_messages_still_create_cells() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&text_delta("late", 0, "streamed")));
    assert_eq!(transcript.cells().len(), 1);
    match transcript.cells()[0].kind() {
        CellKind::Assistant { parts, .. } => {
            assert_eq!(parts, &[AssistantPart::Text("streamed".to_string())]);
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    assert!(transcript.apply_event(&text_delta("other", 0, "second")));
    assert_eq!(transcript.cells().len(), 2);

    let mut end_only = Transcript::new();
    assert!(end_only.apply_event(&message_end(
        "m1",
        Message::assistant(vec![
            thinking_block(""),
            text_block("hi"),
            thinking_block("why"),
            tool_call("c1", "bash", bash_args("ls")),
        ]),
    )));
    assert_eq!(end_only.cells().len(), 1);
    match end_only.cells()[0].kind() {
        CellKind::Assistant { parts, .. } => assert_eq!(
            parts,
            &[
                AssistantPart::Text("hi".to_string()),
                AssistantPart::Thinking("why".to_string()),
            ]
        ),
        other => panic!("unexpected cell: {other:?}"),
    }
}

#[test]
fn user_message_end_appends_user_cell_and_other_roles_are_ignored() {
    let mut transcript = Transcript::new();
    assert!(!transcript.apply_event(&message_start("u1", Role::User)));
    assert!(!transcript.apply_event(&message_start("x", Role::System)));
    assert!(transcript.apply_event(&message_end(
        "u1",
        Message::new(
            Role::User,
            vec![
                text_block("prompt one"),
                text_block("prompt two"),
                media(MediaKind::Image, Some("a.png")),
            ],
        ),
    )));
    assert_eq!(transcript.cells().len(), 1);
    match transcript.cells()[0].kind() {
        CellKind::User { text, attachments } => {
            assert_eq!(text, "prompt one\nprompt two");
            assert_eq!(attachments, &["[image: a.png]"]);
        }
        other => panic!("unexpected cell: {other:?}"),
    }

    // Tool and system message_end events are ignored.
    assert!(!transcript.apply_event(&message_end(
        "tool-msg",
        Message::tool_results(vec![tool_result(
            "c1",
            Some("bash"),
            vec![text_block("out")],
            false,
        )]),
    )));
    assert!(!transcript.apply_event(&message_end("sys", Message::system("system"),)));
    assert_eq!(transcript.cells().len(), 1);

    // Live summary messages become summary cells.
    assert!(transcript.apply_event(&message_end(
        "u2",
        Message::user("[branch summary]\nold work"),
    )));
    assert_eq!(transcript.cells().len(), 2);
    match transcript.cells()[1].kind() {
        CellKind::BranchSummary { text, .. } => assert_eq!(text, "old work"),
        other => panic!("unexpected cell: {other:?}"),
    }
}

#[test]
fn tool_lifecycle_updates_output_and_finalizes() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&tool_start("c1", "bash", bash_args("ls"))));
    assert!(transcript.apply_event(&stdout_update("c1", "out\n")));
    assert!(transcript.apply_event(&stderr_update("c1", "err\n")));
    assert!(transcript.apply_event(&SessionEvent::ToolUpdate {
        tool_call_id: "c1".to_string(),
        tool_name: "bash".to_string(),
        update: ToolUpdate::Progress {
            data: json!({"percent": 50}),
        },
    }));
    assert!(!transcript.apply_event(&SessionEvent::ToolUpdate {
        tool_call_id: "missing".to_string(),
        tool_name: "bash".to_string(),
        update: ToolUpdate::Progress {
            data: json!({"percent": 10}),
        },
    }));
    assert!(!transcript.apply_event(&stdout_update("missing", "ignored")));

    match transcript.cells()[0].kind() {
        CellKind::Tool {
            output,
            progress,
            status,
            ..
        } => {
            assert_eq!(output, "out\nerr\n");
            assert_eq!(progress.as_deref(), Some("{\"percent\":50}"));
            assert_eq!(*status, ToolStatus::Running);
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    let revision = transcript.cells()[0].revision();
    assert!(revision >= 2);

    assert!(transcript.apply_event(&tool_end(
        "c1",
        "bash",
        ToolResult::text("final"),
        false,
        None,
        Some(12),
        Some(truncated_output()),
    )));
    match transcript.cells()[0].kind() {
        CellKind::Tool {
            output,
            status,
            is_error,
            error_kind: _,
            duration_ms,
            truncated,
            ..
        } => {
            assert_eq!(output, "final");
            assert_eq!(*status, ToolStatus::Done);
            assert!(!is_error);
            assert_eq!(*duration_ms, Some(12));
            assert_eq!(truncated.as_ref(), Some(&truncated_output()));
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    assert!(transcript.cells()[0].revision() > revision);
}

fn progress_event(id: &str, data: serde_json::Value) -> SessionEvent {
    SessionEvent::ToolUpdate {
        tool_call_id: id.to_string(),
        tool_name: "run".to_string(),
        update: ToolUpdate::Progress { data },
    }
}

#[test]
fn tool_progress_renders_latest_payload_and_replaces_repeated_updates() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&tool_start("c1", "run", json!({"a": 1}))));
    assert!(transcript.apply_event(&progress_event("c1", json!("waiting for output"))));

    let rendered = lines_to_text(&render_all(&mut transcript, 200));
    assert_eq!(rendered, "⠋ run {\"a\":1}\n  progress: waiting for output");

    // Structured payloads render compactly and replace the previous line.
    let structured = json!({
        "kind": "subagent_tool_update",
        "tool": "run",
        "update": {"kind": "stdout_delta", "delta": "ls"},
    });
    assert!(transcript.apply_event(&progress_event("c1", structured)));
    let rendered = lines_to_text(&render_all(&mut transcript, 200));
    assert_eq!(
        rendered,
        "⠋ run {\"a\":1}\n  progress: {\"kind\":\"subagent_tool_update\",\"tool\":\"run\",\"update\":{\"delta\":\"ls\",\"kind\":\"stdout_delta\"}}"
    );
    assert!(!rendered.contains("waiting for output"));

    // Repeating the same update must not grow the cell or its rendered lines.
    let event = progress_event("c1", json!({"step": 2}));
    assert!(transcript.apply_event(&event));
    let once = lines_to_text(&render_all(&mut transcript, 200));
    for _ in 0..10 {
        transcript.apply_event(&event);
    }
    let repeated = lines_to_text(&render_all(&mut transcript, 200));
    assert_eq!(repeated, "⠋ run {\"a\":1}\n  progress: {\"step\":2}");
    assert_eq!(once, repeated);

    // A newer update replaces the line rather than appending.
    assert!(transcript.apply_event(&progress_event("c1", json!({"step": 3}))));
    assert_eq!(
        lines_to_text(&render_all(&mut transcript, 200)),
        "⠋ run {\"a\":1}\n  progress: {\"step\":3}"
    );

    // Progress is transient and disappears when the final result lands.
    assert!(transcript.apply_event(&tool_end(
        "c1",
        "run",
        ToolResult::text("done"),
        false,
        None,
        None,
        None,
    )));
    let finished = lines_to_text(&render_all(&mut transcript, 200));
    assert_eq!(finished, "✓ run {\"a\":1}\n  done");
}

#[test]
fn tool_progress_handles_arbitrary_json_and_bounds_rendered_lines() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&tool_start("c1", "run", json!({"a": 1}))));

    for data in [
        json!(["a", 1, true, null]),
        json!({"nested": {"list": [1, 2, 3]}}),
        json!(42),
        json!(null),
        json!("line one\nline two\nline three\nline four\nline five"),
    ] {
        assert!(transcript.apply_event(&progress_event("c1", data)));
        let lines = render_all(&mut transcript, 20);
        assert!(
            lines.len() <= 1 + 3,
            "progress must stay bounded: {lines:?}"
        );
        let text = lines_to_text(&lines);
        assert!(
            text.starts_with("⠋ run {\"a\":1}\n  progress:"),
            "got: {text}"
        );
    }

    // Long wrapped payloads are truncated to the line cap, never overflowing.
    let long = "x".repeat(500);
    assert!(transcript.apply_event(&progress_event("c1", json!(long))));
    let lines = render_all(&mut transcript, 20);
    assert_eq!(lines.len(), 4);
    let text = lines_to_text(&lines);
    assert!(text.lines().last().unwrap().ends_with('…'), "got: {text}");
}

#[test]
fn tool_end_without_start_and_error_fallbacks() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&tool_end(
        "c1",
        "grep",
        ToolResult {
            content: vec![],
            is_error: false,
            synthetic: false,
            error: None,
            failure: None,
            structured_output: None,
        },
        true,
        Some(LoomError::new(ErrorKind::Upstream, "boom")),
        Some(5),
        None,
    )));
    match transcript.cells()[0].kind() {
        CellKind::Tool {
            call_id,
            name,
            arguments,
            output,
            progress,
            status,
            is_error,
            error_kind: _,
            duration_ms,
            truncated,
            structured_output: _,
            render_text: _,
            started_at: _,
            live_output: _,
        } => {
            assert_eq!(call_id, "c1");
            assert_eq!(name, "grep");
            assert_eq!(arguments, &serde_json::Value::Null);
            assert_eq!(output, "boom");
            assert_eq!(progress, &None);
            assert_eq!(*status, ToolStatus::Done);
            assert!(is_error);
            assert_eq!(*duration_ms, Some(5));
            assert!(truncated.is_none());
        }
        other => panic!("unexpected cell: {other:?}"),
    }

    // Empty content falls back to result.error when the event error is absent.
    assert!(transcript.apply_event(&tool_end(
        "c2",
        "read",
        ToolResult {
            content: vec![],
            is_error: true,
            synthetic: false,
            error: Some(LoomError::new(ErrorKind::ToolError, "denied")),
            failure: None,
            structured_output: None,
        },
        false,
        None,
        None,
        None,
    )));
    match transcript.cells()[1].kind() {
        CellKind::Tool {
            output, is_error, ..
        } => {
            assert_eq!(output, "denied");
            assert!(is_error);
        }
        other => panic!("unexpected cell: {other:?}"),
    }

    // ToolResult content media becomes placeholders.
    assert!(transcript.apply_event(&tool_end(
        "c3",
        "read",
        ToolResult {
            content: vec![text_block("see"), media(MediaKind::Image, Some("plot.png")),],
            is_error: false,
            synthetic: false,
            error: None,
            failure: None,
            structured_output: None,
        },
        false,
        None,
        None,
        None,
    )));
    match transcript.cells()[2].kind() {
        CellKind::Tool { output, .. } => assert_eq!(output, "see\n[image: plot.png]"),
        other => panic!("unexpected cell: {other:?}"),
    }
}

#[test]
fn tool_start_on_existing_cell_resets_output_and_status() {
    let messages = vec![
        Message::assistant(vec![tool_call("c1", "bash", bash_args("ls"))]),
        Message::tool_results(vec![tool_result(
            "c1",
            Some("bash"),
            vec![text_block("old output")],
            false,
        )]),
    ];
    let mut transcript = Transcript::from_snapshot(&snapshot(messages));
    assert!(transcript.apply_event(&tool_start("c1", "bash", bash_args("pwd"))));
    assert_eq!(transcript.cells().len(), 2);
    match transcript.cells()[1].kind() {
        CellKind::Tool {
            name,
            arguments,
            output,
            status,
            is_error,
            error_kind: _,
            duration_ms,
            truncated,
            ..
        } => {
            assert_eq!(name, "bash");
            assert_eq!(arguments, &bash_args("pwd"));
            assert!(output.is_empty());
            assert_eq!(*status, ToolStatus::Running);
            assert!(!is_error);
            assert_eq!(*duration_ms, None);
            assert!(truncated.is_none());
        }
        other => panic!("unexpected cell: {other:?}"),
    }
}

#[test]
fn retry_compaction_and_error_notices_use_real_enum_variants() {
    let mut transcript = Transcript::new();
    // Successful retries do not spam permanent transcript notices.
    assert!(!transcript.apply_event(&SessionEvent::RetryStart {
        attempt: 2,
        delay_ms: 500,
        reason: LoomError::new(ErrorKind::RateLimit, "slow down"),
        status_code: Some(429),
        provider_code: Some("rate_limit".to_string()),
    }));
    assert!(!transcript.apply_event(&SessionEvent::RetryStart {
        attempt: 1,
        delay_ms: 100,
        reason: LoomError::new(ErrorKind::Network, "reset"),
        status_code: None,
        provider_code: None,
    }));
    assert!(!transcript.apply_event(&SessionEvent::RetryEnd {
        attempt: 2,
        outcome: RetryOutcome::Succeeded,
    }));
    assert!(transcript.apply_event(&SessionEvent::RetryEnd {
        attempt: 3,
        outcome: RetryOutcome::Cancelled,
    }));
    assert!(transcript.apply_event(&SessionEvent::RetryEnd {
        attempt: 4,
        outcome: RetryOutcome::Exhausted,
    }));
    assert!(transcript.apply_event(&SessionEvent::CompactionStart {
        trigger: CompactionTrigger::Manual,
    }));
    assert!(transcript.apply_event(&SessionEvent::CompactionEnd {
        trigger: CompactionTrigger::Manual,
        outcome: CompactionOutcome::Compacted,
        error: None,
        context: None,
        tokens_before: None,
        summary: None,
    }));
    assert!(transcript.apply_event(&SessionEvent::CompactionStart {
        trigger: CompactionTrigger::Threshold {
            estimated_tokens: 9000
        },
    }));
    assert!(transcript.apply_event(&SessionEvent::CompactionEnd {
        trigger: CompactionTrigger::Threshold {
            estimated_tokens: 9000
        },
        outcome: CompactionOutcome::Failed,
        error: Some(LoomError::new(ErrorKind::Upstream, "nope")),
        context: None,
        tokens_before: None,
        summary: None,
    }));
    assert!(transcript.apply_event(&SessionEvent::CompactionEnd {
        trigger: CompactionTrigger::Manual,
        outcome: CompactionOutcome::Skipped,
        error: None,
        context: None,
        tokens_before: None,
        summary: None,
    }));
    assert!(transcript.apply_event(&SessionEvent::CompactionEnd {
        trigger: CompactionTrigger::Manual,
        outcome: CompactionOutcome::Failed,
        error: None,
        context: None,
        tokens_before: None,
        summary: None,
    }));
    assert!(transcript.apply_event(&SessionEvent::Error {
        error: LoomError::new(ErrorKind::Upstream, "model exploded"),
        turn_id: Some("turn-1".to_string()),
    }));

    let notices: Vec<(NoticeLevel, &str)> = transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell.kind() {
            CellKind::Notice { text, level } => Some((*level, text.as_str())),
            _ => None,
        })
        .collect();
    assert_eq!(
        notices,
        vec![
            (NoticeLevel::Dim, "retry 3 cancelled"),
            (NoticeLevel::Error, "retry 4 failed"),
            (NoticeLevel::Dim, "── compacted ──"),
            (NoticeLevel::Error, "── compaction failed (auto): nope ──"),
            (NoticeLevel::Dim, "── compaction skipped ──"),
            (NoticeLevel::Error, "── compaction failed: unknown error ──"),
        ]
    );
    match transcript.cells().last().unwrap().kind() {
        CellKind::Error {
            message,
            kind,
            remediation,
            ..
        } => {
            assert_eq!(message, "model exploded");
            assert_eq!(*kind, Some(ErrorKind::Upstream));
            assert_eq!(
                remediation.as_deref(),
                Some("transient failure — retry when ready")
            );
        }
        other => panic!("unexpected cell: {other:?}"),
    }
}

#[test]
fn state_and_agent_events_do_not_change_transcript() {
    let mut transcript = Transcript::new();
    let events = [
        SessionEvent::AgentStart,
        SessionEvent::AgentEnd {
            reason: loom_app_client::AgentEndReason::Completed,
        },
        SessionEvent::StateChanged {
            info: SessionInfo::default(),
        },
        SessionEvent::TurnStart {
            turn_id: "t1".to_string(),
            index: 0,
        },
        SessionEvent::TurnEnd {
            turn_id: "t1".to_string(),
            index: 0,
            usage: None,
            stop_reason: None,
            reason: None,
            context: None,
        },
    ];
    for event in &events {
        assert!(!transcript.apply_event(event));
    }
    assert!(transcript.cells().is_empty());
}

#[test]
fn snapshot_and_live_event_sequence_render_equivalently() {
    let user = Message::new(
        Role::User,
        vec![
            text_block("please run ls"),
            media(MediaKind::Image, Some("screen.png")),
        ],
    );
    let assistant = Message::assistant(vec![
        thinking_block("check files"),
        text_block("Running **ls** now."),
        tool_call("c1", "bash", bash_args("ls")),
    ]);
    let result = ToolResult {
        content: vec![text_block("a.txt\nb.txt")],
        is_error: false,
        synthetic: false,
        error: None,
        failure: None,
        structured_output: None,
    };
    let sn = snapshot(vec![
        user.clone(),
        assistant.clone(),
        Message::tool_results(vec![tool_result(
            "c1",
            Some("bash"),
            result.content.clone(),
            false,
        )]),
    ]);
    let mut from_snapshot = Transcript::from_snapshot(&sn);

    let mut live = Transcript::new();
    live.apply_event(&message_start("u1", Role::User));
    live.apply_event(&message_end("u1", user));
    live.apply_event(&message_start("a1", Role::Assistant));
    live.apply_event(&thinking_delta("a1", 0, "check "));
    live.apply_event(&thinking_delta("a1", 0, "files"));
    live.apply_event(&text_delta("a1", 1, "Running **ls** now."));
    live.apply_event(&message_end("a1", assistant));
    live.apply_event(&tool_start("c1", "bash", bash_args("ls")));
    live.apply_event(&stdout_update("c1", "a.txt\n"));
    live.apply_event(&tool_end("c1", "bash", result, false, None, None, None));

    for options in [
        RenderOptions::default(),
        RenderOptions {
            tools_expanded: true,
            thinking_visible: true,
            ..Default::default()
        },
    ] {
        let theme = Theme::dark();
        let snapshot_lines = from_snapshot.render_visible(40, 1000, &theme, options);
        let live_lines = live.render_visible(40, 1000, &theme, options);
        assert_eq!(
            lines_to_text(&snapshot_lines),
            lines_to_text(&live_lines),
            "options {options:?} diverged"
        );
    }
}

#[test]
fn late_tool_progress_after_tool_end_is_ignored() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&tool_start("c1", "bash", bash_args("ls"))));
    assert!(transcript.apply_event(&progress_event("c1", json!({"step": 1}))));
    assert!(transcript.apply_event(&tool_end(
        "c1",
        "bash",
        ToolResult::text("final output"),
        false,
        None,
        Some(5),
        None,
    )));
    let revision = transcript.cells()[0].revision();
    assert!(transcript.cells()[0].is_finalized());

    assert!(!transcript.apply_event(&progress_event("c1", json!({"step": 2}))));
    assert!(!transcript.apply_event(&progress_event("c1", json!("late progress"))));
    let cell = &transcript.cells()[0];
    assert_eq!(cell.revision(), revision);
    assert!(cell.is_finalized());
    match cell.kind() {
        CellKind::Tool {
            output,
            progress,
            status,
            duration_ms,
            ..
        } => {
            assert_eq!(output, "final output");
            assert_eq!(progress, &None);
            assert_eq!(*status, ToolStatus::Done);
            assert_eq!(*duration_ms, Some(5));
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    let rendered = lines_to_text(&render_all(&mut transcript, 200));
    assert!(rendered.contains("final output"), "{rendered}");
    assert!(!rendered.contains("progress"), "{rendered}");
}

#[test]
fn late_tool_output_deltas_after_tool_end_are_ignored() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&tool_start("c1", "bash", bash_args("ls"))));
    assert!(transcript.apply_event(&stdout_update("c1", "partial\n")));
    assert!(transcript.apply_event(&tool_end(
        "c1",
        "bash",
        ToolResult::text("final output"),
        false,
        None,
        Some(5),
        None,
    )));
    let revision = transcript.cells()[0].revision();
    assert!(transcript.cells()[0].is_finalized());

    assert!(!transcript.apply_event(&stdout_update("c1", "late stdout")));
    assert!(!transcript.apply_event(&stderr_update("c1", "late stderr")));
    let cell = &transcript.cells()[0];
    assert_eq!(cell.revision(), revision);
    assert!(cell.is_finalized());
    match cell.kind() {
        CellKind::Tool {
            output,
            status,
            duration_ms,
            ..
        } => {
            assert_eq!(output, "final output");
            assert_eq!(*status, ToolStatus::Done);
            assert_eq!(*duration_ms, Some(5));
        }
        other => panic!("unexpected cell: {other:?}"),
    }
}

#[test]
fn tool_end_propagates_structured_output_to_cell_and_renderer() {
    let mut transcript = Transcript::new();
    let payload = json!({"kind": "file_edit", "path": "a.rs", "replacements": 1});
    transcript.apply_event(&tool_start("c1", "custom_edit", json!({"path": "a.rs"})));
    transcript.apply_event(&tool_end(
        "c1",
        "custom_edit",
        ToolResult {
            content: vec![text_block("edited a.rs")],
            is_error: false,
            synthetic: false,
            error: None,
            failure: None,
            structured_output: Some(payload.clone()),
        },
        false,
        None,
        None,
        None,
    ));
    match transcript.cells()[0].kind() {
        CellKind::Tool {
            structured_output, ..
        } => {
            assert_eq!(structured_output.as_ref(), Some(&payload));
        }
        other => panic!("unexpected cell: {other:?}"),
    }
}
