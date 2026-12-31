use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    CommandAction, CommandActionKind, CommandInfo, CommandKind, CommandOutputAction,
    CompactionOutcome, CompactionTrigger, ContextUsage, InteractionKind, Message,
    PendingInteraction, ServerCapabilities, SessionEvent, SessionHistoryResult, SessionInfo,
    SessionListEntry, SessionRelationship, SessionStatus, SessionTreeNode, SessionTreeResult,
    Snapshot, SnapshotMessage, methods,
};
use loom_tui::editor::Composer;
use loom_tui::input::{KeyStroke, TermInput};
use loom_tui::keymap::{Context, default_keymap};
use loom_tui::term::TerminalMode;
use loom_tui::theme::Theme;
use loom_tui::view::compose;
use loom_tui::{
    Action, AppState, CellKind, CloseTabChoice, Effect, ForkChoice, Modal, PickerMode, RpcOutcome,
    TabBarState, TabSummary, TreeFilterMode, filter_sessions,
};
use ratatui::layout::Rect;
use serde_json::json;

const SESSION: &str = "session-1";

fn empty_snapshot() -> Snapshot {
    Snapshot {
        session_id: SESSION.to_string(),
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
    }
}

fn new_state() -> AppState {
    let mut state = AppState::from_snapshot(&empty_snapshot());
    state.terminal_mode = TerminalMode::Fullscreen;
    state.set_viewport(80, 24);
    state.set_capabilities(ServerCapabilities {
        methods: vec![
            methods::SESSION_LIST.to_string(),
            methods::SESSION_TREE.to_string(),
            methods::SESSION_HISTORY.to_string(),
            methods::SESSION_COMPACT.to_string(),
        ],
        ..Default::default()
    });
    state.set_commands(vec![
        CommandInfo {
            name: "sessions".to_string(),
            description: "List and resume sessions".to_string(),
            kind: CommandKind::Builtin,
            source: None,
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: Some(CommandAction::new(CommandActionKind::PickSession)),
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        },
        CommandInfo {
            name: "compact".to_string(),
            description: "Compact context".to_string(),
            kind: CommandKind::Builtin,
            source: None,
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: Some(CommandAction::new(CommandActionKind::Compact)),
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        },
    ]);
    state
}

fn press(state: &mut AppState, key: KeyStroke) -> Vec<Effect> {
    state.handle_term(TermInput::Key(key))
}

fn ch(c: char) -> KeyStroke {
    KeyStroke::new(KeyCode::Char(c), KeyModifiers::NONE)
}

fn key(code: KeyCode) -> KeyStroke {
    KeyStroke::new(code, KeyModifiers::NONE)
}

fn run_slash(state: &mut AppState, text: &str) -> Vec<Effect> {
    state.composer.set_text(text);
    press(state, key(KeyCode::Enter))
}

fn render_text(state: &mut AppState, width: u16, height: u16) -> String {
    let theme = Theme::dark();
    let scene = compose(state, Rect::new(0, 0, width, height), &theme);
    let mut lines = Vec::new();
    if let Some(capsule) = scene.capsule {
        for line in capsule.lines {
            lines.push(line_text(&line));
        }
    }
    if let Some(tab_bar) = scene.tab_bar {
        for line in tab_bar.lines {
            lines.push(line_text(&line));
        }
    }
    for row in scene.transcript.rows {
        lines.push(line_text(&row.line));
    }
    for overlay in scene.overlays {
        for line in overlay.lines {
            lines.push(line_text(&line));
        }
    }
    if let Some(footer) = scene.footer {
        for line in footer.lines {
            lines.push(line_text(&line));
        }
    }
    lines.join("\n")
}

