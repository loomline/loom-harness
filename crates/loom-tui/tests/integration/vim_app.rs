use crate::app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{FileSearchMatch, FileSearchResult, PromptContent, StreamingBehavior};
use loom_tui::{
    Action, Context, Effect, FILE_SEARCH_DEBOUNCE_TICKS, KeyStroke, Modal, RpcOutcome, VimMode,
    VimSettings, app::modal_for_interaction, default_keymap,
};

fn vim_state() -> loom_tui::AppState {
    let mut state = new_state();
    state.set_vim_settings(VimSettings::enabled(true));
    state
}

fn esc() -> KeyStroke {
    key(KeyCode::Esc)
}

fn alt_v() -> KeyStroke {
    KeyStroke::new(KeyCode::Char('v'), KeyModifiers::ALT)
}

fn found(path: &str, indices: &[usize]) -> FileSearchMatch {
    FileSearchMatch {
        path: path.to_string(),
        score: 10,
        indices: indices.to_vec(),
    }
}

#[test]
fn normal_insert_and_visual_keys_route_through_vim() {
    let mut state = vim_state();
    assert_eq!(state.vim.mode(), VimMode::Normal);

    // Normal-mode keys drive the state machine instead of inserting text.
    press(&mut state, ch('x'));
    assert!(state.composer.is_empty());

    press(&mut state, ch('i'));
    assert_eq!(state.vim.mode(), VimMode::Insert);
    type_text(&mut state, "hello");
    assert_eq!(state.composer.expanded_text(), "hello");
    press(&mut state, esc());
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert_eq!(state.composer.cursor(), 4);

    press(&mut state, ch('0'));
    press(&mut state, ch('x'));
    assert_eq!(state.composer.expanded_text(), "ello");
    assert_eq!(state.composer.cursor(), 0);

    press(&mut state, ch('v'));
    press(&mut state, ch('l'));
    assert_eq!(state.vim.mode(), VimMode::Visual);
    press(&mut state, ch('d'));
    assert_eq!(state.composer.expanded_text(), "lo");
    assert_eq!(state.vim.mode(), VimMode::Normal);

    press(&mut state, ch('u'));
    assert_eq!(state.composer.expanded_text(), "ello");
}

#[test]
fn insert_enter_inserts_newline_and_normal_enter_submits() {
    let mut state = vim_state();
    press(&mut state, ch('i'));
    type_text(&mut state, "line1");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), "line1\n");
    assert_eq!(state.vim.mode(), VimMode::Insert);
    type_text(&mut state, "line2");
    assert_eq!(state.composer.expanded_text(), "line1\nline2");

    press(&mut state, esc());
    assert_eq!(state.vim.mode(), VimMode::Normal);
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "line1\nline2".to_string() }]
    ));
    assert!(state.composer.is_empty());
    assert_eq!(state.vim.mode(), VimMode::Normal);
}

#[test]
fn alt_enter_and_custom_vim_submit_binding_still_submit_in_insert() {
    let mut state = vim_state();
    press(&mut state, ch('i'));
    type_text(&mut state, "queued");
    let effects = press(&mut state, alt_enter());
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "queued".to_string() }]
    ));
    assert_eq!(state.vim.mode(), VimMode::Normal);

    let mut keymap = default_keymap();
    keymap
        .bind(Context::Vim, KeyStroke::ctrl('s'), Action::Submit)
        .expect("vim override binds");
    let mut state = vim_state();
    state.set_keymap(keymap);
    press(&mut state, ch('i'));
    type_text(&mut state, "custom");
    let effects = press(&mut state, ctrl('s'));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "custom".to_string() }]
    ));
    assert_eq!(state.vim.mode(), VimMode::Normal);
}

#[test]
fn toggle_vim_action_and_slash_command() {
    let mut state = new_state();
    assert!(!state.vim.enabled());
    assert!(press(&mut state, alt_v()).is_empty());
    assert!(state.vim.enabled());
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert_eq!(state.status_hint.as_deref(), Some("vim: on"));
    assert!(press(&mut state, alt_v()).is_empty());
    assert!(!state.vim.enabled());
    assert_eq!(state.status_hint.as_deref(), Some("vim: off"));

    let mut state = new_state();
    assert!(type_text_and_slash(&mut state, "/vim on").is_empty());
    assert!(state.vim.enabled());
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert_eq!(state.status_hint.as_deref(), Some("vim: on"));

    let mut state = new_state();
    assert!(type_text_and_slash(&mut state, "/vim off").is_empty());
    assert!(!state.vim.enabled());
    assert_eq!(state.status_hint.as_deref(), Some("vim: off"));

    let mut state = new_state();
    assert!(type_text_and_slash(&mut state, "/vim").is_empty());
    assert!(state.vim.enabled());
    assert_eq!(state.status_hint.as_deref(), Some("vim: on"));

    let mut state = new_state();
    assert!(type_text_and_slash(&mut state, "/vim maybe").is_empty());
    assert!(!state.vim.enabled());
    assert!(render(&mut state).contains("usage: /vim [on|off]"));
}

