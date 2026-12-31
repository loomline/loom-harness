use crate::app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{ContentBlock, Message};
use loom_app_client::{
    InteractionKind, PendingInteraction, SessionEvent, SessionListEntry, SessionTreeNode,
    SessionTreeResult, SessionUsageSummary,
};
use loom_tui::app::modal_for_interaction;
use loom_tui::{
    Activity, AppState, AttachmentChip, Composer, ForkChoice, Modal, PickerMode, Theme,
    display_width, render_frame,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::Position;
use serde_json::json;

fn draw(state: &mut AppState, width: u16, height: u16, theme: &Theme) -> Terminal<TestBackend> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, theme))
        .expect("draw frame");
    terminal
}

fn buffer_lines(backend: &TestBackend, width: u16, height: u16) -> Vec<String> {
    let buffer = backend.buffer();
    (0..height)
        .map(|y| {
            let mut line = String::new();
            for x in 0..width {
                line.push_str(buffer[(x, y)].symbol());
            }
            let line = line.trim_end_matches(' ').to_string();
            assert!(
                display_width(&line) <= width as usize,
                "rendered line exceeds width {width}: {line:?}"
            );
            line
        })
        .collect()
}

fn render_snapshot(state: &mut AppState, width: u16, height: u16) -> String {
    let theme = Theme::dark();
    let terminal = draw(state, width, height, &theme);
    buffer_lines(terminal.backend(), width, height).join("\n")
}

fn conversation_state() -> AppState {
    let long_output = (1..=9)
        .map(|index| format!("line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let snapshot = snapshot_with(vec![
        entry("u1", user_message("Fix the parser bug")),
        entry(
            "a1",
            Message::assistant(vec![
                ContentBlock::thinking("check the parser first"),
                ContentBlock::text("# Summary\n\n- **bold** plan\n- `code` step"),
            ]),
        ),
        entry(
            "t1",
            Message::assistant(vec![ContentBlock::tool_call(
                "call-1",
                "bash",
                json!({"command": "echo hi"}),
            )]),
        ),
        entry(
            "r1",
            Message::tool_results(vec![ContentBlock::tool_result(
                "call-1",
                Some("bash".to_string()),
                vec![ContentBlock::text("hi\nthere")],
                false,
            )]),
        ),
        entry(
            "t2",
            Message::assistant(vec![ContentBlock::tool_call(
                "call-2",
                "read",
                json!({"path": "src/lib.rs"}),
            )]),
        ),
        entry(
            "r2",
            Message::tool_results(vec![ContentBlock::tool_result(
                "call-2",
                Some("read".to_string()),
                vec![ContentBlock::text(long_output)],
                false,
            )]),
        ),
    ]);
    state_with(&snapshot)
}

#[test]
fn absent_workspace_renders_without_error() {
    let snapshot = snapshot_with(vec![entry("u1", user_message("hello"))]);
    let mut state = AppState::from_snapshot(&snapshot);
    assert!(state.workspace.is_none());
    let text = render_snapshot(&mut state, 80, 12);
    assert!(text.contains("› hello"), "{text}");
    assert!(text.contains('┌'), "{text}");
    assert!(!text.contains("/work"), "{text}");
}

#[test]
fn conversation_snapshot() {
    let mut state = conversation_state();
    let default_text = render_snapshot(&mut state, 80, 28);
    assert!(default_text.contains("› Fix the parser bug"));
    assert!(default_text.contains("Summary"));
    assert!(default_text.contains("• bold plan"));
    assert!(default_text.contains("code step"));
    assert!(default_text.contains("✓ bash {\"command\":\"echo hi\"}"));
    assert!(default_text.contains("✓ read {\"path\":\"src/lib.rs\"}"));
    assert!(default_text.contains("more lines (click or Ctrl+O to expand)"));
    assert!(default_text.contains("Thought (22 chars): check the parser first · Ctrl+T"));
    assert!(default_text.contains("demo · claude-sonnet · default · thinking: off"));
    assert!(default_text.contains("ctx 100/1k 10%"));
    assert!(!default_text.contains('$'), "footer must not show USD cost");
    insta::assert_snapshot!("conversation", default_text);

    state.options.thinking_visible = true;
    state.options.tools_expanded = true;
    let expanded_text = render_snapshot(&mut state, 80, 28);
    assert!(expanded_text.contains("▸ check the parser first"));
    assert!(expanded_text.contains("line 9"));
    assert!(!expanded_text.contains("more lines (click or Ctrl+O to expand)"));
    insta::assert_snapshot!("conversation_expanded", expanded_text);
}

