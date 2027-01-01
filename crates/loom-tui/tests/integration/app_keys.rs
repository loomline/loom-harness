use crate::app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{PromptContent, StreamingBehavior};
use loom_tui::{Activity, AttachmentChip, KeyStroke, Modal, TermInput};

#[test]
fn from_snapshot_initializes_fields() {
    let state = new_state();
    assert_eq!(state.session_id, SESSION);
    assert_eq!(state.workspace.as_deref(), Some("/work"));
    assert_eq!(state.info.model.as_deref(), Some("claude-sonnet"));
    assert_eq!(state.viewport_width, 80);
    assert_eq!(state.viewport_height, 24);
    assert_eq!(state.composer_width(), 76);
    assert_eq!(state.composer_width(), 80usize.saturating_sub(4));
    assert!(!state.options.tools_expanded);
    assert!(!state.options.thinking_visible);
    assert_eq!(state.render_options(), state.options);
    assert_eq!(state.activity, Activity::Idle);
    assert!(!state.running);
    assert!(!state.quit);
    assert!(!state.quit_armed);
    assert!(state.status_hint.is_none());
    assert!(state.active_turn.is_none());
    assert!(state.modals.is_empty());
    assert!(state.composer.is_empty());
    assert!(!state.palette.is_active());
    assert!(state.commands.iter().any(|command| command.name == "model"));
    assert!(state.usage.is_some());
    assert_eq!(state.context.as_ref().map(|c| c.prompt_tokens), Some(100));
}

#[test]
fn composer_width_floors_at_one() {
    let mut state = new_state();
    state.set_viewport(3, 10);
    assert_eq!(state.composer_width(), 1);
    state.set_viewport(0, 0);
    assert_eq!(state.composer_width(), 1);
}

#[test]
fn typing_and_enter_submits_prompt() {
    let mut state = new_state();
    type_text(&mut state, "hello world");
    assert_eq!(state.composer.expanded_text(), "hello world");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "hello world".to_string() }]
    ));
    assert!(state.composer.is_empty());
    assert_eq!(
        state
            .composer
            .history()
            .iter()
            .map(loom_tui::HistoryEntry::plain_text)
            .collect::<Vec<_>>(),
        vec!["hello world".to_string()]
    );
    assert!(!state.palette.is_active());
}

#[test]
fn shift_enter_and_ctrl_j_insert_newline_without_submitting() {
    let mut state = new_state();
    assert!(!state.vim.enabled());

    type_text(&mut state, "line one");
    let shift_enter = KeyStroke::new(KeyCode::Enter, KeyModifiers::SHIFT);
    assert!(press(&mut state, shift_enter).is_empty());
    assert_eq!(state.composer.expanded_text(), "line one\n");

    type_text(&mut state, "line two");
    assert!(press(&mut state, ctrl('j')).is_empty());
    assert_eq!(state.composer.expanded_text(), "line one\nline two\n");

    type_text(&mut state, "line three");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text {
            text: "line one\nline two\nline three".to_string()
        }]
    ));
    assert!(state.composer.is_empty());
}

#[test]
fn shift_enter_and_ctrl_j_work_in_vim_insert_mode() {
    let mut state = new_state();
    state.vim.toggle();
    press(&mut state, ch('i'));
    type_text(&mut state, "a");
    assert!(
        press(
            &mut state,
            KeyStroke::new(KeyCode::Enter, KeyModifiers::SHIFT)
        )
        .is_empty()
    );
    type_text(&mut state, "b");
    assert!(press(&mut state, ctrl('j')).is_empty());
    type_text(&mut state, "c");
    assert_eq!(state.composer.expanded_text(), "a\nb\nc");
    assert_eq!(state.vim.mode(), loom_tui::VimMode::Insert);
}

#[test]
fn submit_scrolls_transcript_to_bottom_and_clears_unseen_output() {
    let mut state = long_state();
    let _ = render(&mut state);
    assert!(state.transcript.is_following());

    // Scroll up and mark output unseen.
    press(&mut state, key(KeyCode::PageUp));
    assert!(!state.transcript.is_following());
    state
        .transcript
        .push_notice("later notice", loom_tui::NoticeLevel::Dim);
    assert!(state.transcript.has_unseen_output());

    // Queue a pending scroll target (as search match selection does) before submit.
    let first_cell_id = state.transcript.cells()[0].id();
    state.transcript.scroll_to_cell(first_cell_id);
    assert!(!state.transcript.is_following());

    // Submitting a prompt must snap back to the tail and drop any pending scroll.
    let effects = submit_text(&mut state, "new prompt");
    assert!(matches!(effects.as_slice(), [Effect::Prompt { .. }]));
    assert!(state.transcript.is_following());
    assert!(!state.transcript.has_unseen_output());

    let _ = render(&mut state);
    assert!(state.transcript.is_following());
    let expected_top = state
        .transcript
        .viewport_total()
        .saturating_sub(state.transcript.viewport_height());
    assert_eq!(state.transcript.viewport_offset(), expected_top);
}