fn type_text_and_slash(state: &mut loom_tui::AppState, line: &str) -> Vec<Effect> {
    run_slash(state, line)
}

#[test]
fn slash_vim_off_can_be_submitted_from_vim_normal_mode() {
    let mut state = vim_state();
    // Type the command in Insert mode, leave Insert with Esc, and submit in Normal.
    press(&mut state, ch('i'));
    type_text(&mut state, "/vim off");
    press(&mut state, esc());
    assert_eq!(state.vim.mode(), VimMode::Normal);
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert!(!state.vim.enabled());
    assert_eq!(state.status_hint.as_deref(), Some("vim: off"));
}

#[test]
fn configured_two_character_escape_sequence() {
    let mut state = new_state();
    state.set_vim_settings(VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string())));
    press(&mut state, ch('i'));
    type_text(&mut state, "a");
    assert!(press(&mut state, ch('j')).is_empty());
    assert_eq!(state.vim.mode(), VimMode::Insert);
    assert_eq!(state.composer.expanded_text(), "a");
    assert!(press(&mut state, ch('j')).is_empty());
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert_eq!(state.composer.expanded_text(), "a");
    assert_eq!(state.composer.cursor(), 0);

    let mut state = new_state();
    state.set_vim_settings(VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string())));
    press(&mut state, ch('i'));
    press(&mut state, ch('j'));
    press(&mut state, ch('k'));
    assert_eq!(state.composer.expanded_text(), "jk");
    press(&mut state, esc());
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert_eq!(state.composer.expanded_text(), "jk");
}

#[test]
fn external_editor_effect_and_vim_context_override() {
    let mut state = vim_state();
    assert_eq!(
        press(&mut state, ctrl('g')),
        vec![Effect::OpenExternalEditor]
    );

    let mut keymap = default_keymap();
    keymap
        .bind(
            Context::Vim,
            KeyStroke::char('g'),
            Action::OpenExternalEditor,
        )
        .expect("vim override binds");
    let mut state = vim_state();
    state.set_keymap(keymap);
    // The Vim-context binding wins over the built-in `g` prefix handling.
    assert_eq!(press(&mut state, ch('g')), vec![Effect::OpenExternalEditor]);
}

#[test]
fn reserved_ctrl_keys_keep_working_with_vim_enabled() {
    let mut state = vim_state();
    assert_eq!(press(&mut state, ctrl('z')), vec![Effect::Suspend]);

    press(&mut state, ch('i'));
    type_text(&mut state, "draft");
    assert!(press(&mut state, ctrl('z')).is_empty());
    assert_eq!(state.composer.expanded_text(), "");
    assert_eq!(state.vim.mode(), VimMode::Insert);

    type_text(&mut state, "again");
    let effects = press(&mut state, ctrl('c'));
    assert!(effects.is_empty());
    assert!(state.composer.is_empty());
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert!(!state.quit_armed);

    let effects = press(&mut state, ctrl('d'));
    assert_eq!(effects, vec![Effect::Quit]);
    assert!(state.quit);
}

#[test]
fn history_and_palette_precedence_work_when_vim_enabled() {
    let mut state = vim_state();
    press(&mut state, ch('i'));
    type_text(&mut state, "first");
    press(&mut state, esc());
    assert!(press(&mut state, key(KeyCode::Enter)).len() == 1);
    assert_eq!(state.vim.mode(), VimMode::Normal);

    // Normal Up with an empty composer browses history without leaving Normal.
    press(&mut state, key(KeyCode::Up));
    assert_eq!(state.composer.expanded_text(), "first");
    assert_eq!(state.vim.mode(), VimMode::Normal);
    press(&mut state, key(KeyCode::Down));
    assert!(state.composer.is_empty());

    // Insert-mode palette completion keeps Insert active and clears pending checks.
    let mut state = vim_state();
    press(&mut state, ch('i'));
    type_text(&mut state, "/mo");
    assert!(state.palette.is_active());
    press(&mut state, key(KeyCode::Tab));
    assert!(!state.palette.is_active());
    assert_eq!(state.composer.expanded_text(), "/model ");
    assert_eq!(state.vim.mode(), VimMode::Insert);
}