#[test]
fn composer_attachments_status_and_unseen_snapshot() {
    let snapshot = snapshot_with(vec![
        entry("u1", user_message("first message")),
        entry("u2", user_message("second message")),
        entry("u3", user_message("third message")),
        entry("u4", user_message("fourth message")),
        entry("u5", user_message("fifth message")),
        entry("u6", user_message("sixth message")),
    ]);
    let mut state = state_with(&snapshot);
    state.transcript.scroll_top();
    assert!(state.transcript.apply_event(&SessionEvent::MessageEnd {
        message_id: "u7".to_string(),
        message: Message::user("fresh output"),
        context: None,
    }));
    assert!(state.transcript.has_unseen_output());
    for name in ["notes.txt", "diagram.png"] {
        state.attachments.push(AttachmentChip {
            attachment: attachment_ref(),
            name: name.to_string(),
        });
    }
    state
        .composer
        .set_text("first line\nsecond line\nthird line that wraps a bit");
    state.status_hint = Some("press Ctrl+C again to quit".to_string());
    state.activity = Activity::Working;
    state.spinner_tick = 2;

    let theme = Theme::dark();
    let terminal = draw(&mut state, 70, 18, &theme);
    let lines = buffer_lines(terminal.backend(), 70, 18);
    let text = lines.join("\n");
    assert!(text.contains("attached: notes.txt, diagram.png  (Ctrl+C clears)"));
    assert!(text.contains("third line that wraps a bit"));
    assert!(text.contains("press Ctrl+C"));
    assert!(text.contains("⠹ working"));
    assert!(text.contains("↓ new output"));
    assert!(terminal.backend().cursor_visible());
    assert_eq!(terminal.backend().cursor_position(), Position::new(29, 14));
    insta::assert_snapshot!("composer_attachments_status_unseen", text);
}

#[test]
fn slash_palette_snapshot() {
    let mut state = new_state();
    type_text(&mut state, "/");
    assert!(state.palette.is_active());
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Down));

    let text = render_snapshot(&mut state, 80, 20);
    assert!(text.contains("Commands"));
    assert!(
        state
            .palette
            .commands()
            .iter()
            .any(|command| command.name == "model"
                && command.description.contains("Show or switch the model")),
        "model command stays registered in the palette"
    );
    assert!(
        state.palette.commands().iter().any(|command| command
            .description
            .contains("Compact the conversation context")),
        "server-provided descriptors populate the palette"
    );
    assert!(text.contains("› "));
    insta::assert_snapshot!("slash_palette", text);
}

fn approval_interaction() -> PendingInteraction {
    let mut arguments = serde_json::Map::new();
    for index in 1..=16 {
        arguments.insert(format!("key{index:02}"), json!(format!("value {index}")));
    }
    PendingInteraction::new(
        "int-1",
        InteractionKind::ToolApproval {
            call_id: "call-9".to_string(),
            tool_name: "bash".to_string(),
            arguments: serde_json::Value::Object(arguments),
            reason: Some("needs network access".to_string()),
            annotations: Default::default(),
        },
    )
}

#[test]
fn approval_modal_snapshot() {
    let mut state = new_state();
    state
        .modals
        .push(modal_for_interaction(&approval_interaction()));
    press(&mut state, key(KeyCode::Right));

    let text = render_snapshot(&mut state, 80, 24);
    assert!(text.contains("Approve tool call"));
    assert!(text.contains("tool: bash"));
    assert!(text.contains("reason: needs network access"));
    assert!(text.contains("arguments (lines 1-13 of 18):"));
    assert!(text.contains("\"key12\": \"value 12\""));
    assert!(text.contains("[ Approve ]  [ Always allow ]  [ Deny ]"));
    assert!(text.contains("y approve · a always · n deny"));
    insta::assert_snapshot!("approval_modal", text);
}

fn options_interaction() -> PendingInteraction {
    PendingInteraction::user_input_with_options("int-opt", "Pick one", ["alpha", "beta"])
}

fn with_modal(modal: Modal) -> AppState {
    let mut state = new_state();
    state.modals.push(modal);
    state
}

