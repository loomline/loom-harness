use std::time::{Duration, Instant};

use crossterm::event::KeyModifiers;
use loom_app_client::{ModelSummary, NamedArtifactEntry, SessionInfo, SessionStatus, Snapshot};
use ratatui::text::Line;

use crate::app::artifact_modal::ArtifactModalState;
use crate::app::effects::Effect;
use crate::app::modals::Modal;
use crate::app::mouse::WHEEL_SCROLL_ROWS;
use crate::app::state::AppState;
use crate::editor::Composer;
use crate::input::{MouseAction, MouseButton, MouseInput};
use crate::selection::{SelectionPoint, SelectionViewport};
use crate::term::TerminalMode;
use crate::transcript::TranscriptRow;

fn test_state() -> AppState {
    let mut state = AppState::from_snapshot(&Snapshot {
        session_id: "s1".to_string(),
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
        messages: Vec::new(),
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
    });
    state.terminal_mode = TerminalMode::Fullscreen;
    state
}

fn wheel(action: MouseAction) -> MouseInput {
    MouseInput {
        action,
        column: 10,
        row: 5,
        modifiers: KeyModifiers::NONE,
    }
}

#[test]
fn mouse_wheel_scrolls_topmost_info_picker_and_artifact_modals() {
    let mut state = test_state();
    state.modals.push(Modal::Info {
        title: "Help".to_string(),
        body: (0..20)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n"),
        scroll: 0,
    });
    let _ = state.handle_mouse(wheel(MouseAction::ScrollDown));
    match state.modals.top() {
        Some(Modal::Info { scroll, .. }) => assert_eq!(*scroll, WHEEL_SCROLL_ROWS),
        other => panic!("expected info modal, got {other:?}"),
    }
    let _ = state.handle_mouse(wheel(MouseAction::ScrollUp));
    match state.modals.top() {
        Some(Modal::Info { scroll, .. }) => assert_eq!(*scroll, 0),
        other => panic!("expected info modal, got {other:?}"),
    }

    state.modals.clear();
    state.modals.push(Modal::ModelPicker {
        models: (0..4)
            .map(|i| ModelSummary {
                id: format!("m-{i}"),
                provider: "p".to_string(),
                api: None,
                context_window: 1000,
                max_output_tokens: 256,
                capabilities: None,
                pricing: None,
                base_url_override: None,
                context_window_overridden: None,
            })
            .collect(),
        selected: 0,
        filter: Composer::new(),
        current: None,
        current_provider: None,
    });
    let _ = state.handle_mouse(wheel(MouseAction::ScrollDown));
    match state.modals.top() {
        Some(Modal::ModelPicker { selected, .. }) => assert_eq!(*selected, 1),
        other => panic!("expected model picker, got {other:?}"),
    }

    state.modals.clear();
    let mut artifacts = ArtifactModalState::new(None, false);
    artifacts.artifacts = (0..2)
        .map(|i| NamedArtifactEntry {
            id: format!("a-{i}"),
            scope_id: "s1".to_string(),
            name: format!("artifact-{i}"),
            kind: "text".to_string(),
            artifact_id: format!("blob-{i}"),
            byte_len: 10,
            media_type: "text/plain".to_string(),
            version: 1,
            author: None,
            created_at_ms: 0,
        })
        .collect();
    state.modals.push(Modal::Artifacts(artifacts));
    let effects = state.handle_mouse(wheel(MouseAction::ScrollDown));
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadArtifactPreview { entry, .. }] if entry.id == "a-1"
    ));
    match state.modals.top() {
        Some(Modal::Artifacts(art)) => assert_eq!(art.selected, 1),
        other => panic!("expected artifact modal, got {other:?}"),
    }
}

#[test]
fn mouse_left_drag_clamps_column_to_transcript_viewport_bounds() {
    let mut state = test_state();
    let cell_id = crate::transcript::CellId::new(1);
    state.transcript_view = SelectionViewport {
        origin_x: 4,
        origin_y: 2,
        width: 6,
        height: 2,
        rows: vec![TranscriptRow {
            line: Line::from("abcdef"),
            cell_id: Some(cell_id),
            line_index: Some(0),
            document_row: 0,
            finalized: true,
        }],
    };
    let anchor = SelectionPoint {
        cell_id,
        line_index: 0,
        char_offset: 2,
    };
    state.selection.begin_drag(anchor);

    // Dragging past the right edge clamps to origin_x + width - 1 (= 9 -> col 5).
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Drag(MouseButton::Left),
        column: 50,
        row: 2,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(state.selection.head().map(|p| p.char_offset), Some(5));

    // Dragging left of origin_x clamps to origin_x (= 4 -> col 0).
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Drag(MouseButton::Left),
        column: 0,
        row: 2,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(state.selection.head().map(|p| p.char_offset), Some(0));
}

#[test]
fn wheel_acceleration_scales_smoothly_and_resets_after_pause_or_reversal() {
    let mut state = test_state();
    let t0 = Instant::now();
    assert_eq!(state.next_wheel_step_at(true, t0), 3);
    assert_eq!(
        state.next_wheel_step_at(true, t0 + Duration::from_millis(40)),
        5
    );
    assert_eq!(
        state.next_wheel_step_at(true, t0 + Duration::from_millis(80)),
        7
    );
    assert_eq!(
        state.next_wheel_step_at(true, t0 + Duration::from_millis(120)),
        9
    );
    assert_eq!(
        state.next_wheel_step_at(true, t0 + Duration::from_millis(160)),
        11
    );
    assert_eq!(
        state.next_wheel_step_at(true, t0 + Duration::from_millis(200)),
        12
    );
    assert_eq!(
        state.next_wheel_step_at(true, t0 + Duration::from_millis(240)),
        12
    );
    assert_eq!(
        state.next_wheel_step_at(false, t0 + Duration::from_millis(260)),
        3
    );
    assert_eq!(
        state.next_wheel_step_at(false, t0 + Duration::from_millis(500)),
        3
    );
}
