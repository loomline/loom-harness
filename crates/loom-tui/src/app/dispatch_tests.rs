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

#[test]
fn ctrl_d_forward_deletes_when_composer_non_empty_and_quits_when_empty() {
    let mut state = test_state(Vec::new());
    state.composer.set_text("abc");
    state.composer.editor_mut().set_cursor(1);
    let effects = state.handle_key(KeyStroke::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert!(effects.is_empty());
    assert!(!state.quit);
    assert_eq!(state.composer.expanded_text(), "ac");

    // At EOL on non-empty composer, Ctrl+D is a no-op and does not quit.
    state.composer.editor_mut().set_cursor(2);
    let effects = state.handle_key(KeyStroke::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert!(effects.is_empty());
    assert!(!state.quit);
    assert_eq!(state.composer.expanded_text(), "ac");

    // Empty composer quits.
    state.composer.clear();
    let effects = state.handle_key(KeyStroke::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
    assert_eq!(effects, vec![Effect::Quit]);
    assert!(state.quit);
}

#[test]
fn alt_backspace_kills_prev_word_when_non_empty_and_removes_attachment_when_empty() {
    use crate::app::AttachmentChip;
    let mut state = test_state(Vec::new());
    state.attachments.push(AttachmentChip {
        name: "note.png".to_string(),
        attachment: loom_app_client::AttachmentRef {
            artifact_ref: loom_app_client::ArtifactRef {
                id: "att-1".to_string(),
                location: "blobs/att-1".to_string(),
                bytes: 10,
                sha256: None,
            },
            name: "note.png".to_string(),
            media_type: "image/png".to_string(),
            bytes: 10,
            sha256: "00".repeat(32),
            kind: loom_app_client::MediaKind::Image,
        },
    });
    state.composer.set_text("hello world");
    let effects = state.handle_key(KeyStroke::new(KeyCode::Backspace, KeyModifiers::ALT));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), "hello ");
    assert_eq!(state.attachments.len(), 1);

    state.composer.clear();
    let effects = state.handle_key(KeyStroke::new(KeyCode::Backspace, KeyModifiers::ALT));
    assert!(effects.is_empty());
    assert!(state.attachments.is_empty());
}

#[test]
fn tab_complete_reopens_slash_reopens_at_and_triggers_unprefixed_paths() {
    use crate::slash::SlashCommand;
    use loom_app_client::{FileSearchMatch, FileSearchResult};

    let mut state = test_state(Vec::new());
    state
        .capabilities
        .methods
        .push(loom_app_client::methods::FILES_SEARCH.to_string());
    state
        .capabilities
        .methods
        .push(loom_app_client::methods::FILES_SEARCH_CANCEL.to_string());
    state.commands = vec![
        SlashCommand::builtin("help", "Help"),
        SlashCommand::builtin("diagnostics", "Diagnostics"),
    ];
    state.palette.set_commands(state.commands.clone());

    // Dismissed unique slash match accepts on Tab.
    state.composer.set_text("/hel");
    state.sync_palette();
    state.palette.reset();
    let _ = state.handle_key(KeyStroke::new(KeyCode::Tab, KeyModifiers::NONE));
    assert_eq!(state.composer.expanded_text(), "/help ");

    // Dismissed `@` token reopens and emits immediate FileSearch on Tab.
    state.composer.set_text("@src/li");
    let _ = state.sync_file_search();
    let _ = state.file_search.dismiss();
    assert!(!state.file_search.is_open());
    let effects = state.handle_key(KeyStroke::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(state.file_search.is_open());
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::FileSearch { query, .. } if query == "src/li"
    )));

    // Unprefixed `./` path triggers FileSearch on Tab and accepts without `@`.
    state.file_search.reset();
    state.composer.set_text("edit ./src/ma");
    let effects = state.handle_key(KeyStroke::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(state.file_search.is_open());
    assert!(state.file_search.is_unprefixed());
    let search_id = state
        .file_search
        .active_search_id()
        .expect("search id")
        .to_string();
    assert!(effects.iter().any(|e| matches!(
        e,
        Effect::FileSearch { query, .. } if query == "src/ma"
    )));
    assert!(state.file_search.apply_result(
        &search_id,
        "src/ma",
        Ok(FileSearchResult {
            search_id: search_id.clone(),
            query: "src/ma".to_string(),
            matches: vec![FileSearchMatch {
                path: "src/main/".to_string(),
                score: 10,
                indices: vec![],
            }],
            truncated: false,
        })
    ));
    let _ = state.handle_key(KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(state.composer.expanded_text(), "edit ./src/main/");
}

#[test]
fn palette_page_up_and_page_down_jump_by_page_clamped() {
    use crate::slash::SlashCommand;

    let mut state = test_state(Vec::new());
    let cmds: Vec<SlashCommand> = (0..20)
        .map(|i| SlashCommand::builtin(format!("cmd{i:02}"), "desc"))
        .collect();
    state.commands = cmds.clone();
    state.palette.set_commands(cmds);
    state.composer.set_text("/");
    state.sync_palette();
    assert_eq!(state.palette.selected_index(), 0);

    let _ = state.handle_key(KeyStroke::new(KeyCode::PageDown, KeyModifiers::NONE));
    assert_eq!(state.palette.selected_index(), 8);
    let _ = state.handle_key(KeyStroke::new(KeyCode::PageDown, KeyModifiers::NONE));
    assert_eq!(state.palette.selected_index(), 16);
    let _ = state.handle_key(KeyStroke::new(KeyCode::PageDown, KeyModifiers::NONE));
    assert_eq!(state.palette.selected_index(), 19);
    let _ = state.handle_key(KeyStroke::new(KeyCode::PageUp, KeyModifiers::NONE));
    assert_eq!(state.palette.selected_index(), 11);
    let _ = state.handle_key(KeyStroke::new(KeyCode::PageUp, KeyModifiers::NONE));
    assert_eq!(state.palette.selected_index(), 3);
    let _ = state.handle_key(KeyStroke::new(KeyCode::PageUp, KeyModifiers::NONE));
    assert_eq!(state.palette.selected_index(), 0);
}

#[test]
fn vim_edits_after_history_recall_exit_history_browsing() {
    // Normal-mode edit exits history browsing.
    let mut state = test_state(Vec::new());
    state.vim.set_enabled(true);
    state.composer.push_history("older prompt");
    state.composer.push_history("latest prompt");
    assert!(state.composer.history_prev());
    assert_eq!(state.composer.history_index(), Some(1));
    state.composer.editor_mut().set_cursor(0);
    state.handle_key(KeyStroke::char('x'));
    assert_eq!(state.composer.expanded_text(), "atest prompt");
    assert_eq!(state.composer.history_index(), None);
    state.handle_key(KeyStroke::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(state.composer.expanded_text(), "atest prompt");

    // Insert-mode edit exits history browsing.
    let mut state = test_state(Vec::new());
    state.vim.set_enabled(true);
    state.composer.push_history("older prompt");
    state.composer.push_history("latest prompt");
    assert!(state.composer.history_prev());
    assert_eq!(state.composer.history_index(), Some(1));
    state.handle_key(KeyStroke::char('A'));
    state.handle_key(KeyStroke::char('!'));
    assert_eq!(state.composer.expanded_text(), "latest prompt!");
    assert_eq!(state.composer.history_index(), None);
    state.handle_key(KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE));
    state.handle_key(KeyStroke::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(state.composer.expanded_text(), "latest prompt!");

    // Insert-mode Enter exits history browsing.
    let mut state = test_state(Vec::new());
    state.vim.set_enabled(true);
    state.composer.push_history("latest prompt");
    assert!(state.composer.history_prev());
    assert_eq!(state.composer.history_index(), Some(0));
    state.handle_key(KeyStroke::char('A'));
    state.handle_key(KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(state.composer.expanded_text(), "latest prompt\n");
    assert_eq!(state.composer.history_index(), None);
}

#[test]
fn alt_backspace_in_vim_insert_clears_repeat_capture_and_exits_history() {
    let mut state = test_state(Vec::new());
    state.vim.set_enabled(true);
    state.handle_key(KeyStroke::char('i'));
    assert_eq!(state.vim.mode(), VimMode::Insert);
    for ch in "hello world".chars() {
        state.handle_key(KeyStroke::char(ch));
    }
    assert_eq!(state.composer.expanded_text(), "hello world");

    state.handle_key(KeyStroke::new(KeyCode::Backspace, KeyModifiers::ALT));
    assert_eq!(state.composer.expanded_text(), "hello ");

    state.handle_key(KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(state.vim.mode(), VimMode::Normal);
    state.handle_key(KeyStroke::char('.'));
    assert_eq!(state.composer.expanded_text(), "hello ");

    // After history recall, Alt+Backspace in Vim Insert exits history browsing.
    state.composer.push_history("first second");
    state.composer.clear();
    state.handle_key(KeyStroke::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(state.composer.history_index(), Some(0));
    state.handle_key(KeyStroke::char('A'));
    state.handle_key(KeyStroke::new(KeyCode::Backspace, KeyModifiers::ALT));
    assert_eq!(state.composer.expanded_text(), "first ");
    assert_eq!(state.composer.history_index(), None);
}

#[test]
fn expired_escape_flush_exits_history_browsing() {
    let mut state = test_state(Vec::new());
    state.vim.set_settings(
        crate::vim::VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string())),
    );
    state.composer.push_history("older prompt");
    state.composer.push_history("latest prompt");

    state.handle_key(KeyStroke::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(state.composer.history_index(), Some(1));
    assert_eq!(state.composer.expanded_text(), "latest prompt");

    state.handle_key(KeyStroke::char('A'));
    assert_eq!(state.vim.mode(), VimMode::Insert);
    state.handle_key(KeyStroke::char('j'));
    assert!(state.vim.has_escape_pending());

    let _ = state.handle_tick_at(Instant::now() + Duration::from_millis(300));
    assert_eq!(state.composer.expanded_text(), "latest promptj");
    assert_eq!(state.composer.history_index(), None);

    state.handle_key(KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE));
    state.handle_key(KeyStroke::new(KeyCode::Down, KeyModifiers::NONE));
    assert_eq!(state.composer.expanded_text(), "latest promptj");
}

#[test]
fn empty_paste_flushing_pending_escape_exits_history_browsing() {
    let mut state = test_state(Vec::new());
    state.vim.set_settings(
        crate::vim::VimSettings::enabled(true).with_escape_sequence(Some("jj".to_string())),
    );
    state.composer.push_history("older prompt");
    state.composer.push_history("latest prompt");

    state.handle_key(KeyStroke::new(KeyCode::Up, KeyModifiers::NONE));
    assert_eq!(state.composer.history_index(), Some(1));
    state.handle_key(KeyStroke::char('A'));
    state.handle_key(KeyStroke::char('j'));
    assert!(state.vim.has_escape_pending());

    let _ = state.handle_paste("");
    assert_eq!(state.composer.expanded_text(), "latest promptj");
    assert_eq!(state.composer.history_index(), None);
}

#[test]
fn read_only_blocks_agent_strip_cancel_and_model_or_thinking_picker_confirm() {
    use loom_app_client::{ModelSummary, SubsessionDescriptor, SubsessionPhase, SubsessionState};

    let mut state = test_state(Vec::new());
    state.read_only = true;
    state.subsessions.push(SubsessionDescriptor {
        child_session_id: "child-1".to_string(),
        parent_session_id: "s1".to_string(),
        root_session_id: Some("s1".to_string()),
        label: "worker".to_string(),
        description: String::new(),
        state: SubsessionState::Running,
        pause_reason: None,
        phase: SubsessionPhase::Running,
        started_at_ms: Some(1),
        ended_at_ms: None,
        duration_ms: None,
        model: None,
        color: None,
        tool_use_id: None,
        pending_approvals: 0,
        interactive: true,
        depth: Some(1),
        usage: None,
        last_activity_at_ms: None,
        current_activity: None,
        error: None,
    });
    state.focus_agent_strip();
    let entries = state.agent_strip_entries();
    let child_idx = entries
        .iter()
        .position(|e| e.session_id == "child-1")
        .expect("child entry present");
    state.agent_strip.selected = child_idx;
    let effects = state.handle_key(KeyStroke::char('x'));
    assert!(
        effects.is_empty(),
        "read_only tab must refuse 'x' cancel in agent strip, got {effects:?}"
    );
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|h| h.contains("read-only")),
        "expected read-only rejection hint, got {:?}",
        state.status_hint
    );

    // ModelPicker confirmation is blocked on read_only tab.
    state.modals.push(super::super::modals::Modal::ModelPicker {
        models: vec![ModelSummary {
            id: "m-new".to_string(),
            provider: "p".to_string(),
            api: None,
            context_window: 8192,
            max_output_tokens: 1024,
            capabilities: None,
            pricing: None,
            base_url_override: None,
            context_window_overridden: Some(false),
        }],
        selected: 0,
        filter: crate::editor::Composer::new(),
        current: Some("m-old".to_string()),
        current_provider: Some("p".to_string()),
    });
    let model_effects = state.handle_key(KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        model_effects.is_empty(),
        "read_only tab must refuse ModelPicker confirm, got {model_effects:?}"
    );

    // ThinkingPicker confirmation is blocked on read_only tab.
    state.modals.clear();
    state
        .modals
        .push(super::super::modals::Modal::ThinkingPicker {
            current: Some("low".to_string()),
            selected: 1,
            options: vec!["low".to_string(), "high".to_string()],
        });
    let think_effects = state.handle_key(KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        think_effects.is_empty(),
        "read_only tab must refuse ThinkingPicker confirm, got {think_effects:?}"
    );
}

#[test]
fn session_picker_blocks_rename_and_delete_on_read_only_tab() {
    use loom_app_client::SessionListEntry;

    let mut state = test_state(Vec::new());
    state.read_only = true;
    state
        .modals
        .push(super::super::modals::Modal::SessionPicker {
            entries: vec![SessionListEntry {
                session_id: "s-other".to_string(),
                name: Some("old".to_string()),
                leaf: None,
                entry_count: 2,
                message_count: 1,
                updated_at: None,
                model: None,
                last_user_message: None,
                status: None,
                resumable: false,
                relationship: None,
                subsession: None,
            }],
            loading: false,
            load_id: 1,
            filter: crate::editor::Composer::new(),
            selected: 0,
            mode: super::super::modals::PickerMode::Browse,
            current_session: Some("s1".to_string()),
        });

    // Trigger rename: 'r', type 'x', Enter.
    let _ = state.handle_key(KeyStroke::char('r'));
    let _ = state.handle_key(KeyStroke::char('x'));
    let rename_effects = state.handle_key(KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        rename_effects.is_empty(),
        "read_only tab must block session rename, got {rename_effects:?}"
    );
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|h| h.contains("read-only")),
        "expected read-only rejection hint for rename, got {:?}",
        state.status_hint
    );

    // Trigger delete: 'd', 'y'.
    state.status_hint = None;
    let _ = state.handle_key(KeyStroke::char('d'));
    let delete_effects = state.handle_key(KeyStroke::char('y'));
    assert!(
        delete_effects.is_empty(),
        "read_only tab must block session delete, got {delete_effects:?}"
    );
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|h| h.contains("read-only")),
        "expected read-only rejection hint for delete, got {:?}",
        state.status_hint
    );
}