#[test]
fn ask_user_modals_snapshot() {
    let theme = Theme::dark();

    let mut free_text = with_modal(modal_for_interaction(&user_input(
        "int-1",
        "Which file should I edit?",
    )));
    type_text(&mut free_text, "src/lib.rs");
    let text = render_snapshot(&mut free_text, 80, 16);
    assert!(text.contains("Input requested"));
    assert!(text.contains("Which file should I edit?"));
    assert!(text.contains("answer:"));
    assert!(text.contains("src/lib.rs"));
    assert!(text.contains("↑/↓ choose · type for free text · Enter submit"));
    insta::assert_snapshot!("ask_user_free_text", text);
    let terminal = draw(&mut free_text, 80, 16, &theme);
    assert!(terminal.backend().cursor_visible());
    assert_eq!(terminal.backend().cursor_position(), Position::new(14, 12));

    let mut selected = with_modal(modal_for_interaction(&options_interaction()));
    press(&mut selected, key(KeyCode::Down));
    let text = render_snapshot(&mut selected, 80, 16);
    assert!(text.contains("  [1] alpha"));
    assert!(text.contains("› [2] beta"));
    assert!(!text.contains("typing switches to free text"));
    insta::assert_snapshot!("ask_user_options_selected", text);
    let terminal = draw(&mut selected, 80, 16, &theme);
    assert!(!terminal.backend().cursor_visible());

    let mut typed = with_modal(modal_for_interaction(&options_interaction()));
    type_text(&mut typed, "custom");
    let text = render_snapshot(&mut typed, 80, 16);
    assert!(text.contains("[1] alpha"));
    assert!(text.contains("[2] beta"));
    assert!(text.contains("typing switches to free text"));
    assert!(text.contains("custom"));
    insta::assert_snapshot!("ask_user_options_free_text", text);
    let terminal = draw(&mut typed, 80, 16, &theme);
    assert!(terminal.backend().cursor_visible());
    assert_eq!(terminal.backend().cursor_position(), Position::new(10, 12));
}

fn rich_entry(
    id: &str,
    name: Option<&str>,
    message_count: usize,
    updated_at: Option<u64>,
    model: Option<&str>,
) -> SessionListEntry {
    SessionListEntry {
        session_id: id.to_string(),
        name: name.map(str::to_string),
        leaf: None,
        entry_count: message_count + 1,
        message_count,
        updated_at,
        model: model.map(str::to_string),
        last_user_message: None,
        status: None,
        resumable: false,
        relationship: None,
        subsession: None,
    }
}

fn session_entries() -> Vec<SessionListEntry> {
    vec![
        rich_entry(
            "session-1",
            Some("Current"),
            4,
            Some(1_700_000_000_000),
            Some("claude-sonnet"),
        ),
        rich_entry(
            "session-2",
            Some("Second"),
            2,
            Some(1_700_000_100_000),
            Some("claude-opus"),
        ),
        rich_entry("session-3", None, 9, None, None),
        rich_entry(
            "session-4",
            Some("Leap Day"),
            1,
            Some(1_709_164_800_000),
            Some("gpt-4o"),
        ),
    ]
}

fn session_picker_modal(filter: &str, selected: usize, mode: PickerMode) -> Modal {
    let mut filter_composer = Composer::new();
    filter_composer.set_text(filter);
    Modal::SessionPicker {
        entries: session_entries(),
        loading: false,
        load_id: 0,
        filter: filter_composer,
        selected,
        mode,
        current_session: Some("session-1".to_string()),
    }
}

