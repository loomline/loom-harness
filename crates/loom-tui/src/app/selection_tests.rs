use std::time::{Duration, Instant};

use crossterm::event::KeyModifiers;
use loom_app_client::{ModelSummary, NamedArtifactEntry, SessionInfo, SessionStatus, Snapshot};
use ratatui::text::Line;

use crate::app::artifact_modal::ArtifactModalState;
use crate::app::effects::Effect;
use crate::app::modals::Modal;
use crate::app::mouse::{
    DRAG_AUTOSCROLL_INTERVAL, FLASH_NOTICE_TTL, SCROLLBAR_IDLE_TIMEOUT, WHEEL_ALT_MULTIPLIER,
    WHEEL_SCROLL_ROWS, scrollbar_offset_for_row, wheel_step_for_env,
};
use crate::app::side_panel::{SidePanelStatus, SubagentSidePanel};
use crate::app::state::AppState;
use crate::editor::Composer;
use crate::input::{MouseAction, MouseButton, MouseInput};
use crate::selection::{SelectionPoint, SelectionViewport};
use crate::term::TerminalMode;
use crate::transcript::TranscriptRow;
use ratatui::layout::Rect;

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

#[test]
fn local_macos_wheel_uses_single_row_while_remote_accelerates_and_alt_multiplies() {
    let t0 = Instant::now();
    let mut mac_streak = None;
    assert_eq!(
        wheel_step_for_env(true, &mut mac_streak, true, false, t0),
        1
    );
    assert_eq!(
        wheel_step_for_env(
            true,
            &mut mac_streak,
            true,
            false,
            t0 + Duration::from_millis(20)
        ),
        1
    );
    assert_eq!(
        wheel_step_for_env(
            true,
            &mut mac_streak,
            true,
            true,
            t0 + Duration::from_millis(40)
        ),
        WHEEL_ALT_MULTIPLIER
    );

    let mut remote_streak = None;
    assert_eq!(
        wheel_step_for_env(false, &mut remote_streak, false, false, t0),
        3
    );
    assert_eq!(
        wheel_step_for_env(
            false,
            &mut remote_streak,
            false,
            true,
            t0 + Duration::from_millis(30),
        ),
        5 * WHEEL_ALT_MULTIPLIER
    );
    // Clamps cleanly at 12 * 5 = 60 even on sustained rapid Alt+wheel events.
    let mut last = 0;
    for i in 2..10 {
        last = wheel_step_for_env(
            false,
            &mut remote_streak,
            false,
            true,
            t0 + Duration::from_millis(i * 30),
        );
    }
    assert_eq!(last, 12 * WHEEL_ALT_MULTIPLIER);
}

fn snapshot_with_user_body(body: &str) -> Snapshot {
    Snapshot {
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
        messages: vec![loom_app_client::SnapshotMessage {
            entry_id: Some("e1".to_string()),
            message: loom_app_client::Message::user(body),
        }],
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
    }
}

fn populated_state(lines: usize) -> AppState {
    let mut state = test_state();
    state.set_viewport(80, 10);
    let body = (0..lines)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    state
        .transcript
        .replace_snapshot(&snapshot_with_user_body(&body));
    let theme = crate::theme::Theme::dark();
    let _ = crate::view::compose(&mut state, Rect::new(0, 0, 80, 10), &theme);
    state
}

#[test]
fn main_and_side_panel_wheel_streaks_remain_independent() {
    let mut state = populated_state(40);
    let mut panel = SubagentSidePanel::loading("child-1");
    panel.status = SidePanelStatus::Ready;
    let body = (0..40)
        .map(|i| format!("child line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    panel
        .transcript
        .replace_snapshot(&snapshot_with_user_body(&body));
    state.side_panel = Some(panel);
    state.set_viewport(120, 12);
    let theme = crate::theme::Theme::dark();
    let _ = crate::view::compose(&mut state, Rect::new(0, 0, 120, 12), &theme);
    let side_rect = state.side_panel_view.expect("side panel rendered");
    let main_col = state.transcript_view.origin_x + 2;
    let main_row = state.transcript_view.origin_y + 1;

    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::ScrollUp,
        column: main_col,
        row: main_row,
        modifiers: KeyModifiers::NONE,
    });
    assert!(state.last_wheel_main.is_some());
    assert!(state.last_wheel_side.is_none());

    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::ScrollUp,
        column: side_rect.x + 2,
        row: side_rect.y + 1,
        modifiers: KeyModifiers::NONE,
    });
    assert!(state.last_wheel_side.is_some());
    assert_eq!(state.last_wheel_main.unwrap().2, 0);
    assert_eq!(state.last_wheel_side.unwrap().2, 0);
}