#[test]
fn enter_steers_while_running_and_alt_enter_follows_up() {
    let mut state = new_state();
    state.running = true;
    let effects = submit_text(&mut state, "steer me");
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::Steer,
            ..
        }] if content == &[PromptContent::Text { text: "steer me".to_string() }]
    ));

    state.running = true;
    type_text(&mut state, "later");
    let effects = press(&mut state, alt_enter());
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "later".to_string() }]
    ));

    state.running = false;
    type_text(&mut state, "plain");
    let effects = press(&mut state, alt_enter());
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "plain".to_string() }]
    ));
}

#[test]
fn blank_submit_is_noop() {
    let mut state = new_state();
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    type_text(&mut state, "   ");
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(state.composer.history().is_empty());
}

#[test]
fn ctrl_c_clears_then_arms_then_quits() {
    let mut state = new_state();
    type_text(&mut state, "draft");
    assert!(press(&mut state, ctrl('c')).is_empty());
    assert!(state.composer.is_empty());
    assert!(!state.quit_armed);
    assert!(!state.quit);

    assert!(press(&mut state, ctrl('c')).is_empty());
    assert!(state.quit_armed);
    assert!(state.status_hint.is_some());
    assert!(!state.quit);

    let effects = press(&mut state, ctrl('c'));
    assert_eq!(effects, vec![Effect::Quit]);
    assert!(state.quit);
}

#[test]
fn ctrl_c_clears_attachments_before_arming_quit() {
    let mut state = new_state();
    state.attachments.push(AttachmentChip {
        attachment: attachment_ref(),
        name: "note.txt".to_string(),
    });
    assert!(press(&mut state, ctrl('c')).is_empty());
    assert!(state.attachments.is_empty());
    assert!(!state.quit_armed);

    assert!(press(&mut state, ctrl('c')).is_empty());
    assert!(state.quit_armed);
    assert!(!state.quit);
}

#[test]
fn other_key_disarms_quit_and_clears_hint() {
    let mut state = new_state();
    press(&mut state, ctrl('c'));
    assert!(state.quit_armed);
    assert!(state.quit_armed_at.is_some());

    // F1 opens help and clears the transient quit hint.
    press(&mut state, key(KeyCode::F(1)));
    assert!(!state.quit_armed);
    assert!(state.quit_armed_at.is_none());
    assert!(state.status_hint.is_none());
}

#[test]
fn ctrl_c_cancels_running_turn_before_arming_quit() {
    let mut state = new_state();
    state.running = true;
    let effects = press(&mut state, ctrl('c'));
    assert_eq!(effects, vec![Effect::Cancel]);
    assert!(!state.quit_armed);
    assert!(state.quit_armed_at.is_none());
    assert!(!state.quit);
    assert_eq!(state.status_hint.as_deref(), Some("cancelling turn..."));

    // Once the turn stops, Ctrl+C falls through to arm/quit.
    state.running = false;
    assert!(press(&mut state, ctrl('c')).is_empty());
    assert!(state.quit_armed);
    assert!(state.quit_armed_at.is_some());
    assert_eq!(
        state.status_hint.as_deref(),
        Some("press Ctrl+C again within 2s to quit")
    );
}

#[test]
fn ctrl_d_quits_immediately() {
    let mut state = new_state();
    type_text(&mut state, "text");
    state.composer.editor_mut().set_cursor(0);
    // Non-empty composer forward-deletes instead of quitting.
    let effects = press(&mut state, ctrl('d'));
    assert!(effects.is_empty());
    assert!(!state.quit);
    assert_eq!(state.composer.expanded_text(), "ext");

    // Empty composer quits immediately.
    state.composer.clear();
    let effects = press(&mut state, ctrl('d'));
    assert_eq!(effects, vec![Effect::Quit]);
    assert!(state.quit);
}

#[test]
fn esc_cancels_only_while_running() {
    let mut state = new_state();
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    state.running = true;
    assert_eq!(press(&mut state, key(KeyCode::Esc)), vec![Effect::Cancel]);
}

#[test]
fn ctrl_o_and_ctrl_t_toggle_render_options() {
    let mut state = new_state();
    assert!(press(&mut state, ctrl('o')).is_empty());
    assert!(state.options.tools_expanded);
    assert!(!state.options.thinking_visible);
    assert!(press(&mut state, ctrl('t')).is_empty());
    assert!(state.options.thinking_visible);
    assert!(state.render_options().thinking_visible);
    press(&mut state, ctrl('o'));
    assert!(!state.options.tools_expanded);
}