fn line_text(line: &ratatui::text::Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

fn tree_node(
    id: &str,
    parent_id: Option<&str>,
    kind: &str,
    role: Option<&str>,
    label: &str,
    summary: Option<&str>,
) -> SessionTreeNode {
    SessionTreeNode {
        id: id.to_string(),
        parent_id: parent_id.map(str::to_string),
        kind: kind.to_string(),
        role: role.map(str::to_string),
        label: Some(label.to_string()),
        user_label: None,
        summary: summary.map(str::to_string),
        on_path: true,
    }
}

fn open_tree(state: &mut AppState, tree: SessionTreeResult, selected: usize) {
    state.modals.push(Modal::TreePicker {
        tree: Some(tree),
        selected,
        collapsed: BTreeSet::new(),
        filter_mode: TreeFilterMode::Default,
        filter: Composer::new(),
        searching: false,
        error: None,
    });
}

#[test]
fn tree_linear_chain_keeps_constant_visual_column() {
    let mut nodes = Vec::new();
    for i in 0..25 {
        let id = format!("n{i}");
        let parent = (i > 0).then(|| format!("n{}", i - 1));
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        nodes.push(tree_node(
            &id,
            parent.as_deref(),
            "message",
            Some(role),
            &format!("turn {i}"),
            None,
        ));
    }
    let tree = SessionTreeResult {
        session_id: SESSION.to_string(),
        leaf: Some("n24".to_string()),
        active_path: Vec::new(),
        nodes,
    };
    let mut state = new_state();
    open_tree(&mut state, tree, 24);
    let rendered = render_text(&mut state, 80, 30);
    // Single-child chains never add branch connectors or indent overflow.
    assert!(rendered.contains("[user] turn 24"));
    for line in rendered.lines() {
        if line.contains("[user] turn ") || line.contains("[assistant] turn ") {
            let prefix = line.split('[').next().unwrap_or("");
            assert!(
                !prefix.contains("└─") && !prefix.contains("├─"),
                "unexpected branch connector on linear chain line: {line}"
            );
            let col = line.chars().take_while(|&c| c != '[').count();
            assert_eq!(
                col, 4,
                "linear chain row shifted unexpectedly right (col {col}): {line}"
            );
        }
    }
}

#[test]
fn tree_filter_modes_skip_internal_plumbing_and_reparent_children() {
    let tree = SessionTreeResult {
        session_id: SESSION.to_string(),
        leaf: Some("a1".to_string()),
        active_path: Vec::new(),
        nodes: vec![
            tree_node("u1", None, "message", Some("user"), "hello", None),
            tree_node("p1", Some("u1"), "prompt_snapshot", None, "sys snap", None),
            tree_node(
                "i1",
                Some("p1"),
                "invocation_started",
                None,
                "inv start",
                None,
            ),
            tree_node(
                "oi",
                Some("i1"),
                "operation_intent",
                None,
                "op intent",
                None,
            ),
            tree_node("oo", Some("oi"), "operation_outcome", None, "op out", None),
            tree_node("es", Some("oo"), "extension_state", None, "ext state", None),
            tree_node(
                "sm",
                Some("es"),
                "session_metadata",
                None,
                "sess meta",
                None,
            ),
            tree_node("sd", Some("sm"), "state_delta", None, "delta", None),
            tree_node("ie", Some("sd"), "invocation_ended", None, "inv end", None),
            tree_node("us", Some("ie"), "usage", None, "usage row", None),
            tree_node(
                "a1",
                Some("us"),
                "message",
                Some("assistant"),
                "reply",
                None,
            ),
            tree_node("l1", Some("a1"), "label", None, "bookmark", None),
        ],
    };
    let mut state = new_state();
    open_tree(&mut state, tree, 0);

    let default_text = render_text(&mut state, 80, 20);
    assert!(default_text.contains("hello"));
    assert!(default_text.contains("reply"));
    assert!(default_text.contains("bookmark"));
    for hidden in [
        "sys snap",
        "inv start",
        "op intent",
        "op out",
        "ext state",
        "sess meta",
        "delta",
        "inv end",
        "usage row",
    ] {
        assert!(
            !default_text.contains(hidden),
            "internal plumbing {hidden} should be hidden in Default mode"
        );
    }

    // Tab -> UserOnly keeps only user messages and label entries.
    press(&mut state, key(KeyCode::Tab));
    let user_text = render_text(&mut state, 80, 20);
    assert!(user_text.contains("[user]"));
    assert!(user_text.contains("hello"));
    assert!(user_text.contains("bookmark"));
    assert!(!user_text.contains("reply"));
    assert!(!user_text.contains("usage row"));

    // Tab -> All shows every entry including plumbing.
    press(&mut state, key(KeyCode::Tab));
    let all_text = render_text(&mut state, 80, 20);
    assert!(all_text.contains("sys snap"));
    assert!(all_text.contains("usage row"));
    assert!(all_text.contains("Session tree [all]"));

    // Tab -> Default wraps back.
    press(&mut state, key(KeyCode::Tab));
    assert!(!render_text(&mut state, 80, 20).contains("usage row"));
}

#[test]
fn tree_incremental_search_left_parent_jump_and_summary_preview() {
    let tree = SessionTreeResult {
        session_id: SESSION.to_string(),
        leaf: Some("c1".to_string()),
        active_path: Vec::new(),
        nodes: vec![
            tree_node("u1", None, "message", Some("user"), "root prompt", None),
            tree_node(
                "c1",
                Some("u1"),
                "compaction",
                None,
                "short label",
                Some("Detailed summary of compacted context"),
            ),
        ],
    };
    let mut state = new_state();
    open_tree(&mut state, tree, 1);

    // Detail preview renders full summary text for compaction node.
    let preview = render_text(&mut state, 80, 16);
    assert!(preview.contains("compaction detail"));
    assert!(preview.contains("Detailed summary of compacted context"));

    // Left on leaf jumps up to parent row (index 0).
    press(&mut state, key(KeyCode::Left));
    match state.modals.top() {
        Some(Modal::TreePicker { selected, .. }) => assert_eq!(*selected, 0),
        other => panic!("expected tree picker, got {other:?}"),
    }

    // `/` enters search mode; typing filters rows; Esc clears search without closing.
    press(&mut state, ch('/'));
    for c in "detailed".chars() {
        press(&mut state, ch(c));
    }
    let filtered = render_text(&mut state, 80, 16);
    assert!(filtered.contains("filter: detailed"));
    assert!(filtered.contains("short label"));
    assert!(!filtered.contains("root prompt"));

    press(&mut state, key(KeyCode::Enter));
    match state.modals.top() {
        Some(Modal::TreePicker { searching, .. }) => assert!(!*searching),
        other => panic!("expected tree picker, got {other:?}"),
    }

    // Re-enter search and Esc clears filter while leaving modal open.
    press(&mut state, ch('/'));
    press(&mut state, key(KeyCode::Esc));
    match state.modals.top() {
        Some(Modal::TreePicker {
            searching, filter, ..
        }) => {
            assert!(!*searching);
            assert!(filter.is_empty());
        }
        other => panic!("expected tree picker, got {other:?}"),
    }
    press(&mut state, key(KeyCode::Esc));
    assert!(state.modals.is_empty());
}

#[test]
fn session_picker_empty_loading_pagination_filtering_and_threading() {
    let mut state = new_state();
    state.modals.push(Modal::SessionPicker {
        entries: Vec::new(),
        loading: true,
        load_id: 0,
        filter: Composer::new(),
        selected: 0,
        mode: PickerMode::Browse,
        current_session: Some(SESSION.to_string()),
    });
    assert!(render_text(&mut state, 80, 14).contains("loading..."));

    // Error stops loading spinner and shows "no sessions" instead of fake loading.
    state.apply_rpc(RpcOutcome::Sessions {
        session_id: SESSION.to_string(),
        request_id: 0,
        result: Err(loom_app_client::ClientError::Protocol("boom".to_string())),
    });
    let empty_text = render_text(&mut state, 80, 14);
    assert!(empty_text.contains("no sessions"));
    assert!(!empty_text.contains("loading..."));
    state.modals.clear();

    let entries = vec![
        SessionListEntry {
            session_id: "root-a".to_string(),
            name: Some("Root A".to_string()),
            leaf: None,
            entry_count: 5,
            message_count: 4,
            updated_at: None,
            model: Some("model-alpha".to_string()),
            last_user_message: Some("investigate latency spike".to_string()),
            status: Some("paused".to_string()),
            resumable: true,
            relationship: None,
            subsession: None,
        },
        SessionListEntry {
            session_id: "root-b".to_string(),
            name: Some("Root B".to_string()),
            leaf: None,
            entry_count: 2,
            message_count: 2,
            updated_at: None,
            model: Some("model-beta".to_string()),
            last_user_message: None,
            status: Some("idle".to_string()),
            resumable: false,
            relationship: None,
            subsession: None,
        },
        SessionListEntry {
            session_id: "child-a".to_string(),
            name: Some("Child A".to_string()),
            leaf: None,
            entry_count: 3,
            message_count: 3,
            updated_at: None,
            model: None,
            last_user_message: None,
            status: Some("running".to_string()),
            resumable: false,
            relationship: Some(SessionRelationship {
                parent_session_id: Some("root-a".to_string()),
                kind: Some("fork".to_string()),
            }),
            subsession: None,
        },
    ];

    // filter_sessions matches both last_user_message and model.
    assert_eq!(filter_sessions(&entries, "latency").len(), 1);
    assert_eq!(filter_sessions(&entries, "model-beta").len(), 1);

    state.modals.push(Modal::SessionPicker {
        entries,
        loading: false,
        load_id: 0,
        filter: Composer::new(),
        selected: 0,
        mode: PickerMode::Browse,
        current_session: None,
    });
    let text = render_text(&mut state, 120, 16);
    assert!(text.contains("paused"));
    assert!(text.contains("resumable"));
    assert!(text.contains("investigate latency spike"));
    assert!(text.contains("↳   Child A"));
    let root_a_pos = text.find("Root A").unwrap();
    let child_a_pos = text.find("Child A").unwrap();
    let root_b_pos = text.find("Root B").unwrap();
    assert!(root_a_pos < child_a_pos && child_a_pos < root_b_pos);

    // Down moves from root-a (0) to threaded child-a (1); Enter opens child-a.
    press(&mut state, key(KeyCode::Down));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::OpenSession {
            target: loom_tui::SessionTarget::Resume("child-a".to_string()),
        }]
    );

    // PageDown / PageUp / End / Home navigation.
    let many: Vec<SessionListEntry> = (0..15)
        .map(|i| SessionListEntry {
            session_id: format!("s-{i}"),
            name: None,
            leaf: None,
            entry_count: 1,
            message_count: 1,
            updated_at: None,
            model: None,
            last_user_message: None,
            status: None,
            resumable: false,
            relationship: None,
            subsession: None,
        })
        .collect();
    state.modals.push(Modal::SessionPicker {
        entries: many,
        loading: false,
        load_id: 0,
        filter: Composer::new(),
        selected: 0,
        mode: PickerMode::Browse,
        current_session: None,
    });
    press(&mut state, key(KeyCode::PageDown));
    match state.modals.top() {
        Some(Modal::SessionPicker { selected, .. }) => assert_eq!(*selected, 10),
        other => panic!("expected session picker, got {other:?}"),
    }
    press(&mut state, key(KeyCode::End));
    match state.modals.top() {
        Some(Modal::SessionPicker { selected, .. }) => assert_eq!(*selected, 14),
        other => panic!("expected session picker, got {other:?}"),
    }
    press(&mut state, key(KeyCode::PageUp));
    match state.modals.top() {
        Some(Modal::SessionPicker { selected, .. }) => assert_eq!(*selected, 4),
        other => panic!("expected session picker, got {other:?}"),
    }
    press(&mut state, key(KeyCode::Home));
    match state.modals.top() {
        Some(Modal::SessionPicker { selected, .. }) => assert_eq!(*selected, 0),
        other => panic!("expected session picker, got {other:?}"),
    }
}

