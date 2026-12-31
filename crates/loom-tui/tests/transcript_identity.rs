mod common;
mod transcript_support;

use loom_app_client::{Message, Role, ToolResult};
use loom_tui::{NoticeLevel, RenderOptions, Theme, ToolStatus, Transcript};
use transcript_support::*;

#[test]
fn stable_cell_ids_and_finalization_across_streaming_and_tools() {
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&message_end("u1", Message::user("hello"))));
    assert_eq!(transcript.cells().len(), 1);
    let user_id = transcript.cells()[0].id();
    assert_eq!(user_id.value(), 0);
    assert!(transcript.cells()[0].is_finalized());

    assert!(transcript.apply_event(&message_start("a1", Role::Assistant)));
    let assistant_id = transcript.cells()[1].id();
    assert_eq!(assistant_id.value(), 1);
    assert!(!transcript.cells()[1].is_finalized());
    assert!(transcript.apply_event(&text_delta("a1", 0, "hi")));
    assert_eq!(transcript.cells()[1].id(), assistant_id);
    assert!(!transcript.cells()[1].is_finalized());
    assert!(transcript.apply_event(&message_end(
        "a1",
        Message::assistant(vec![text_block("hi")]),
    )));
    assert_eq!(transcript.cells()[1].id(), assistant_id);
    assert!(transcript.cells()[1].is_finalized());

    // A message that starts via deltas without message_start is also live until end.
    assert!(transcript.apply_event(&text_delta("a2", 0, "later")));
    let late_id = transcript.cells()[2].id();
    assert_eq!(late_id.value(), 2);
    assert!(!transcript.cells()[2].is_finalized());
    assert!(transcript.apply_event(&message_end(
        "a2",
        Message::assistant(vec![text_block("later")]),
    )));
    assert_eq!(transcript.cells()[2].id(), late_id);
    assert!(transcript.cells()[2].is_finalized());

    assert!(transcript.apply_event(&tool_start("c1", "bash", bash_args("ls"))));
    let tool_id = transcript.cells()[3].id();
    assert_eq!(tool_id.value(), 3);
    assert!(!transcript.cells()[3].is_finalized());
    assert!(transcript.apply_event(&stdout_update("c1", "out")));
    assert_eq!(transcript.cells()[3].id(), tool_id);
    assert!(!transcript.cells()[3].is_finalized());
    assert!(transcript.apply_event(&tool_end(
        "c1",
        "bash",
        ToolResult::text("done"),
        false,
        None,
        None,
        None,
    )));
    assert_eq!(transcript.cells()[3].id(), tool_id);
    assert!(transcript.cells()[3].is_finalized());

    transcript.push_notice("notice", NoticeLevel::Dim);
    transcript.push_error("failure");
    assert_eq!(transcript.cells()[4].id().value(), 4);
    assert_eq!(transcript.cells()[5].id().value(), 5);
    assert!(transcript.cells()[4].is_finalized());
    assert!(transcript.cells()[5].is_finalized());

    // Stable-id lookup returns the same cell.
    assert_eq!(transcript.cell(user_id).expect("user cell").id(), user_id);
    assert_eq!(transcript.cell(tool_id).expect("tool cell").id(), tool_id);
    assert!(transcript.cell(late_id).expect("late cell").is_finalized());
}

#[test]
fn snapshot_finalization_marks_only_running_tools_live() {
    let mut sn = snapshot(vec![
        Message::user("hello"),
        Message::assistant(vec![
            text_block("running"),
            tool_call("c1", "bash", bash_args("ls")),
            tool_call("c2", "read", serde_json::json!({"path": "a.rs"})),
        ]),
        Message::tool_results(vec![tool_result(
            "c1",
            Some("bash"),
            vec![text_block("out")],
            false,
        )]),
    ]);
    sn.status = loom_app_client::SessionStatus::Running;
    let transcript = Transcript::from_snapshot(&sn);
    let ids: Vec<u64> = transcript
        .cells()
        .iter()
        .map(|cell| cell.id().value())
        .collect();
    assert_eq!(ids, vec![0, 1, 2, 3]);
    let finalized: Vec<bool> = transcript
        .cells()
        .iter()
        .map(|cell| cell.is_finalized())
        .collect();
    assert_eq!(finalized, vec![true, true, true, false]);
    match transcript.cells()[2].kind() {
        loom_tui::CellKind::Tool {
            call_id, status, ..
        } => {
            assert_eq!(call_id, "c1");
            assert_eq!(*status, ToolStatus::Done);
        }
        other => panic!("unexpected cell: {other:?}"),
    }
    match transcript.cells()[3].kind() {
        loom_tui::CellKind::Tool {
            call_id, status, ..
        } => {
            assert_eq!(call_id, "c2");
            assert_eq!(*status, ToolStatus::Running);
        }
        other => panic!("unexpected cell: {other:?}"),
    }

    let orphan =
        Transcript::from_snapshot(&snapshot(vec![Message::tool_results(vec![tool_result(
            "missing",
            None,
            vec![text_block("oops")],
            true,
        )])]));
    assert_eq!(orphan.cells().len(), 1);
    assert_eq!(orphan.cells()[0].id().value(), 0);
    assert!(orphan.cells()[0].is_finalized());
}