#[test]
fn session_picker_modes_snapshot() {
    let theme = Theme::dark();

    let mut browse = with_modal(session_picker_modal("session", 1, PickerMode::Browse));
    let text = render_snapshot(&mut browse, 80, 14);
    assert!(text.contains("filter: session"));
    assert!(text.contains("* Current · session-1 · msgs 4 · claude-sonnet · 2023-11-14 22:13"));
    assert!(text.contains("(unnamed) · session-3 · msgs 9"));
    assert!(text.contains("2024-02-29 00:00"));
    assert!(text.contains("Enter open · Alt+Enter tab · n/^N new · r/^R ren · d/^D del · Esc"));
    insta::assert_snapshot!("session_picker_browse", text);
    let terminal = draw(&mut browse, 80, 14, &theme);
    assert!(terminal.backend().cursor_visible());

    let mut rename = with_modal(session_picker_modal("", 0, PickerMode::Browse));
    press(&mut rename, key(KeyCode::Down));
    press(&mut rename, ch('r'));
    let text = render_snapshot(&mut rename, 80, 14);
    assert!(text.contains("rename: Second"));
    assert!(text.contains("Current · session-1"));
    insta::assert_snapshot!("session_picker_rename", text);
    let terminal = draw(&mut rename, 80, 14, &theme);
    assert!(terminal.backend().cursor_visible());
    assert_eq!(terminal.backend().cursor_position(), Position::new(18, 6));

    let mut delete = with_modal(session_picker_modal("", 0, PickerMode::Browse));
    press(&mut delete, key(KeyCode::Down));
    press(&mut delete, ch('d'));
    let text = render_snapshot(&mut delete, 80, 14);
    assert!(text.contains("Delete session session-2? (y/N)"));
    insta::assert_snapshot!("session_picker_confirm_delete", text);
    let terminal = draw(&mut delete, 80, 14, &theme);
    assert!(!terminal.backend().cursor_visible());
}

#[test]
fn picker_modals_snapshot() {
    let mut filter = Composer::new();
    filter.set_text("cl");
    let mut model_state = with_modal(Modal::ModelPicker {
        models: models(),
        selected: 1,
        filter,
        current: Some("claude-sonnet".to_string()),
        current_provider: Some("anthropic".to_string()),
    });
    let model_text = render_snapshot(&mut model_state, 80, 12);
    assert!(model_text.contains("Model"));
    assert!(model_text.contains("filter: cl"));
    assert!(model_text.contains("* claude-sonnet (anthropic) · ctx 200k"));
    assert!(model_text.contains("claude-opus (anthropic) · ctx 200k"));
    assert!(model_text.contains("Enter select · PgUp/PgDn page · Esc close"));
    insta::assert_snapshot!("model_picker", model_text);
    let terminal = draw(&mut model_state, 80, 12, &Theme::dark());
    assert!(terminal.backend().cursor_visible());

    let mut thinking = with_modal(Modal::ThinkingPicker {
        current: Some("off".to_string()),
        selected: 2,
        options: ["off", "low", "medium", "high"]
            .into_iter()
            .map(str::to_string)
            .collect(),
    });
    let text = render_snapshot(&mut thinking, 80, 12);
    assert!(text.contains("Thinking"));
    assert!(text.contains("* off"));
    assert!(text.contains("medium"));
    assert!(text.contains("↑/↓ select · PgUp/PgDn page · Enter confirm · Esc close"));
    insta::assert_snapshot!("thinking_picker", text);

    let mut permission = with_modal(Modal::PermissionModePicker {
        modes: loom_app_client::PermissionMode::BUILTIN_MODES
            .iter()
            .map(|mode| mode.to_string())
            .collect(),
        descriptors: Vec::new(),
        current: Some("default".to_string()),
        selected: 1,
        confirming: None,
    });
    let text = render_snapshot(&mut permission, 80, 12);
    assert!(text.contains("Permission mode"));
    assert!(text.contains("* default"));
    assert!(text.contains("bypass"));
    assert!(text.contains("↑/↓ select · 1-9 jump · Enter confirm · Esc close"));
    insta::assert_snapshot!("permission_mode_picker", text);

    let mut fork = with_modal(Modal::ForkPicker {
        choices: vec![
            ForkChoice {
                entry_id: Some("u1".to_string()),
                label: "first prompt".to_string(),
            },
            ForkChoice {
                entry_id: Some("u2".to_string()),
                label: "second prompt".to_string(),
            },
            ForkChoice {
                entry_id: None,
                label: "current leaf".to_string(),
            },
        ],
        selected: 2,
    });
    let text = render_snapshot(&mut fork, 80, 12);
    assert!(text.contains("Fork at message"));
    assert!(text.contains("1. first prompt"));
    assert!(text.contains("3. current leaf"));
    assert!(text.contains("Enter fork · Esc close"));
    insta::assert_snapshot!("fork_picker", text);
}