#[test]
fn resume_alias_opens_session_picker_with_prefilled_filter() {
    let mut state = new_state();
    let effects = run_slash(&mut state, "/resume alpha");
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadSessions { request_id }] if *request_id > 0
    ));
    match state.modals.top() {
        Some(Modal::SessionPicker {
            loading, filter, ..
        }) => {
            assert!(*loading);
            assert_eq!(filter.expanded_text(), "alpha");
        }
        other => panic!("expected session picker, got {other:?}"),
    }
}

#[test]
fn tab_bar_badges_single_remote_and_alt_digit_selection() {
    let keymap = default_keymap();
    for idx in 0..9 {
        let digit = char::from_digit((idx + 1) as u32, 10).unwrap();
        let resolved = keymap.resolve(
            &[Context::Global],
            KeyStroke::new(KeyCode::Char(digit), KeyModifiers::ALT),
        );
        assert_eq!(resolved, Some(Action::SelectTab(idx)));
    }

    let mut state = new_state();
    let single_remote = TabBarState::with_single_visible(
        vec![TabSummary {
            id: "tab-1".to_string(),
            label: "main".to_string(),
            connection_label: "ssh host".to_string(),
            active: true,
            unread: false,
            disconnected: false,
            running: true,
            approval_needed: false,
            errored: false,
            reconnecting: false,
        }],
        true,
    );
    state.set_tab_bar(Some(single_remote));
    let single_text = render_text(&mut state, 80, 12);
    assert!(single_text.contains("main @ ssh host"));
    assert!(single_text.contains('⠋'));

    let multi = TabBarState::new(vec![
        TabSummary {
            id: "tab-1".to_string(),
            label: "a".to_string(),
            connection_label: "local".to_string(),
            active: true,
            unread: false,
            disconnected: false,
            running: false,
            approval_needed: true,
            errored: false,
            reconnecting: false,
        },
        TabSummary {
            id: "tab-2".to_string(),
            label: "b".to_string(),
            connection_label: "local".to_string(),
            active: false,
            unread: false,
            disconnected: false,
            running: false,
            approval_needed: false,
            errored: true,
            reconnecting: false,
        },
        TabSummary {
            id: "tab-3".to_string(),
            label: "c".to_string(),
            connection_label: "remote".to_string(),
            active: false,
            unread: false,
            disconnected: false,
            running: false,
            approval_needed: false,
            errored: false,
            reconnecting: true,
        },
    ]);
    state.set_tab_bar(Some(multi));
    let multi_text = render_text(&mut state, 80, 12);
    assert!(multi_text.contains("! a @ local"));
    assert!(multi_text.contains("✗ b @ local"));
    assert!(multi_text.contains("⟳ c @ remote"));
}