#[test]
fn scrollbar_drag_maps_positions_and_controls_visibility() {
    let sb = Rect::new(79, 2, 1, 11);
    assert_eq!(scrollbar_offset_for_row(sb, 2, 110, 10), 0);
    assert_eq!(scrollbar_offset_for_row(sb, 7, 110, 10), 50);
    assert_eq!(scrollbar_offset_for_row(sb, 12, 110, 10), 100);
    assert_eq!(scrollbar_offset_for_row(sb, 0, 110, 10), 0);
    assert_eq!(scrollbar_offset_for_row(sb, 99, 110, 10), 100);
    assert_eq!(
        scrollbar_offset_for_row(Rect::new(0, 0, 1, 1), 0, 50, 10),
        0
    );

    let mut state = populated_state(60);
    let sb_rect = state
        .scrollbar_rect
        .expect("scrollable transcript exposes scrollbar");
    let now = Instant::now();
    // Auto-hidden initially when never scrolled/hovered.
    assert!(!state.is_scrollbar_visible(now));

    // Moving pointer onto the scrollbar rail reveals it.
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Moved,
        column: sb_rect.x,
        row: sb_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(state.scrollbar_hover);
    assert!(state.is_scrollbar_visible(now));

    // Moving away clears hover; after idle timeout it hides again.
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Moved,
        column: 0,
        row: sb_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(!state.scrollbar_hover);
    assert!(!state.is_scrollbar_visible(now + SCROLLBAR_IDLE_TIMEOUT + Duration::from_millis(1)));

    // `always_show_scrollbar` overrides idle auto-hide.
    state.always_show_scrollbar = true;
    assert!(state.is_scrollbar_visible(now + Duration::from_secs(60)));
    state.always_show_scrollbar = false;

    // Clicking top of scrollbar jumps to offset 0; dragging to bottom jumps to tail.
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: sb_rect.x,
        row: sb_rect.y,
        modifiers: KeyModifiers::NONE,
    });
    assert!(state.scrollbar_dragging);
    assert_eq!(state.transcript.viewport_offset(), 0);

    let bottom_row = sb_rect.y + sb_rect.height - 1;
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Drag(MouseButton::Left),
        column: sb_rect.x,
        row: bottom_row,
        modifiers: KeyModifiers::NONE,
    });
    assert!(state.transcript.is_following());

    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Up(MouseButton::Left),
        column: sb_rect.x,
        row: bottom_row,
        modifiers: KeyModifiers::NONE,
    });
    assert!(!state.scrollbar_dragging);
    assert_eq!(state.take_stationary_click(), None);
}