#[test]
fn help_key_opens_info_modal() {
    let mut state = new_state();
    press(&mut state, key(KeyCode::F(1)));
    match state.modals.top() {
        Some(Modal::Info {
            title,
            body,
            scroll,
        }) => {
            assert_eq!(title, "Help");
            assert_eq!(*scroll, 0);
            assert!(body.contains("/model"));
            assert!(body.contains("/sessions"));
            assert!(body.contains("Keybindings"));
            assert!(
                body.lines()
                    .any(|line| line.contains("Shift+Enter") && line.contains("Ctrl+J")),
                "help should document newline bindings: {body}"
            );
        }
        other => panic!("expected help modal, got {other:?}"),
    }
}

#[test]
fn ctrl_question_mark_opens_help() {
    let mut state = new_state();
    press(
        &mut state,
        KeyStroke::new(KeyCode::Char('/'), KeyModifiers::CONTROL),
    );
    assert!(matches!(state.modals.top(), Some(Modal::Info { .. })));
}

fn long_state() -> loom_tui::AppState {
    let mut messages = Vec::new();
    for i in 0..40 {
        messages.push(entry(
            &format!("u{i}"),
            assistant_message(&format!("assistant message {i}")),
        ));
    }
    state_with(&snapshot_with(messages))
}

#[test]
fn page_keys_scroll_transcript() {
    let mut state = long_state();
    assert!(state.transcript.is_following());
    assert!(press(&mut state, key(KeyCode::PageUp)).is_empty());
    assert!(!state.transcript.is_following());
    state
        .transcript
        .push_notice("new output", loom_tui::NoticeLevel::Dim);
    assert!(state.transcript.has_unseen_output());
    press(&mut state, key(KeyCode::End));
    assert!(state.transcript.is_following());
    press(&mut state, key(KeyCode::Home));
    assert!(!state.transcript.is_following());
    press(&mut state, key(KeyCode::PageDown));
    // PageDown may not reach the bottom in one step from the top.
    assert!(press(&mut state, key(KeyCode::End)).is_empty());
    assert!(state.transcript.is_following());
}

#[test]
fn home_and_end_move_cursor_when_composer_has_text() {
    let mut state = new_state();
    type_text(&mut state, "abc");
    // Move cursor to the start with Home, insert a char, expect it at front.
    press(&mut state, key(KeyCode::Home));
    press(&mut state, ch('X'));
    assert_eq!(state.composer.expanded_text(), "Xabc");
    // End moves to the line end.
    press(&mut state, key(KeyCode::End));
    press(&mut state, ch('Y'));
    assert_eq!(state.composer.expanded_text(), "XabcY");
}

#[test]
fn up_down_browse_history_when_composer_empty() {
    let mut state = new_state();
    submit_text(&mut state, "first");
    submit_text(&mut state, "second");
    press(&mut state, key(KeyCode::Up));
    assert_eq!(state.composer.expanded_text(), "second");
    press(&mut state, key(KeyCode::Up));
    assert_eq!(state.composer.expanded_text(), "first");
    press(&mut state, key(KeyCode::Down));
    assert_eq!(state.composer.expanded_text(), "second");
    press(&mut state, key(KeyCode::Down));
    assert!(state.composer.is_empty());
}

#[test]
fn up_down_move_cursor_when_composer_has_text() {
    let mut state = new_state();
    type_text(&mut state, "line1");
    press(&mut state, ch(' '));
    paste(&mut state, "line2\nline3");
    // With text present Up is delegated to the editor rather than history.
    let before = state.composer.cursor();
    press(&mut state, key(KeyCode::Up));
    assert_ne!(state.composer.cursor(), before);
    assert_eq!(state.composer.expanded_text(), "line1 line2\nline3");
}

#[test]
fn ctrl_z_suspends_when_empty_and_undoes_otherwise() {
    let mut state = new_state();
    assert_eq!(press(&mut state, ctrl('z')), vec![Effect::Suspend]);
    type_text(&mut state, "ab");
    let before = state.composer.expanded_text();
    let effects = press(&mut state, ctrl('z'));
    assert!(effects.is_empty());
    assert_ne!(state.composer.expanded_text(), before);
}