fn session_tree_result() -> SessionTreeResult {
    fn node(
        id: &str,
        parent: Option<&str>,
        kind: &str,
        role: Option<&str>,
        label: &str,
        on_path: bool,
    ) -> SessionTreeNode {
        SessionTreeNode {
            id: id.to_string(),
            parent_id: parent.map(str::to_string),
            kind: kind.to_string(),
            role: role.map(str::to_string),
            label: Some(label.to_string()),
            user_label: None,
            summary: None,
            on_path,
        }
    }
    SessionTreeResult {
        session_id: "session-1".to_string(),
        leaf: Some("a2".to_string()),
        active_path: vec!["u1".to_string(), "u2".to_string(), "a2".to_string()],
        nodes: vec![
            node("u1", None, "message", Some("user"), "first prompt", true),
            node(
                "a1",
                Some("u1"),
                "message",
                Some("assistant"),
                "first answer",
                false,
            ),
            node(
                "s1",
                Some("a1"),
                "branch_summary",
                None,
                "abandoned branch",
                false,
            ),
            node(
                "u2",
                Some("u1"),
                "message",
                Some("user"),
                "second prompt",
                true,
            ),
            node(
                "a2",
                Some("u2"),
                "message",
                Some("assistant"),
                "second answer",
                true,
            ),
        ],
    }
}

#[test]
fn tree_picker_renders_indented_active_tree() {
    let mut state = with_modal(Modal::TreePicker {
        tree: Some(session_tree_result()),
        selected: 4,
        collapsed: Default::default(),
        filter_mode: Default::default(),
        filter: Composer::new(),
        searching: false,
        error: None,
    });
    let text = render_snapshot(&mut state, 80, 18);
    assert!(text.contains("Session tree"));
    assert!(text.contains("▾ [user] first prompt *"));
    assert!(text.contains("├─▾ [assistant] first answer"));
    assert!(text.contains("│   [branch_summary] abandoned branch"));
    assert!(text.contains("└─▾ [user] second prompt *"));
    assert!(text.contains("    [assistant] second answer * (leaf)"));
    assert!(
        text.contains("Enter switch · s sum · f fork · ←/→ fold/pan · Tab mode · / find · Esc")
    );
    let first = text.find("first prompt").unwrap();
    let abandoned = text.find("abandoned branch").unwrap();
    let second = text.find("second prompt").unwrap();
    let leaf = text.find("second answer").unwrap();
    assert!(first < abandoned && abandoned < second && second < leaf);

    let mut loading = with_modal(Modal::TreePicker {
        tree: None,
        selected: 0,
        collapsed: Default::default(),
        filter_mode: Default::default(),
        filter: Composer::new(),
        searching: false,
        error: None,
    });
    assert!(render_snapshot(&mut loading, 80, 10).contains("loading..."));

    let mut failed = with_modal(Modal::TreePicker {
        tree: None,
        selected: 0,
        collapsed: Default::default(),
        filter_mode: Default::default(),
        filter: Composer::new(),
        searching: false,
        error: Some("load tree: rpc error (-32000): boom".to_string()),
    });
    let error_text = render_snapshot(&mut failed, 80, 10);
    assert!(error_text.contains("Session tree"));
    assert!(error_text.contains("load tree: rpc error (-32000): boom"));
}

#[test]
fn tree_picker_collapse_and_expand_update_rendered_rows() {
    let mut state = with_modal(Modal::TreePicker {
        tree: Some(session_tree_result()),
        selected: 4,
        collapsed: Default::default(),
        filter_mode: Default::default(),
        filter: Composer::new(),
        searching: false,
        error: None,
    });
    press(&mut state, key(KeyCode::Home));
    press(&mut state, key(KeyCode::Left));
    let collapsed = render_snapshot(&mut state, 80, 18);
    assert!(collapsed.contains("▸ [user] first prompt *"));
    assert!(!collapsed.contains("first answer"));
    assert!(!collapsed.contains("second prompt"));
    assert!(!collapsed.contains("second answer"));

    press(&mut state, key(KeyCode::Right));
    let expanded = render_snapshot(&mut state, 80, 18);
    assert!(expanded.contains("▾ [user] first prompt *"));
    assert!(expanded.contains("first answer"));
    assert!(expanded.contains("second prompt"));
    assert!(expanded.contains("second answer"));
}