#[test]
fn close_tab_confirm_triggers_for_draft_and_approval_and_accepts_quick_keys() {
    let mut state = new_state();
    assert!(!state.needs_close_confirm());

    state.composer.set_text("unsent draft");
    assert!(state.needs_close_confirm());
    state.composer.clear();
    assert!(!state.needs_close_confirm());

    let interaction = PendingInteraction {
        id: "i-1".to_string(),
        session_id: Some(SESSION.to_string()),
        parent_session_id: None,
        source_label: None,
        invocation_id: None,
        operation_id: None,
        attempt: None,
        argument_digest: None,
        reason: None,
        approval_mode: loom_app_client::ApprovalMode::Standard,
        always_allow_unavailable_reason: None,
        execution_scope: None,
        execution_scope_label: None,
        remaining_timeout_ms: None,
        suggestions: Vec::new(),
        scope_options: Vec::new(),
        kind: InteractionKind::ToolApproval {
            call_id: "tc-1".to_string(),
            tool_name: "demo_tool".to_string(),
            arguments: json!({}),
            reason: None,
            annotations: Default::default(),
        },
    };
    state
        .pending
        .apply(&SessionEvent::InteractionPending { interaction });
    assert!(state.needs_close_confirm());

    state.modals.push(Modal::CloseTabConfirm {
        selected: CloseTabChoice::CancelRunAndClose,
    });
    assert_eq!(
        press(&mut state, ch('l')),
        vec![Effect::CloseTab {
            choice: CloseTabChoice::LeaveRunning
        }]
    );
    state.modals.push(Modal::CloseTabConfirm {
        selected: CloseTabChoice::LeaveRunning,
    });
    assert_eq!(
        press(&mut state, ch('c')),
        vec![Effect::CloseTab {
            choice: CloseTabChoice::CancelRunAndClose
        }]
    );
}