#[test]
fn palette_navigates_completes_and_resets() {
    let mut state = new_state();
    type_text(&mut state, "/");
    assert!(state.palette.is_active());
    press(&mut state, ch('m'));
    press(&mut state, ch('o'));
    assert_eq!(state.palette.matches().len(), 1);
    assert_eq!(state.palette.selected_index(), 0);
    press(&mut state, key(KeyCode::Down));
    assert_eq!(state.palette.selected_index(), 0);
    press(&mut state, key(KeyCode::Down));
    assert_eq!(state.palette.selected_index(), 0);
    press(&mut state, key(KeyCode::Up));
    assert_eq!(state.palette.selected_index(), 0);
    press(&mut state, key(KeyCode::Tab));
    assert_eq!(state.composer.expanded_text(), "/model ");
    assert!(!state.palette.is_active());
}

#[test]
fn palette_enter_completes_and_esc_resets() {
    let mut state = new_state();
    type_text(&mut state, "/hel");
    assert!(state.palette.is_active());
    press(&mut state, key(KeyCode::Enter));
    assert_eq!(state.composer.expanded_text(), "/help ");
    assert!(!state.palette.is_active());
    assert!(state.modals.is_empty());

    let mut state = new_state();
    type_text(&mut state, "/mo");
    press(&mut state, key(KeyCode::Esc));
    assert!(!state.palette.is_active());
    assert_eq!(state.composer.expanded_text(), "/mo");
    // Esc on an idle app with a closed palette emits no effects.
}

#[test]
fn palette_enter_on_exact_match_submits_immediately() {
    let mut state = new_state();
    type_text(&mut state, "/help");
    assert!(state.palette.is_active());
    press(&mut state, key(KeyCode::Enter));
    assert!(!state.palette.is_active());
    assert!(
        !state.modals.is_empty(),
        "Enter on exact /help match must execute immediately instead of leaving '/help '"
    );
}

#[test]
fn palette_enter_on_exact_match_submits_in_vim_insert_mode() {
    let mut state = new_state();
    state.vim.toggle();
    press(&mut state, ch('i'));
    type_text(&mut state, "/help");
    assert!(state.palette.is_active());
    press(&mut state, key(KeyCode::Enter));
    assert!(!state.palette.is_active());
    assert!(
        !state.modals.is_empty(),
        "Enter on exact /help match in Vim insert mode must submit instead of inserting a newline"
    );
}

#[test]
fn esc_with_active_palette_does_not_cancel_running_turn() {
    let mut state = new_state();
    state.running = true;
    type_text(&mut state, "/mo");
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(!state.palette.is_active());
    // A second Esc cancels the turn.
    assert_eq!(press(&mut state, key(KeyCode::Esc)), vec![Effect::Cancel]);
}

#[test]
fn tab_without_palette_is_ignored() {
    let mut state = new_state();
    assert!(press(&mut state, key(KeyCode::Tab)).is_empty());
    assert!(state.composer.is_empty());
}

#[test]
fn paste_inserts_text_and_syncs_palette() {
    let mut state = new_state();
    assert!(paste(&mut state, "/mo").is_empty());
    assert_eq!(state.composer.display_text(), "/mo");
    assert_eq!(state.composer.expanded_text(), "/mo");
    assert!(state.palette.is_active());
    assert_eq!(state.palette.matches().len(), 1);
}

#[test]
fn resize_updates_viewport() {
    let mut state = new_state();
    let effects = state.handle_term(TermInput::Resize {
        width: 120,
        height: 40,
    });
    assert!(effects.is_empty());
    assert_eq!(state.viewport_width, 120);
    assert_eq!(state.viewport_height, 40);
    assert_eq!(state.composer_width(), 116);
}

#[test]
fn focus_events_are_ignored() {
    let mut state = new_state();
    assert!(state.handle_term(TermInput::FocusGained).is_empty());
    assert!(state.handle_term(TermInput::FocusLost).is_empty());
}

#[test]
fn tick_increments_spinner() {
    let mut state = new_state();
    let _ = state.handle_tick();
    let _ = state.handle_tick();
    assert_eq!(state.spinner_tick, 2);
}

#[test]
fn ctrl_c_cancels_open_modal_and_ctrl_d_stays_captured() {
    let mut state = new_state();
    state
        .modals
        .push(loom_tui::app::modal_for_interaction(&approval("int-1")));
    assert!(press(&mut state, ctrl('d')).is_empty());
    assert!(!state.quit);
    assert_eq!(state.modals.len(), 1);

    let effects = press(&mut state, ctrl('c'));
    assert_eq!(effects.len(), 1);
    assert!(!state.quit);
    assert!(!state.quit_armed);
    assert!(state.modals.is_empty());
}

#[test]
fn modal_swallows_composer_input() {
    let mut state = new_state();
    state
        .modals
        .push(loom_tui::app::modal_for_interaction(&approval("int-1")));
    type_text(&mut state, "qqq");
    assert!(state.composer.is_empty());
    assert_eq!(state.modals.len(), 1);
}
