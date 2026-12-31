use super::*;
use crate::app::state::{QUIT_ARM_HINT, QUIT_ARM_TIMEOUT};
use crate::selection::SelectionPoint;
use crate::term::TerminalMode;
use crate::theme::Theme;
use loom_app_client::{Message, SessionInfo, SessionStatus, Snapshot, SnapshotMessage};
use std::time::Duration;

fn test_state(messages: Vec<SnapshotMessage>) -> AppState {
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
    });
    state.terminal_mode = TerminalMode::Fullscreen;
    state
}

#[test]
fn ctrl_c_tier_order_copies_selection_clears_draft_cancels_then_arms_quit() {
    let mut state = test_state(vec![SnapshotMessage {
        entry_id: None,
        message: Message::user("hello world"),
    }]);
    let theme = Theme::dark();
    let _ = state.transcript.render_rows(80, 24, &theme, state.options);
    let cell_id = state.transcript.cells()[0].id();
    state.selection.set_range(
        SelectionPoint {
            cell_id,
            line_index: 0,
            char_offset: 0,
        },
        SelectionPoint {
            cell_id,
            line_index: 0,
            char_offset: 5,
        },
    );
    state.composer.set_text("draft");
    state.running = true;

    let t0 = Instant::now();
    // Tier 1: copy & clear selection without touching draft or running turn.
    let tier1 = state.handle_ctrl_c_at(t0);
    assert!(matches!(tier1.as_slice(), [Effect::CopySelection(text)] if !text.is_empty()));
    assert!(state.selection.is_empty());
    assert_eq!(state.status_hint.as_deref(), Some("copied selection"));
    assert_eq!(state.composer.expanded_text(), "draft");
    assert!(state.running);

    // Tier 2: clear composer draft before cancelling active turn.
    let tier2 = state.handle_ctrl_c_at(t0);
    assert!(tier2.is_empty());
    assert!(state.composer.is_empty());
    assert!(state.running);
    assert!(!state.quit_armed);

    // Tier 3: cancel active running turn before arming quit.
    let tier3 = state.handle_ctrl_c_at(t0);
    assert_eq!(tier3, vec![Effect::Cancel]);
    assert_eq!(state.status_hint.as_deref(), Some("cancelling turn..."));
    assert!(!state.quit_armed);
    assert!(!state.quit);

    // Tier 4: arm quit, expire after QUIT_ARM_TIMEOUT -> re-arm, then confirm inside window.
    state.running = false;
    assert!(state.handle_ctrl_c_at(t0).is_empty());
    assert!(state.quit_armed);
    assert_eq!(state.quit_armed_at, Some(t0));
    assert_eq!(state.status_hint.as_deref(), Some(QUIT_ARM_HINT));

    let expired = t0 + QUIT_ARM_TIMEOUT;
    assert!(state.handle_ctrl_c_at(expired).is_empty());
    assert!(state.quit_armed);
    assert_eq!(state.quit_armed_at, Some(expired));
    assert!(!state.quit);

    let within = expired + QUIT_ARM_TIMEOUT - Duration::from_millis(1);
    assert_eq!(state.handle_ctrl_c_at(within), vec![Effect::Quit]);
    assert!(state.quit);
}