#[test]
fn restarting_snapshot_tool_keeps_id_and_becomes_live_until_tool_end() {
    let sn = snapshot(vec![
        Message::assistant(vec![tool_call("c1", "bash", bash_args("ls"))]),
        Message::tool_results(vec![tool_result(
            "c1",
            Some("bash"),
            vec![text_block("old")],
            false,
        )]),
    ]);
    let mut transcript = Transcript::from_snapshot(&sn);
    assert_eq!(transcript.cells().len(), 2);
    let tool_id = transcript.cells()[1].id();
    assert!(transcript.cells()[1].is_finalized());

    assert!(transcript.apply_event(&tool_start("c1", "bash", bash_args("pwd"))));
    assert_eq!(transcript.cells()[1].id(), tool_id);
    assert!(!transcript.cells()[1].is_finalized());
    assert!(transcript.apply_event(&tool_end(
        "c1",
        "bash",
        ToolResult::text("new"),
        false,
        None,
        None,
        None,
    )));
    assert_eq!(transcript.cells()[1].id(), tool_id);
    assert!(transcript.cells()[1].is_finalized());
}

#[test]
fn snapshot_replacement_resets_ids_and_finalization() {
    let mut transcript = Transcript::new();
    transcript.push_notice("one", NoticeLevel::Dim);
    transcript.push_error("two");
    assert_eq!(transcript.cells().last().unwrap().id().value(), 1);

    let mut sn = snapshot(vec![Message::assistant(vec![tool_call(
        "c1",
        "bash",
        bash_args("ls"),
    )])]);
    sn.status = loom_app_client::SessionStatus::Running;
    transcript.replace_snapshot(&sn);
    assert_eq!(transcript.cells().len(), 2);
    assert_eq!(transcript.cells()[0].id().value(), 0);
    assert!(transcript.cells()[0].is_finalized());
    assert_eq!(transcript.cells()[1].id().value(), 1);
    assert!(!transcript.cells()[1].is_finalized());

    transcript.replace_snapshot(&snapshot(vec![Message::user("fresh")]));
    assert_eq!(transcript.cells().len(), 1);
    assert_eq!(transcript.cells()[0].id().value(), 0);
    assert!(transcript.cells()[0].is_finalized());
}

#[test]
fn render_rows_expose_stable_identity_and_separator_finalization() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = Transcript::new();
    assert!(transcript.apply_event(&message_end("u1", Message::user("first"))));
    assert!(transcript.apply_event(&message_start("a1", Role::Assistant)));
    assert!(transcript.apply_event(&text_delta("a1", 0, "streaming")));

    let rows = transcript.render_rows(20, 20, &theme, options);
    assert_eq!(rows.len(), 3);
    let user_id = transcript.cells()[0].id();
    let assistant_id = transcript.cells()[1].id();
    assert_eq!(rows[0].cell_id, Some(user_id));
    assert_eq!(rows[0].line_index, Some(0));
    assert_eq!(rows[0].document_row, 0);
    assert!(rows[0].finalized);
    assert!(rows[1].is_separator());
    assert_eq!(rows[1].cell_id, None);
    assert_eq!(rows[1].document_row, 1);
    assert!(!rows[1].finalized);
    assert_eq!(rows[2].cell_id, Some(assistant_id));
    assert_eq!(rows[2].line_index, Some(0));
    assert_eq!(rows[2].document_row, 2);
    assert!(!rows[2].finalized);

    assert!(transcript.apply_event(&message_end(
        "a1",
        Message::assistant(vec![text_block("streaming")]),
    )));
    let rows = transcript.render_rows(20, 20, &theme, options);
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0].cell_id, Some(user_id));
    assert_eq!(rows[2].cell_id, Some(assistant_id));
    assert!(rows.iter().all(|row| row.finalized));
}