#[test]
fn read_only_extension_ui_submit_resets_submitting_and_esc_cleans_pending() {
    use loom_app_client::{ClientEvent, ExtensionUiShowParams, UiAction, UiDocument, UiNode};

    let show = ExtensionUiShowParams {
        session_id: "s1".to_string(),
        request_id: "req-ro".to_string(),
        extension: "ext-test".to_string(),
        generation: 1,
        document: UiDocument {
            title: Some("Confirm".to_string()),
            body: vec![UiNode::Text {
                text: "Proceed?".to_string(),
                link: None,
            }],
            actions: vec![UiAction {
                id: "ok".to_string(),
                label: "OK".to_string(),
                style: Default::default(),
            }],
        },
    };

    let mut state = test_state(Vec::new());
    state.read_only = true;
    let _ = state.handle_client_event(ClientEvent::ExtensionUiShow(show.clone()));
    assert!(state.modals.has_extension_ui("req-ro"));
    assert!(state.pending_extension_ui.contains_key("req-ro"));

    // Submitting on a read-only tab drops the RPC, emits the read-only hint,
    // and resets submitting = false so the modal is not wedged.
    let submit_effects = state.handle_key(KeyStroke::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        submit_effects.is_empty(),
        "read_only tab must drop ExtensionUiResolve submit, got {submit_effects:?}"
    );
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|h| h.contains("read-only")),
        "expected read-only hint on submit, got {:?}",
        state.status_hint
    );
    match state.modals.extension_ui_mut("req-ro") {
        Some(super::super::modals::Modal::ExtensionUi { submitting, .. }) => {
            assert!(
                !*submitting,
                "ExtensionUi modal must not remain stuck in submitting=true on read-only tab"
            );
        }
        other => panic!("expected open ExtensionUi modal, got {other:?}"),
    }

    // Cancelling via Esc on a read-only tab removes pending_extension_ui
    // without stranding cancelling = true.
    state.status_hint = None;
    let cancel_effects = state.handle_key(KeyStroke::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        cancel_effects.is_empty(),
        "read_only tab must drop ExtensionUiResolve cancel, got {cancel_effects:?}"
    );
    assert!(
        !state.modals.has_extension_ui("req-ro"),
        "Esc should close the ExtensionUi modal locally"
    );
    assert!(
        !state.pending_extension_ui.contains_key("req-ro"),
        "read_only Esc must remove pending_extension_ui instead of stranding cancelling=true"
    );
    assert!(
        state
            .status_hint
            .as_deref()
            .is_some_and(|h| h.contains("read-only")),
        "expected read-only hint on Esc, got {:?}",
        state.status_hint
    );
}