#[test]
fn ctrl_c_in_select_mode_copies_non_empty_selection_and_exits() {
    let mut state = test_state(vec![SnapshotMessage {
        entry_id: None,
        message: Message::user("select me"),
    }]);
    let theme = Theme::dark();
    let _ = state.transcript.render_rows(80, 24, &theme, state.options);
    let cell_id = state.transcript.cells()[0].id();
    let anchor = SelectionPoint {
        cell_id,
        line_index: 0,
        char_offset: 0,
    };
    let head = SelectionPoint {
        cell_id,
        line_index: 0,
        char_offset: 6,
    };
    state.select_mode.enter(Some(head));
    state.selection.set_range(anchor, head);

    let effects = state.handle_key(KeyStroke::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(matches!(effects.as_slice(), [Effect::CopySelection(text)] if !text.is_empty()));
    assert!(!state.select_mode.is_active());
    assert!(state.selection.is_empty());
    assert_eq!(state.status_hint.as_deref(), Some("copied selection"));
}

#[test]
fn ctrl_r_redoes_in_vim_normal_and_visual_modes_instead_of_history_search() {
    let mut state = test_state(Vec::new());
    state.vim.set_enabled(true);
    state.composer.set_text("abc");
    state.composer.editor_mut().set_cursor(0);
    state.handle_key(KeyStroke::char('x'));
    assert_eq!(state.composer.expanded_text(), "bc");
    state.handle_key(KeyStroke::char('u'));
    assert_eq!(state.composer.expanded_text(), "abc");
    assert!(!state.history_search.is_active());

    // Normal mode Ctrl+R performs Vim redo.
    state.handle_key(KeyStroke::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert_eq!(state.composer.expanded_text(), "bc");
    assert!(!state.history_search.is_active());

    // Visual mode Ctrl+R also performs Vim redo and exits Visual.
    state.handle_key(KeyStroke::char('u'));
    state.handle_key(KeyStroke::char('v'));
    assert_eq!(state.vim.mode(), VimMode::Visual);
    state.handle_key(KeyStroke::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert_eq!(state.composer.expanded_text(), "bc");
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert!(!state.history_search.is_active());
}

#[test]
fn ctrl_r_opens_history_search_in_vim_insert_mode_and_when_vim_disabled() {
    let mut state = test_state(Vec::new());
    state.composer.push_history("previous command");
    state.vim.set_enabled(true);
    state.handle_key(KeyStroke::char('i'));
    assert_eq!(state.vim.mode(), VimMode::Insert);
    state.handle_key(KeyStroke::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert!(state.history_search.is_active());

    let mut disabled = test_state(Vec::new());
    disabled.composer.push_history("previous command");
    assert!(!disabled.vim.enabled());
    disabled.handle_key(KeyStroke::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert!(disabled.history_search.is_active());
}

#[test]
fn ctrl_z_in_vim_insert_mode_undoes_and_prevents_dot_repeat_of_undone_text() {
    let mut state = test_state(Vec::new());
    state.vim.set_enabled(true);
    state.composer.set_text("base");
    state.composer.editor_mut().set_cursor(0);
    state.handle_key(KeyStroke::char('A'));
    assert_eq!(state.vim.mode(), VimMode::Insert);
    state.handle_key(KeyStroke::char('!'));
    assert_eq!(state.composer.expanded_text(), "base!");

    state.handle_key(KeyStroke::new(KeyCode::Char('z'), KeyModifiers::CONTROL));
    assert_eq!(state.composer.expanded_text(), "base");

    state.handle_key(KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(state.vim.mode(), VimMode::Normal);
    state.handle_key(KeyStroke::char('.'));
    assert_eq!(state.composer.expanded_text(), "base");
}

#[test]
fn accepting_slash_command_from_palette_triggers_argument_completion() {
    use crate::slash::SlashCommand;
    use loom_app_client::{CommandAction, CommandActionKind, PermissionModeDescriptor, methods};

    let mut state = test_state(Vec::new());
    state
        .capabilities
        .methods
        .push(methods::COMMAND_COMPLETE.to_string());
    state
        .capabilities
        .methods
        .push(methods::SESSION_SET_PERMISSION_MODE.to_string());
    state.capabilities.permission_modes = vec!["ask".to_string(), "auto".to_string()];
    state.capabilities.permission_mode_descriptors = vec![
        PermissionModeDescriptor {
            id: "ask".to_string(),
            label: Some("Ask".to_string()),
            ..Default::default()
        },
        PermissionModeDescriptor {
            id: "auto".to_string(),
            label: Some("Auto".to_string()),
            ..Default::default()
        },
    ];
    let mut mode = SlashCommand::builtin("mode", "Switch permission mode");
    mode.has_completions = true;
    mode.action = Some(CommandAction::new(CommandActionKind::PickPermissionMode));
    let mut theme = SlashCommand::builtin("theme", "Switch theme");
    theme.has_completions = true;
    state.commands = vec![mode, theme];
    state.palette.set_commands(state.commands.clone());

    // Accepting local-completion /mode opens permission mode completion immediately.
    state.composer.set_text("/mo");
    state.sync_palette();
    assert!(state.palette.is_active());
    let effects = state.handle_key(KeyStroke::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), "/mode ");
    assert!(state.command_completion.is_open());
    assert_eq!(state.command_completion.items().len(), 2);

    // Accepting server-completable /theme emits Effect::CompleteCommand.
    state.command_completion.reset();
    state.composer.set_text("/th");
    state.sync_palette();
    let effects = state.handle_key(KeyStroke::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(state.composer.expanded_text(), "/theme ");
    assert!(matches!(
        effects.as_slice(),
        [Effect::CompleteCommand { command, prefix, .. }]
            if command == "theme" && prefix.is_empty()
    ));
}