#[test]
fn drag_autoscroll_ticks_at_50ms_and_reports_earliest_timer_deadline() {
    let mut state = populated_state(60);
    let tv = &state.transcript_view;
    let start_col = tv.origin_x + 1;
    let above_row = tv.origin_y.saturating_sub(1);
    assert!(tv.height > 0);

    // Ensure origin_y > 0 so dragging above the viewport produces dir = -1.
    state.transcript_view.origin_y = 2;
    let start_row = 3;
    let start_offset = state.transcript.viewport_offset();
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: start_col,
        row: start_row,
        modifiers: KeyModifiers::NONE,
    });
    // Use an explicit anchor so drag begins regardless of rendered header offset.
    let first_point = state.transcript_view.first_point().expect("visible row");
    state.selection.begin_drag(first_point);
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Drag(MouseButton::Left),
        column: start_col,
        row: above_row,
        modifiers: KeyModifiers::NONE,
    });
    let after_initial = state.transcript.viewport_offset();
    assert!(
        after_initial < start_offset || !state.transcript.is_following(),
        "initial drag past top edge should leave follow / scroll up"
    );
    let edge = state.drag_edge_scroll.expect("edge autoscroll armed");
    assert_eq!(edge.dir, -1);

    // Not due yet -> no scroll.
    assert!(!state.tick_drag_autoscroll(edge.next_tick - Duration::from_millis(1)));
    assert_eq!(state.transcript.viewport_offset(), after_initial);

    // Due -> scrolls 1 row and schedules next tick +50ms.
    let due = edge.next_tick;
    assert!(state.tick_drag_autoscroll(due));
    assert_eq!(
        state.transcript.viewport_offset(),
        after_initial.saturating_sub(1)
    );
    let next = state.drag_edge_scroll.unwrap().next_tick;
    assert_eq!(next, due + DRAG_AUTOSCROLL_INTERVAL);

    // `next_ui_timer_deadline` returns the earliest active deadline.
    state.show_flash_at("Copied!", false, due);
    assert_eq!(state.next_ui_timer_deadline(), Some(next));
    state.selection.finish_drag();
    assert!(!state.tick_drag_autoscroll(next));
    assert_eq!(state.next_ui_timer_deadline(), Some(due + FLASH_NOTICE_TTL));

    // Toast expiry is included in `next_ui_timer_deadline` and pruning reports changed=true.
    let toast_ttl_ms = 200u64;
    state.set_ui_descriptors(
        &[loom_app_client::UiDescriptor {
            extension: "ext".to_string(),
            id: "t1".to_string(),
            slot: loom_app_client::UiSlot::Toast,
            text: "hi".to_string(),
            title: None,
            detail: None,
            level: None,
            progress: None,
            custom_type: None,
            ephemeral: true,
            ttl_ms: Some(toast_ttl_ms),
            lines: Vec::new(),
        }],
        &[],
    );
    let toast_deadline = state.next_ui_timer_deadline().expect("toast deadline");
    let (_, changed) = state.handle_tick_at(toast_deadline + Duration::from_millis(10));
    assert!(changed, "pruning an expired toast must request redraw");
}

#[test]
fn copy_flash_triggers_on_copy_and_expires_after_ttl() {
    let mut state = populated_state(5);
    let now = Instant::now();
    state.show_flash_at("Copied!", false, now);
    assert_eq!(
        state.flash.as_ref().map(|f| (f.text.as_str(), f.is_error)),
        Some(("Copied!", false))
    );
    assert!(!state.prune_expired_flash(now + FLASH_NOTICE_TTL - Duration::from_millis(1)));
    assert!(state.flash.is_some());
    assert!(state.prune_expired_flash(now + FLASH_NOTICE_TTL));
    assert!(state.flash.is_none());

    // Keyboard copy_selection triggers the flash notice.
    let p0 = state.transcript_view.first_point().expect("first point");
    let p1 = SelectionPoint {
        char_offset: 3,
        ..p0
    };
    state.selection.set_range(p0, p1);
    let expected = state.extract_selection_text();
    assert!(!expected.is_empty());
    let effects = state.copy_selection();
    assert!(matches!(effects.as_slice(), [Effect::CopySelection(t)] if t == &expected));
    assert_eq!(
        state.flash.as_ref().map(|f| f.text.as_str()),
        Some("Copied!")
    );

    // Mouse copy-on-select release also triggers the flash notice.
    state.flash = None;
    state.mouse_settings.copy_on_select = true;
    state.selection.set_range(p0, p1);
    let effects = state.handle_mouse(MouseInput {
        action: MouseAction::Up(MouseButton::Left),
        column: 1,
        row: 1,
        modifiers: KeyModifiers::NONE,
    });
    assert!(matches!(effects.as_slice(), [Effect::CopySelection(t)] if t == &expected));
    assert_eq!(
        state.flash.as_ref().map(|f| f.text.as_str()),
        Some("Copied!")
    );
}