#[test]
fn footer_colors_context_usage_and_shows_scroll_and_loading_indicators() {
    let theme = Theme::dark();
    let mut state = new_state();
    state.context = Some(ContextUsage {
        prompt_tokens: 750,
        context_window: 1_000,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        ..Default::default()
    });
    let scene_warn = compose(&mut state, Rect::new(0, 0, 80, 12), &theme);
    let warn_span = scene_warn.footer.unwrap().lines[0]
        .spans
        .iter()
        .find(|s| s.content.contains("ctx 750/1k 75%"))
        .cloned()
        .unwrap();
    assert_eq!(warn_span.style, theme.warning);

    state.context = Some(ContextUsage {
        prompt_tokens: 950,
        context_window: 1_000,
        cache_read_input_tokens: None,
        cache_creation_input_tokens: None,
        ..Default::default()
    });
    let scene_err = compose(&mut state, Rect::new(0, 0, 80, 12), &theme);
    let err_span = scene_err.footer.unwrap().lines[0]
        .spans
        .iter()
        .find(|s| s.content.contains("ctx 950/1k 95%"))
        .cloned()
        .unwrap();
    assert_eq!(err_span.style, theme.error);

    // Build enough transcript lines to scroll.
    for i in 0..30 {
        state
            .transcript
            .push_notice(format!("row {i}"), loom_tui::NoticeLevel::Dim);
    }
    state.history_cursor = Some("cursor-1".to_string());
    let _ = compose(&mut state, Rect::new(0, 0, 80, 12), &theme);
    state.transcript.scroll_up(10);
    let scrolled_text = render_text(&mut state, 80, 12);
    assert!(scrolled_text.contains("↑ "));
    assert!(scrolled_text.contains('%'));

    state.history_loading = true;
    let loading_text = render_text(&mut state, 80, 12);
    assert!(loading_text.contains("loading older history…"));
}