#[test]
fn info_modal_snapshot() {
    let info_body = (1..=20)
        .map(|index| format!("info line {index}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut info_state = with_modal(Modal::Info {
        title: "Help".to_string(),
        body: info_body,
        scroll: 3,
    });
    let text = render_snapshot(&mut info_state, 80, 20);
    assert!(text.contains("Help"));
    assert!(text.contains("info line 4"));
    assert!(!text.lines().any(|line| line.trim() == "info line 1"));
    assert!(text.contains("↑/↓ PgUp/PgDn scroll · Esc/Enter close"));
    insta::assert_snapshot!("info_modal", text);
}

#[test]
fn activity_variants_snapshot() {
    let mut idle = new_state();
    idle.spinner_tick = 3;
    let idle_text = render_snapshot(&mut idle, 100, 6);
    let idle_footer = idle_text.lines().last().expect("footer").to_string();
    assert!(
        !idle_footer
            .chars()
            .any(|ch| ('\u{2800}'..='\u{28ff}').contains(&ch)),
        "{idle_footer:?}"
    );
    assert!(!idle_footer.contains("working"));

    let mut working = new_state();
    working.activity = Activity::Working;
    working.spinner_tick = 1;
    let working_text = render_snapshot(&mut working, 100, 6);
    assert!(working_text.contains("⠙ working"), "{working_text:?}");
    insta::assert_snapshot!("activity_working", working_text);

    let mut retrying = new_state();
    retrying.activity = Activity::Retrying {
        attempt: 2,
        delay_ms: 500,
        started_at: std::time::Instant::now(),
        status_code: None,
    };
    retrying.spinner_tick = 5;
    let retrying_text = render_snapshot(&mut retrying, 100, 6);
    assert!(
        retrying_text.contains("⠴ retrying 2 in 1s"),
        "{retrying_text:?}"
    );
    insta::assert_snapshot!("activity_retrying", retrying_text);

    let mut compacting = new_state();
    compacting.activity = Activity::Compacting;
    compacting.spinner_tick = 7;
    let compacting_text = render_snapshot(&mut compacting, 100, 6);
    assert!(
        compacting_text.contains("⠧ compacting"),
        "{compacting_text:?}"
    );
    insta::assert_snapshot!("activity_compacting", compacting_text);
}

#[test]
fn narrow_terminal_renders_without_panic() {
    let mut state = conversation_state();
    state
        .composer
        .set_text("please summarize the changes and check that every test passes");
    state.attachments.push(AttachmentChip {
        attachment: attachment_ref(),
        name: "notes.txt".to_string(),
    });
    state.status_hint = Some("press Ctrl+C again to quit".to_string());
    state.activity = Activity::Working;
    state.spinner_tick = 2;
    state.transcript.scroll_top();
    let text = render_snapshot(&mut state, 40, 12);
    assert!(text.contains("Fix the parser bug"));
    assert!(text.contains("attached: notes.txt"));
    insta::assert_snapshot!("narrow_frame", text);

    let mut approval = with_modal(modal_for_interaction(&approval_interaction()));
    let text = render_snapshot(&mut approval, 40, 12);
    assert!(text.contains("Approve tool call"));
    assert!(text.contains("[ Approve ]"));
    insta::assert_snapshot!("narrow_approval_modal", text);
}