#[test]
fn composer_click_positions_cursor_on_wrapped_cjk_and_scrolled_lines() {
    let mut state = test_state();
    // Width 6 wraps "你好世界" (8 cells) into row 0: "你好世" (atoms 0,1,2) and row 1: "界" (atom 3).
    state.composer.set_text("你好世界");
    state.composer_text_rect = Some(Rect::new(2, 10, 6, 2));
    state.composer_scroll_offset = 0;

    // Clicking second column of '好' (col 3 -> x=5) snaps to atom 1.
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: 5,
        row: 10,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(state.composer.cursor(), 1);

    // Clicking '界' on wrapped row 1 (col 0 -> x=2, row=11) snaps to atom 3.
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: 2,
        row: 11,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(state.composer.cursor(), 3);

    // Clicking past the end of row 0 (soft wrap) keeps cursor on row 0 (atom 2).
    assert_eq!(state.composer_atom_at(6, 0, 10), 2);
    // Clicking past the end of the final row places cursor at end of buffer (atom 4).
    assert_eq!(state.composer_atom_at(6, 1, 10), 4);

    // Scrolled multi-line composer maps row offsets through composer_scroll_offset.
    state.composer.set_text("aa\nbb\ncc\ndd\nee");
    state.composer_text_rect = Some(Rect::new(2, 10, 10, 2));
    state.composer_scroll_offset = 3; // showing "dd" (row 3) and "ee" (row 4)
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: 3, // second 'd'
        row: 10,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(state.composer.cursor(), 10); // "aa\nbb\ncc\nd" = 10 atoms
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: 2, // first 'e'
        row: 11,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(state.composer.cursor(), 12); // "aa\nbb\ncc\ndd\n" = 12 atoms
}

#[test]
fn stationary_click_tracks_unmodified_transcript_release_only() {
    let mut state = populated_state(5);
    let col = state.transcript_view.origin_x + 1;
    let row = state.transcript_view.origin_y;

    // Stationary unmodified click is captured.
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    });
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Up(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(state.take_stationary_click(), Some((col, row)));
    assert_eq!(state.take_stationary_click(), None);

    // Dragging cancels stationary click.
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    });
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Drag(MouseButton::Left),
        column: col + 2,
        row,
        modifiers: KeyModifiers::NONE,
    });
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Up(MouseButton::Left),
        column: col + 2,
        row,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(state.take_stationary_click(), None);

    // Modified release cancels stationary click.
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Down(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::NONE,
    });
    let _ = state.handle_mouse(MouseInput {
        action: MouseAction::Up(MouseButton::Left),
        column: col,
        row,
        modifiers: KeyModifiers::SHIFT,
    });
    assert_eq!(state.take_stationary_click(), None);
}

#[test]
fn leaving_fullscreen_clears_scrollbar_timer_and_prevents_busy_spin() {
    let mut state = populated_state(60);
    let now = Instant::now();
    let expired = now + SCROLLBAR_IDLE_TIMEOUT + Duration::from_millis(10);
    state.scrollbar_last_active = Some(now);
    state.scrollbar_timer_armed = true;
    state.scrollbar_rect = Some(Rect::new(79, 0, 1, 10));
    assert_eq!(
        state.next_ui_timer_deadline(),
        Some(now + SCROLLBAR_IDLE_TIMEOUT)
    );

    // Switch to Inline while timer is still armed.
    state.terminal_mode = TerminalMode::Inline;
    assert_eq!(state.next_ui_timer_deadline(), None);
    assert!(state.prune_expired_scrollbar(now));
    assert!(!state.scrollbar_timer_armed);
    assert_eq!(state.scrollbar_rect, None);
    assert!(!state.prune_expired_scrollbar(expired));
    assert_eq!(state.next_ui_timer_deadline(), None);

    // In Fullscreen, once idle timeout elapses, prune clears the armed flag.
    state.terminal_mode = TerminalMode::Fullscreen;
    state.scrollbar_rect = Some(Rect::new(79, 0, 1, 10));
    state.scrollbar_last_active = Some(now);
    state.scrollbar_timer_armed = true;
    assert!(!state.prune_expired_scrollbar(now));
    assert!(state.scrollbar_timer_armed);
    assert!(state.prune_expired_scrollbar(expired));
    assert!(!state.scrollbar_timer_armed);
    assert_eq!(state.next_ui_timer_deadline(), None);
    assert!(!state.prune_expired_scrollbar(expired));

    // Always-visible or hovered scrollbar never schedules an auto-hide deadline.
    state.scrollbar_timer_armed = true;
    state.always_show_scrollbar = true;
    assert_eq!(state.next_ui_timer_deadline(), None);
    state.always_show_scrollbar = false;
    state.scrollbar_hover = true;
    assert_eq!(state.next_ui_timer_deadline(), None);
}
