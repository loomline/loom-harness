use loom_app_client::{Message, SessionInfo, SessionStatus, Snapshot, SnapshotMessage};
use loom_tui::{RenderOptions, Theme, Transcript};

fn large_transcript(count: usize) -> Transcript {
    let messages = (0..count)
        .map(|i| SnapshotMessage {
            entry_id: None,
            message: Message::assistant_text(format!(
                "message {i}\nline two of {i}\nline three of {i}"
            )),
        })
        .collect();
    let snapshot = Snapshot {
        session_id: "lazy-test".to_string(),
        log_epoch: 1,
        seq: 1,
        commit_seq: Default::default(),
        writer_epoch: 0,
        branch_id: None,
        head: None,
        status: SessionStatus::Idle,
        pause_reason: None,
        resumable: false,
        subsession: None,
        subsessions: Vec::new(),
        active_turn: None,
        active_work: None,
        tasks: Vec::new(),
        info: SessionInfo::default(),
        messages,
        history_cursor: None,
        pending_interactions: Vec::new(),
        pending_ui_prompt_count: 0,
        pending_extension_ui: Vec::new(),
        usage: None,
        extension_states: Vec::new(),
        ui_descriptors: Vec::new(),
        ui_render_descriptors: Vec::new(),
        ui_resources: Vec::new(),
        themes: Vec::new(),
        queued_inputs: Vec::new(),
        diagnostics: Vec::new(),
    };
    Transcript::from_snapshot(&snapshot)
}

fn row_text(rows: &[loom_tui::TranscriptRow]) -> String {
    rows.iter()
        .map(|r| {
            r.line
                .spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn large_transcript_renders_only_near_viewport_and_resizes_lazily() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = large_transcript(200);

    // Follow mode renders the tail accurately while leaving far-top cells unrendered.
    let rows = transcript.render_rows(80, 20, &theme, options);
    assert_eq!(rows.len(), 20);
    let text = row_text(&rows);
    assert!(text.contains("message 199"), "{text}");
    assert_eq!(transcript.cells()[0].render_count(), 0);
    assert!(!transcript.cells()[0].is_cached());
    assert!(transcript.cells()[199].render_count() == 1);
    assert!(transcript.cells()[199].is_cached());

    // Resize at bottom only re-renders near the viewport, never far-top cells.
    let rows_narrow = transcript.render_rows(40, 20, &theme, options);
    assert_eq!(rows_narrow.len(), 20);
    assert!(row_text(&rows_narrow).contains("message 199"));
    assert_eq!(transcript.cells()[0].render_count(), 0);
    assert_eq!(transcript.cells()[199].render_count(), 2);

    // Scrolling to top renders top cells without touching distant middle cells.
    transcript.scroll_top();
    let top_rows = transcript.render_rows(40, 20, &theme, options);
    assert!(row_text(&top_rows).contains("message 0"));
    assert_eq!(transcript.cells()[0].render_count(), 1);
    assert_eq!(transcript.cells()[100].render_count(), 0);
}

#[test]
fn large_transcript_evicts_offscreen_caches_above_limit() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = large_transcript(260);

    // Populate caches across the transcript by jumping to multiple positions.
    for target_idx in (0..260).step_by(12) {
        let cell_id = transcript.cells()[target_idx].id();
        transcript.scroll_to_cell(cell_id);
        let rows = transcript.render_rows(80, 20, &theme, options);
        assert_eq!(rows.len(), 20);
        let cached = transcript.cells().iter().filter(|c| c.is_cached()).count();
        assert!(
            cached <= 128,
            "cached cell count {cached} exceeded cap at target {target_idx}"
        );
    }

    // Jumping directly to an uncached cell renders and centers it accurately.
    let target_id = transcript.cells()[10].id();
    transcript.scroll_to_cell(target_id);
    let rows = transcript.render_rows(80, 20, &theme, options);
    assert!(
        row_text(&rows).contains("message 10"),
        "expected target cell 10 in viewport:\n{}",
        row_text(&rows)
    );
    assert!(transcript.cell(target_id).unwrap().is_cached());
}

#[test]
fn small_transcript_renders_eagerly() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = large_transcript(10);
    let rows = transcript.render_rows(80, 5, &theme, options);
    assert_eq!(rows.len(), 5);
    assert!(transcript.cells().iter().all(|c| c.render_count() == 1));
    assert!(transcript.cells().iter().all(|c| c.is_cached()));
}
