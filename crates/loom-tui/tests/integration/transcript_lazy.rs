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

#[test]
fn ensure_cell_range_preserves_full_copy_across_evicted_cells() {
    use loom_tui::AppState;
    use loom_tui::view::compose;
    use ratatui::layout::Rect;

    let theme = Theme::dark();
    let options = RenderOptions::default();
    let mut transcript = large_transcript(220);

    // Render at the tail so early cells are uncached/evicted.
    let _ = transcript.render_rows(80, 20, &theme, options);
    assert!(!transcript.cells()[0].is_cached());
    assert!(transcript.cells()[219].is_cached());

    // Direct ensure_cell_range hydrates the whole selection span for copy.
    transcript.ensure_cell_range(0, 220, 80, &theme, options);
    assert!(transcript.cells().iter().all(|c| c.is_cached()));

    // End-to-end AppState select-mode traversal and multi-screen copy.
    let messages = (0..220)
        .map(|i| SnapshotMessage {
            entry_id: None,
            message: Message::assistant_text(format!("cell-{i:03} line A\ncell-{i:03} line B")),
        })
        .collect();
    let snapshot = Snapshot {
        session_id: "lazy-copy".to_string(),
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
    let mut state = AppState::from_snapshot(&snapshot);
    state.terminal_mode = loom_tui::TerminalMode::Fullscreen;
    let _ = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    assert!(!state.transcript.cells()[0].is_cached());

    // Enter select mode at bottom, anchor with `v`, jump to top with `g`,
    // recompose (evicting tail cells), and yank with `y`.
    use crossterm::event::{KeyCode, KeyModifiers};
    use loom_tui::input::{KeyStroke, TermInput};
    let press = |s: &mut AppState, code: KeyCode| {
        s.handle_term(TermInput::Key(KeyStroke::new(code, KeyModifiers::NONE)))
    };
    press(&mut state, KeyCode::F(2));
    press(&mut state, KeyCode::Char('G'));
    let end_cell = state.select_mode.cursor().unwrap().cell_id;
    assert_eq!(end_cell, state.transcript.cells()[219].id());
    press(&mut state, KeyCode::Char('v'));
    press(&mut state, KeyCode::Char('g'));
    let start_cell = state.select_mode.cursor().unwrap().cell_id;
    assert_eq!(start_cell, state.transcript.cells()[0].id());
    // Step down across three cell boundaries (soft newline collapses to one
    // rendered row per markdown cell) to prove on-demand caching works.
    press(&mut state, KeyCode::Down);
    press(&mut state, KeyCode::Down);
    press(&mut state, KeyCode::Down);
    assert_eq!(
        state.select_mode.cursor().unwrap().cell_id,
        state.transcript.cells()[3].id()
    );
    press(&mut state, KeyCode::Char('g'));
    // Warm enough cells across the transcript so the cache cap (128) evicts tail cells.
    for idx in (0..200).step_by(20) {
        state
            .transcript
            .scroll_to_cell(state.transcript.cells()[idx].id());
        let _ = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    }
    state
        .transcript
        .scroll_to_cell(state.transcript.cells()[0].id());
    let _ = compose(&mut state, Rect::new(0, 0, 80, 24), &theme);
    assert!(
        !state.transcript.cells()[219].is_cached(),
        "tail cell should be evicted when viewing top"
    );

    let effects = press(&mut state, KeyCode::Char('y'));
    let Some(loom_tui::Effect::CopySelection(copied)) = effects.first() else {
        panic!("expected CopySelection effect, got {effects:?}");
    };
    assert!(copied.contains("cell-000 line A"), "missing start cell");
    assert!(copied.contains("cell-110 line B"), "missing middle cell");
    assert!(
        copied.contains("cell-219 line B"),
        "missing evicted tail cell"
    );
}

#[test]
fn non_follow_lazy_viewport_keeps_anchor_stable_and_fills_all_rows_with_tall_wrapping_cells() {
    let theme = Theme::dark();
    let options = RenderOptions::default();
    let messages = (0..120)
        .map(|i| SnapshotMessage {
            entry_id: None,
            message: Message::assistant_text(format!(
                "ENTRY_{i:03} {}",
                "wrappingword ".repeat(20)
            )),
        })
        .collect();
    let snapshot = Snapshot {
        session_id: "lazy-tall".to_string(),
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
    let mut transcript = Transcript::from_snapshot(&snapshot);
    let height = 20usize;
    let width = 32usize;

    // Jump straight to a middle cell so uncached tall wrapping cells sit both
    // strictly above and below the viewport.
    let anchor_id = transcript.cells()[60].id();
    transcript.scroll_to_cell(anchor_id);
    let rows = transcript.render_rows(width, height, &theme, options);
    assert_eq!(
        rows.len(),
        height,
        "viewport must not have blank bottom rows"
    );
    let text = row_text(&rows);
    assert!(text.contains("ENTRY_060"), "anchor cell missing:\n{text}");
    let anchor_first_row = rows.first().unwrap().cell_id;
    let anchor_first_line = rows.first().unwrap().line_index;

    // Scrolling slightly up into newly-rendered tall cells above must never
    // produce blank bottom rows and keeps every visible cell cached.
    transcript.scroll_up(3);
    let up_rows = transcript.render_rows(width, height, &theme, options);
    assert_eq!(up_rows.len(), height);
    for row in &up_rows {
        if let Some(cell_id) = row.cell_id {
            assert!(transcript.cell(cell_id).unwrap().is_cached());
        }
    }

    // Re-rendering without scrolling keeps the exact same top anchor.
    let stable_rows = transcript.render_rows(width, height, &theme, options);
    assert_eq!(stable_rows.len(), height);
    assert_eq!(
        stable_rows.first().unwrap().cell_id,
        up_rows.first().unwrap().cell_id
    );
    assert_eq!(
        stable_rows.first().unwrap().line_index,
        up_rows.first().unwrap().line_index
    );

    // Jumping back down and rendering wide then narrow keeps the viewport full.
    let _ = (anchor_first_row, anchor_first_line);
    transcript.scroll_to_cell(transcript.cells()[85].id());
    let rows_wide = transcript.render_rows(80, height, &theme, options);
    assert_eq!(rows_wide.len(), height);
    assert!(row_text(&rows_wide).contains("ENTRY_085"));
    let rows_narrow = transcript.render_rows(24, height, &theme, options);
    assert_eq!(rows_narrow.len(), height);
}