#[test]
fn select_mode_jumps_between_prompts_and_errors() {
    let mut snap = empty_snapshot();
    snap.messages = vec![
        SnapshotMessage {
            entry_id: Some("e1".to_string()),
            message: Message::user("first prompt"),
        },
        SnapshotMessage {
            entry_id: Some("e2".to_string()),
            message: Message::assistant_text("ok"),
        },
        SnapshotMessage {
            entry_id: Some("e3".to_string()),
            message: Message::user("second prompt"),
        },
    ];
    let mut state = AppState::from_snapshot(&snap);
    state.terminal_mode = TerminalMode::Fullscreen;
    state.transcript.push_error("boom error");
    let _ = render_text(&mut state, 80, 20);

    // Enter select mode (cursor starts at first row).
    press(&mut state, key(KeyCode::F(2)));
    press(&mut state, ch(']'));
    let cursor_after_next_prompt = state.select_mode.cursor().unwrap();
    let cell = state
        .transcript
        .cell(cursor_after_next_prompt.cell_id)
        .unwrap();
    assert!(matches!(cell.kind(), CellKind::User { text, .. } if text == "second prompt"));

    press(&mut state, ch('}'));
    let cursor_after_error = state.select_mode.cursor().unwrap();
    let err_cell = state.transcript.cell(cursor_after_error.cell_id).unwrap();
    assert!(matches!(err_cell.kind(), CellKind::Error { .. }));

    press(&mut state, ch('['));
    let back_to_prompt = state.select_mode.cursor().unwrap();
    let prompt_cell = state.transcript.cell(back_to_prompt.cell_id).unwrap();
    assert!(matches!(prompt_cell.kind(), CellKind::User { .. }));
}

