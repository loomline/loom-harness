mod transcript_support;

use loom_app_client::Message;
use loom_tui::{Transcript, TranscriptSearch};
use serde_json::json;
use transcript_support::*;

fn sample_transcript() -> Transcript {
    Transcript::from_snapshot(&snapshot(vec![
        Message::user("keep NEEDLE one"),
        Message::assistant(vec![
            thinking_block("hidden needle in thinking"),
            text_block("visible body"),
        ]),
        Message::assistant(vec![
            text_block("running a tool"),
            tool_call("c1", "bash", json!({"command": "echo toolneedle"})),
        ]),
        Message::tool_results(vec![tool_result(
            "c1",
            Some("bash"),
            vec![text_block("collapsed needle output")],
            false,
        )]),
    ]))
}

fn search_for(transcript: &Transcript, query: &str) -> TranscriptSearch {
    let mut search = TranscriptSearch::new();
    search.open();
    search.set_query(query);
    search.recompute(transcript, true);
    search
}

#[test]
fn search_covers_all_cells_including_hidden_thinking_and_collapsed_tool_output() {
    let transcript = sample_transcript();
    let search = search_for(&transcript, "needle");
    assert!(!search.case_sensitive());
    assert_eq!(search.match_count(), 4);

    let ids: Vec<_> = search
        .matches()
        .iter()
        .map(|matched| matched.cell_id)
        .collect();
    assert_eq!(ids[0], transcript.cells()[0].id());
    assert_eq!(ids[1], transcript.cells()[1].id());
    // Both the tool arguments and the collapsed tool output belong to the tool cell.
    assert_eq!(ids[2], transcript.cells()[3].id());
    assert_eq!(ids[3], transcript.cells()[3].id());

    // Hidden thinking and collapsed tool output still match.
    let hidden = search_for(&transcript, "hidden");
    assert_eq!(hidden.match_count(), 1);
    assert_eq!(hidden.matches()[0].cell_id, transcript.cells()[1].id());
    let collapsed = search_for(&transcript, "collapsed");
    assert_eq!(collapsed.match_count(), 1);
    assert_eq!(collapsed.matches()[0].cell_id, transcript.cells()[3].id());
    let tool_arg = search_for(&transcript, "toolneedle");
    assert_eq!(tool_arg.match_count(), 1);
    assert_eq!(tool_arg.matches()[0].cell_id, transcript.cells()[3].id());
}

#[test]
fn smart_case_switches_with_query_uppercase() {
    let transcript = sample_transcript();
    let sensitive = search_for(&transcript, "NEEDLE");
    assert!(sensitive.case_sensitive());
    assert_eq!(sensitive.match_count(), 1);
    assert_eq!(sensitive.matches()[0].start, 5);
    let insensitive = search_for(&transcript, "needle");
    assert!(!insensitive.case_sensitive());
    assert_eq!(insensitive.match_count(), 4);
    let literal = search_for(&transcript, "visible body");
    assert_eq!(literal.match_count(), 1);
}

#[test]
fn navigation_wraps_and_empty_results_are_safe() {
    let transcript = sample_transcript();
    let mut search = search_for(&transcript, "needle");
    assert_eq!(search.selected_position(), Some((1, 4)));
    search.select_next();
    assert_eq!(search.selected_index(), Some(1));
    search.select_next();
    assert_eq!(search.selected_index(), Some(2));
    // `select_next` wraps from the last match back to the first.
    search.select_index(3);
    search.select_next();
    assert_eq!(search.selected_index(), Some(0));
    // `select_previous` wraps from the first match to the last.
    search.select_previous();
    assert_eq!(search.selected_index(), Some(3));

    let mut none = search_for(&transcript, "absent");
    assert_eq!(none.match_count(), 0);
    assert_eq!(none.selected_index(), None);
    assert_eq!(none.selected_position(), None);
    none.select_next();
    none.select_previous();
    assert_eq!(none.selected_index(), None);
}

#[test]
fn query_edits_recompute_and_reset_selection() {
    let transcript = sample_transcript();
    let mut search = search_for(&transcript, "needle");
    search.select_next();
    assert_eq!(search.selected_index(), Some(1));
    // Narrowing the query resets selection to the first match.
    search.set_query("collapsed");
    search.recompute(&transcript, true);
    assert_eq!(search.match_count(), 1);
    assert_eq!(search.selected_index(), Some(0));
    // Editing to a query with no matches clears selection.
    search.set_query("absent");
    search.recompute(&transcript, true);
    assert_eq!(search.match_count(), 0);
    assert_eq!(search.selected_index(), None);
    // Typing a new query finds matches incrementally.
    search.set_query("");
    assert!(search.push_str("NEE"));
    assert_eq!(search.query(), "NEE");
    search.recompute(&transcript, true);
    assert_eq!(search.match_count(), 1);
    assert_eq!(search.selected_index(), Some(0));
}

#[test]
fn match_ranges_are_independent_of_terminal_width_and_unicode_safe() {
    let transcript = sample_transcript();
    let wide = search_for(&transcript, "needle");
    let mut narrow_transcript = transcript;
    let _ = render_all(&mut narrow_transcript, 12);
    let narrow = search_for(&narrow_transcript, "needle");
    assert_eq!(wide.matches(), narrow.matches());

    let unicode =
        Transcript::from_snapshot(&snapshot(vec![Message::user("Cafe\u{301} 你好 NEEDLE")]));
    let composed = search_for(&unicode, "cafe\u{301}");
    assert_eq!(composed.match_count(), 1);
    assert_eq!(composed.matches()[0].start, 0);
    assert_eq!(composed.matches()[0].end, 5);
    let cjk = search_for(&unicode, "你好");
    assert_eq!(cjk.match_count(), 1);
    assert_eq!((cjk.matches()[0].start, cjk.matches()[0].end), (6, 8));

    let mut grapheme = TranscriptSearch::new();
    grapheme.open();
    grapheme.push_str("e\u{301}");
    assert_eq!(grapheme.query(), "e\u{301}");
    assert!(grapheme.backspace());
    assert_eq!(grapheme.query(), "");
}

#[test]
fn literal_query_does_not_treat_regex_metacharacters_specially() {
    let transcript = Transcript::from_snapshot(&snapshot(vec![Message::user("a.b axb a+b")]));
    let dot = search_for(&transcript, "a.b");
    assert_eq!(dot.match_count(), 1);
    assert_eq!(dot.matches()[0].start, 0);
    let plus = search_for(&transcript, "a+b");
    assert_eq!(plus.match_count(), 1);
    assert_eq!(plus.matches()[0].start, 8);
}