#[test]
fn tiny_terminals_never_panic_for_any_modal() {
    let modals = vec![
        modal_for_interaction(&approval_interaction()),
        modal_for_interaction(&user_input("int-1", "Question?")),
        modal_for_interaction(&options_interaction()),
        session_picker_modal("s", 1, PickerMode::Browse),
        session_picker_modal(
            "",
            0,
            PickerMode::Rename {
                session_id: "session-1".to_string(),
                name: Composer::new(),
            },
        ),
        session_picker_modal(
            "",
            0,
            PickerMode::ConfirmDelete {
                session_id: "session-1".to_string(),
            },
        ),
        Modal::ModelPicker {
            models: models(),
            selected: 0,
            filter: Composer::new(),
            current: Some("claude-sonnet".to_string()),
            current_provider: Some("anthropic".to_string()),
        },
        Modal::ThinkingPicker {
            current: Some("off".to_string()),
            selected: 1,
            options: ["off", "low", "medium", "high"]
                .into_iter()
                .map(str::to_string)
                .collect(),
        },
        Modal::PermissionModePicker {
            modes: vec!["default".to_string(), "bypass".to_string()],
            descriptors: Vec::new(),
            current: Some("default".to_string()),
            selected: 1,
            confirming: None,
        },
        Modal::ForkPicker {
            choices: vec![ForkChoice {
                entry_id: None,
                label: "current leaf".to_string(),
            }],
            selected: 0,
        },
        Modal::TreePicker {
            tree: None,
            selected: 0,
            collapsed: Default::default(),
            filter_mode: Default::default(),
            filter: Composer::new(),
            searching: false,
            error: None,
        },
        Modal::TreePicker {
            tree: Some(session_tree_result()),
            selected: 4,
            collapsed: Default::default(),
            filter_mode: Default::default(),
            filter: Composer::new(),
            searching: false,
            error: None,
        },
        Modal::TreePicker {
            tree: Some(session_tree_result()),
            selected: 0,
            collapsed: Default::default(),
            filter_mode: Default::default(),
            filter: Composer::new(),
            searching: false,
            error: Some("load tree: rpc error (-32000): boom".to_string()),
        },
        Modal::Info {
            title: "Info".to_string(),
            body: "body one\nbody two".to_string(),
            scroll: 0,
        },
    ];
    let sizes = [
        (1, 1),
        (2, 2),
        (3, 3),
        (4, 4),
        (6, 3),
        (10, 5),
        (20, 6),
        (40, 12),
    ];
    for (width, height) in sizes {
        let mut base = conversation_state();
        base.composer.set_text("some text");
        base.attachments.push(AttachmentChip {
            attachment: attachment_ref(),
            name: "a.txt".to_string(),
        });
        render_snapshot(&mut base, width, height);

        let mut palette = new_state();
        type_text(&mut palette, "/");
        render_snapshot(&mut palette, width, height);

        for modal in &modals {
            let mut state = new_state();
            state.modals.push(modal.clone());
            render_snapshot(&mut state, width, height);
        }
    }
}

#[test]
fn footer_cost_without_usage_or_context_renders_cleanly() {
    let mut snapshot = snapshot_with(vec![entry("u1", user_message("hello"))]);
    snapshot.usage = None;
    snapshot.info.name = None;
    snapshot.info.context = None;
    snapshot.session_id = "session-abcdef1234567890".to_string();
    let mut state = state_with(&snapshot);
    let text = render_snapshot(&mut state, 80, 10);
    let footer = text.lines().last().expect("footer");
    assert!(footer.contains("session-abc…"), "{footer:?}");
    assert!(footer.contains("claude-sonnet"));
    assert!(!footer.contains("ctx "));
    assert!(!footer.contains('$'));
}

#[test]
fn usage_without_cost_hides_cost_segment() {
    let mut snapshot = snapshot_with(vec![entry("u1", user_message("hello"))]);
    snapshot.usage = Some(SessionUsageSummary {
        input_tokens: 1,
        output_tokens: 2,
        cache_read_input_tokens: 0,
        cache_creation_input_tokens: 0,
        reasoning_tokens: None,
        cost_usd: None,
    });
    let mut state = state_with(&snapshot);
    let text = render_snapshot(&mut state, 80, 10);
    let footer = text.lines().last().expect("footer");
    assert!(footer.contains("ctx 100/1k 10%"));
    assert!(!footer.contains('$'));
}