#[test]
fn reconcile_clears_pending_operator_and_visual_anchor_after_undo() {
    let mut state = vim_state();
    // Establish two distinct undo checkpoints: "xy", then "xyz".
    press(&mut state, ch('i'));
    type_text(&mut state, "xy");
    press(&mut state, esc());
    press(&mut state, ch('a'));
    type_text(&mut state, "z");
    press(&mut state, esc());
    assert_eq!(state.composer.expanded_text(), "xyz");

    // Enter pending delete operator, then undo externally (Ctrl+Z path calls reconcile).
    press(&mut state, ch('d'));
    press(
        &mut state,
        KeyStroke::new(KeyCode::Char('z'), KeyModifiers::CONTROL),
    );
    assert_eq!(state.composer.expanded_text(), "xy");
    press(&mut state, ch('h'));
    assert_eq!(
        state.composer.expanded_text(),
        "xy",
        "h after Ctrl+Z with pending d must not execute stale dh delete"
    );

    // Visual mode is exited cleanly on Ctrl+Z undo.
    press(&mut state, ch('v'));
    assert_eq!(state.vim.mode(), VimMode::Visual);
    press(
        &mut state,
        KeyStroke::new(KeyCode::Char('z'), KeyModifiers::CONTROL),
    );
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert!(
        state
            .vim
            .visual_selection_range(state.composer.editor())
            .is_none()
    );
}

#[test]
fn non_editing_action_in_vim_insert_preserves_dot_repeat() {
    let mut state = vim_state();
    press(&mut state, ch('i'));
    type_text(&mut state, "hi");
    // Toggle thinking (Ctrl+T) is a non-editing action that runs vim.reconcile() while in Insert.
    let _ = press(&mut state, ctrl('t'));
    assert_eq!(state.vim.mode(), VimMode::Insert);
    type_text(&mut state, "!");
    press(&mut state, esc());
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert_eq!(state.composer.expanded_text(), "hi!");

    press(&mut state, ch('.'));
    assert_eq!(
        state.composer.expanded_text(),
        "hihi!!",
        "non-editing action in Insert mode must not reset insert capture for `.` repeat"
    );
}

#[test]
fn file_search_insertion_works_in_vim_insert_mode() {
    let mut state = vim_state();
    press(&mut state, ch('i'));
    type_text(&mut state, "open @main");
    assert!(state.file_search.is_open());
    for _ in 0..FILE_SEARCH_DEBOUNCE_TICKS {
        let _ = state.handle_tick();
    }
    let search_id = state
        .file_search
        .active_search_id()
        .expect("search id")
        .to_string();
    state.apply_rpc(RpcOutcome::FileSearch {
        search_id: search_id.clone(),
        query: "main".to_string(),
        result: Ok(FileSearchResult {
            search_id,
            query: "main".to_string(),
            matches: vec![found("src/main.rs", &[0, 1, 4])],
            truncated: false,
        }),
    });
    press(&mut state, key(KeyCode::Tab));
    assert!(!state.file_search.is_open());
    assert!(
        state.composer.expanded_text().contains("@src/main.rs"),
        "{}",
        state.composer.expanded_text()
    );
    assert_eq!(state.vim.mode(), VimMode::Insert);
    press(&mut state, esc());
    assert_eq!(state.vim.mode(), VimMode::Normal);
}

#[test]
fn modal_capture_takes_precedence_over_vim() {
    let mut state = vim_state();
    push_modal(&mut state);
    press(&mut state, ch('i'));
    assert!(state.composer.is_empty());
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert_eq!(state.modals.len(), 1);
}

fn push_modal(state: &mut loom_tui::AppState) {
    state.modals.push(modal_for_interaction(&approval("int-1")));
}

#[test]
fn keymap_report_lists_vim_actions() {
    let mut state = new_state();
    assert!(run_slash(&mut state, "/keymap").is_empty());
    match state.modals.top() {
        Some(Modal::Info { body, .. }) => {
            assert!(body.contains("toggle_vim"), "{body}");
            assert!(body.contains("open_external_editor"), "{body}");
        }
        other => panic!("expected keymap info modal, got {other:?}"),
    }
}