#[test]
fn resumable_capsule_compact_focus_compaction_timeline_and_fork_refresh() {
    let mut state = new_state();
    state.resumable = true;
    state.running = false;
    assert!(
        render_text(&mut state, 80, 12)
            .contains("Session interrupted — run /continue [note] to resume")
    );
    state.running = true;
    assert!(
        !render_text(&mut state, 80, 12)
            .contains("Session interrupted — run /continue [note] to resume")
    );
    state.running = false;

    assert_eq!(
        run_slash(&mut state, "/compact keep auth details"),
        vec![Effect::Compact {
            instructions: Some("keep auth details".to_string()),
        }]
    );

    // Live CompactionEnd with token counts and summary becomes collapsible cell.
    state
        .transcript
        .apply_event(&SessionEvent::CompactionStart {
            trigger: CompactionTrigger::Manual,
        });
    state.transcript.apply_event(&SessionEvent::CompactionEnd {
        trigger: CompactionTrigger::Manual,
        outcome: CompactionOutcome::Compacted,
        error: None,
        context: Some(ContextUsage {
            prompt_tokens: 12_000,
            context_window: 100_000,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            ..Default::default()
        }),
        tokens_before: Some(64_000),
        summary: Some("Condensed decisions".to_string()),
    });
    let collapsed = render_text(&mut state, 80, 16);
    assert!(collapsed.contains("64k → 12k"));
    assert!(!collapsed.contains("Condensed decisions"));
    let comp_id = state
        .transcript
        .cells()
        .iter()
        .find(|c| matches!(c.kind(), CellKind::CompactionSummary { .. }))
        .unwrap()
        .id();
    state
        .transcript
        .toggle_cell_expanded(comp_id, state.render_options());
    let expanded = render_text(&mut state, 80, 16);
    assert!(expanded.contains("Condensed decisions"));

    // History prepend refreshes fork_choices and keeps open ForkPicker pinned.
    state.history_cursor = Some("c-old".to_string());
    state.history_loading = true;
    state.fork_choices = vec![ForkChoice {
        entry_id: Some("e-recent".to_string()),
        label: "recent".to_string(),
    }];
    state.modals.push(Modal::ForkPicker {
        choices: vec![
            ForkChoice {
                entry_id: Some("e-recent".to_string()),
                label: "recent".to_string(),
            },
            ForkChoice {
                entry_id: None,
                label: "current leaf".to_string(),
            },
        ],
        selected: 0,
    });
    state.apply_rpc(RpcOutcome::History {
        session_id: SESSION.to_string(),
        before_entry_id: Some("c-old".to_string()),
        result: Ok(SessionHistoryResult {
            session_id: SESSION.to_string(),
            leaf: None,
            messages: vec![SnapshotMessage {
                entry_id: Some("e-old".to_string()),
                message: Message::user("older prompt"),
            }],
            next_cursor: None,
            child_event_cursor: None,
        }),
    });
    assert_eq!(state.fork_choices.len(), 2);
    assert_eq!(state.fork_choices[0].entry_id.as_deref(), Some("e-old"));
    match state.modals.top() {
        Some(Modal::ForkPicker { choices, selected }) => {
            assert_eq!(choices.len(), 3);
            assert_eq!(*selected, 1);
            assert_eq!(choices[*selected].entry_id.as_deref(), Some("e-recent"));
        }
        other => panic!("expected fork picker, got {other:?}"),
    }
    press(&mut state, key(KeyCode::PageDown));
    match state.modals.top() {
        Some(Modal::ForkPicker { selected, .. }) => assert_eq!(*selected, 2),
        other => panic!("expected fork picker, got {other:?}"),
    }
    press(&mut state, key(KeyCode::PageUp));
    match state.modals.top() {
        Some(Modal::ForkPicker { selected, .. }) => assert_eq!(*selected, 0),
        other => panic!("expected fork picker, got {other:?}"),
    }
}

#[test]
fn rename_success_refreshes_open_session_picker() {
    let mut state = new_state();
    state.modals.push(Modal::SessionPicker {
        entries: Vec::new(),
        loading: false,
        load_id: 0,
        filter: Composer::new(),
        selected: 0,
        mode: PickerMode::Browse,
        current_session: Some(state.session_id.clone()),
    });
    let effects = state.apply_rpc(RpcOutcome::Mutation {
        session_id: state.session_id.clone(),
        label: "rename",
        result: Ok(()),
    });
    assert!(matches!(
        effects.as_slice(),
        [Effect::LoadSessions { request_id }] if *request_id > 0
    ));

    // Without an open picker, a rename mutation stays quiet.
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::Mutation {
        session_id: state.session_id.clone(),
        label: "rename",
        result: Ok(()),
    });
    assert!(effects.is_empty());
}