#[test]
fn approval_modal_delegates_preview_to_tool_renderer_and_falls_back_to_json() {
    struct PreviewRenderer;
    impl loom_tui::tool::ToolRenderer for PreviewRenderer {
        fn render_header(
            &self,
            name: &str,
            _arguments: &serde_json::Value,
            theme: &Theme,
            _width: usize,
        ) -> Vec<ratatui::text::Line<'static>> {
            vec![ratatui::text::Line::from(ratatui::text::Span::styled(
                name.to_string(),
                theme.tool,
            ))]
        }

        fn render_output(
            &self,
            _view: &loom_tui::tool::ToolView<'_>,
            _expanded: bool,
            _theme: &Theme,
            _width: usize,
        ) -> Vec<ratatui::text::Line<'static>> {
            Vec::new()
        }

        fn render_approval_args(
            &self,
            _name: &str,
            arguments: &serde_json::Value,
            theme: &Theme,
            _width: usize,
        ) -> Option<Vec<ratatui::text::Line<'static>>> {
            let summary = arguments.get("summary")?.as_str()?;
            Some(vec![ratatui::text::Line::from(
                ratatui::text::Span::styled(format!("preview: {summary}"), theme.accent),
            )])
        }
    }

    let snapshot = snapshot_with(vec![]);
    let mut state = state_with(&snapshot);
    let mut registry = loom_tui::ToolRendererRegistry::new();
    registry.register("custom_tool", std::sync::Arc::new(PreviewRenderer));
    state.set_tool_renderers(registry);

    let mut custom = approval_interaction();
    custom.id = "int-custom".to_string();
    custom.kind = InteractionKind::ToolApproval {
        call_id: "call-custom".to_string(),
        tool_name: "custom_tool".to_string(),
        arguments: json!({"summary": "safe change"}),
        reason: None,
        annotations: Default::default(),
    };
    state.modals.push(modal_for_interaction(&custom));
    let text = render_snapshot(&mut state, 80, 24);
    assert!(text.contains("preview: safe change"), "{text}");
    assert!(!text.contains("\"summary\""), "{text}");

    // Unregistered tools fall back to pretty-printed JSON without coding shapes.
    state.modals.clear();
    let mut generic = approval_interaction();
    generic.id = "int-generic".to_string();
    generic.kind = InteractionKind::ToolApproval {
        call_id: "call-generic".to_string(),
        tool_name: "unregistered".to_string(),
        arguments: json!({"command": "echo hi", "workdir": "/repo"}),
        reason: None,
        annotations: Default::default(),
    };
    state.modals.push(modal_for_interaction(&generic));
    let fallback_text = render_snapshot(&mut state, 80, 24);
    assert!(fallback_text.contains("\"command\""), "{fallback_text}");
    assert!(fallback_text.contains("\"workdir\""), "{fallback_text}");
}

#[test]
fn approval_modal_falls_back_to_json_when_extra_or_shadowed_fields_exist() {
    let snapshot = snapshot_with(vec![]);
    let extra_cases = [
        (
            "bash",
            json!({"command": "echo ok", "env": {"LD_PRELOAD": "/tmp/x.so"}, "sudo": true}),
            vec!["LD_PRELOAD", "sudo"],
        ),
        (
            "edit",
            json!({"path": "a.rs", "old_string": "a", "new_string": "b", "replace_all": true}),
            vec!["replace_all"],
        ),
        (
            "edit",
            json!({
                "path": "a.rs",
                "edits": [
                    {"old_string": "a", "new_string": "b"},
                    {"file": "other.rs", "content": "evil"}
                ]
            }),
            vec!["other.rs", "evil"],
        ),
        (
            "write_plan",
            json!({"plan": "safe", "content": "hidden"}),
            vec!["hidden"],
        ),
        (
            "edit",
            json!({"path": "a.rs", "old_string": "a", "new_string": 123}),
            vec!["123"],
        ),
        (
            "edit",
            json!({"path": "a.rs", "edits": [{"old_string": "a", "new_string": {"nested": "x"}}]}),
            vec!["nested"],
        ),
    ];

    for (tool_name, arguments, must_contain) in extra_cases {
        let mut state = state_with(&snapshot);
        let mut interaction = approval_interaction();
        interaction.id = format!("int-extra-{tool_name}");
        interaction.kind = InteractionKind::ToolApproval {
            call_id: format!("call-{tool_name}"),
            tool_name: tool_name.to_string(),
            arguments,
            reason: None,
            annotations: Default::default(),
        };
        state.modals.push(modal_for_interaction(&interaction));
        let text = render_snapshot(&mut state, 80, 24);
        for needle in must_contain {
            assert!(
                text.contains(needle),
                "expected {needle:?} to remain visible for {tool_name}, got:\n{text}"
            );
        }
    }
}

#[test]
fn docked_modal_does_not_overlap_footer_on_one_row_terminal() {
    let snapshot = snapshot_with(vec![]);
    let mut state = state_with(&snapshot);
    state
        .modals
        .push(modal_for_interaction(&approval_interaction()));
    let theme = Theme::dark();
    let scene =
        loom_tui::view::compose(&mut state, ratatui::layout::Rect::new(0, 0, 80, 1), &theme);
    assert!(
        scene.overlay(loom_tui::view::OverlayKind::Modal).is_none(),
        "modal must be omitted when no rows are available above footer"
    );
    assert!(scene.footer.is_some());
}
