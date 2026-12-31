use std::collections::BTreeSet;

use crate::app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::SessionListEntry;
use loom_tui::app::MODAL_SCROLL_PAGE;
use loom_tui::{
    Composer, Effect, ForkChoice, KeyStroke, Modal, PickerMode, SessionTarget, filter_models,
    filter_sessions,
};

fn entries() -> Vec<SessionListEntry> {
    vec![
        session_entry("session-1", Some("Current")),
        session_entry("session-2", Some("Second")),
        session_entry("session-3", None),
    ]
}

fn session_picker_state() -> loom_tui::AppState {
    let mut state = new_state();
    state.modals.push(Modal::SessionPicker {
        entries: entries(),
        loading: false,
        load_id: 0,
        filter: Composer::new(),
        selected: 0,
        mode: PickerMode::Browse,
        current_session: Some("session-1".to_string()),
    });
    state
}

fn picker_selected(state: &loom_tui::AppState) -> usize {
    match state.modals.top() {
        Some(Modal::SessionPicker { selected, .. }) => *selected,
        other => panic!("expected session picker, got {other:?}"),
    }
}

fn picker_mode(state: &loom_tui::AppState) -> &PickerMode {
    match state.modals.top() {
        Some(Modal::SessionPicker { mode, .. }) => mode,
        other => panic!("expected session picker, got {other:?}"),
    }
}

fn picker_filter(state: &loom_tui::AppState) -> String {
    match state.modals.top() {
        Some(Modal::SessionPicker { filter, .. }) => filter.expanded_text(),
        other => panic!("expected session picker, got {other:?}"),
    }
}

#[test]
fn session_picker_esc_closes() {
    let mut state = session_picker_state();
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn session_picker_selection_clamps() {
    let mut state = session_picker_state();
    press(&mut state, key(KeyCode::Up));
    assert_eq!(picker_selected(&state), 0);
    press(&mut state, key(KeyCode::Down));
    assert_eq!(picker_selected(&state), 1);
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Down));
    assert_eq!(picker_selected(&state), 2);
    press(&mut state, key(KeyCode::Up));
    assert_eq!(picker_selected(&state), 1);
}

#[test]
fn session_picker_enter_resumes_other_or_closes_current() {
    let mut state = session_picker_state();
    press(&mut state, key(KeyCode::Down));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::OpenSession {
            target: SessionTarget::Resume("session-2".to_string())
        }]
    );
    assert!(state.modals.is_empty());

    let mut state = session_picker_state();
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn session_picker_filters_case_insensitively() {
    let mut state = session_picker_state();
    press(&mut state, key(KeyCode::Down));
    type_text(&mut state, "SEC");
    assert_eq!(picker_filter(&state), "SEC");
    // Typing changes the filter and resets selection to the top.
    assert_eq!(picker_selected(&state), 0);
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::OpenSession {
            target: SessionTarget::Resume("session-2".to_string())
        }]
    );
}

#[test]
fn session_picker_empty_filter_result_ignores_enter_and_navigation() {
    let mut state = session_picker_state();
    type_text(&mut state, "zzz");
    assert_eq!(picker_selected(&state), 0);
    assert!(press(&mut state, key(KeyCode::Up)).is_empty());
    assert!(press(&mut state, key(KeyCode::Down)).is_empty());
    assert_eq!(picker_selected(&state), 0);
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert_eq!(state.modals.len(), 1);
    press(&mut state, key(KeyCode::Esc));
    assert!(state.modals.is_empty());
}

#[test]
fn session_picker_paste_filters_single_line() {
    let mut state = session_picker_state();
    press(&mut state, key(KeyCode::Down));
    paste(&mut state, "session\n2");
    assert_eq!(picker_filter(&state), "session 2");
    assert_eq!(picker_selected(&state), 0);
    paste(&mut state, "\u{0007}");
    // Control characters are stripped by the editor sanitizer.
    assert_eq!(picker_filter(&state), "session 2");
}

#[test]
fn session_picker_new_session_shortcut() {
    let mut state = session_picker_state();
    let effects = press(&mut state, ch('n'));
    assert_eq!(
        effects,
        vec![Effect::OpenSession {
            target: SessionTarget::New { model: None }
        }]
    );
    assert!(state.modals.is_empty());

    let mut state = session_picker_state();
    let effects = press(&mut state, ctrl('n'));
    assert_eq!(
        effects,
        vec![Effect::OpenSession {
            target: SessionTarget::New { model: None }
        }]
    );
}

#[test]
fn session_picker_rename_mode_flow() {
    let mut state = session_picker_state();
    press(&mut state, key(KeyCode::Down));
    // Shortcut r enters rename mode prefilled with the current name.
    assert!(press(&mut state, ch('r')).is_empty());
    match picker_mode(&state) {
        PickerMode::Rename { session_id, name } => {
            assert_eq!(session_id, "session-2");
            assert_eq!(name.expanded_text(), "Second");
        }
        other => panic!("expected rename mode, got {other:?}"),
    }
    // Esc returns to browse without closing the picker.
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(matches!(picker_mode(&state), PickerMode::Browse));
    assert_eq!(state.modals.len(), 1);

    press(&mut state, ch('r'));
    // Ctrl+U clears the prefilled name.
    press(&mut state, ctrl('u'));
    type_text(&mut state, "Fresh Name");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::Rename {
            session_id: "session-2".to_string(),
            name: "Fresh Name".to_string(),
        }]
    );
    assert!(matches!(picker_mode(&state), PickerMode::Browse));
    assert_eq!(state.modals.len(), 1);
}

#[test]
fn session_picker_rename_ignores_empty_name_and_navigation() {
    let mut state = session_picker_state();
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Down));
    assert_eq!(picker_selected(&state), 2);
    press(&mut state, ch('r'));
    // Entry has no name, so the editor starts empty.
    match picker_mode(&state) {
        PickerMode::Rename { session_id, name } => {
            assert_eq!(session_id, "session-3");
            assert!(name.is_empty());
        }
        other => panic!("expected rename mode, got {other:?}"),
    }
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(matches!(picker_mode(&state), PickerMode::Rename { .. }));
    assert!(press(&mut state, key(KeyCode::Up)).is_empty());
    assert!(press(&mut state, key(KeyCode::Down)).is_empty());
    type_text(&mut state, "Third");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::Rename {
            session_id: "session-3".to_string(),
            name: "Third".to_string(),
        }]
    );
}

#[test]
fn session_picker_rename_ignores_blank_whitespace_name() {
    let mut state = session_picker_state();
    press(&mut state, key(KeyCode::Down));
    press(&mut state, ch('r'));
    press(&mut state, ctrl('u'));
    type_text(&mut state, "   ");
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(matches!(picker_mode(&state), PickerMode::Rename { .. }));
}

#[test]
fn session_picker_paste_goes_to_rename_editor() {
    let mut state = session_picker_state();
    press(&mut state, key(KeyCode::Down));
    press(&mut state, ch('r'));
    press(&mut state, ctrl('u'));
    paste(&mut state, "new\nname");
    match picker_mode(&state) {
        PickerMode::Rename { name, .. } => assert_eq!(name.expanded_text(), "new name"),
        other => panic!("expected rename mode, got {other:?}"),
    }
}

#[test]
fn session_picker_delete_confirmation_flow() {
    let mut state = session_picker_state();
    press(&mut state, key(KeyCode::Down));
    assert!(press(&mut state, ch('d')).is_empty());
    match picker_mode(&state) {
        PickerMode::ConfirmDelete { session_id } => assert_eq!(session_id, "session-2"),
        other => panic!("expected confirm delete, got {other:?}"),
    }
    // Unrelated keys keep the confirmation open.
    assert!(press(&mut state, ch('z')).is_empty());
    assert!(matches!(
        picker_mode(&state),
        PickerMode::ConfirmDelete { .. }
    ));
    // n cancels.
    assert!(press(&mut state, ch('n')).is_empty());
    assert!(matches!(picker_mode(&state), PickerMode::Browse));

    press(&mut state, ch('d'));
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(matches!(picker_mode(&state), PickerMode::Browse));

    press(&mut state, ch('d'));
    let effects = press(&mut state, ch('y'));
    assert_eq!(
        effects,
        vec![Effect::DeleteSession("session-2".to_string())]
    );
    assert!(matches!(picker_mode(&state), PickerMode::Browse));
    assert_eq!(state.modals.len(), 1);

    press(&mut state, ch('d'));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::DeleteSession("session-2".to_string())]
    );
    assert!(matches!(picker_mode(&state), PickerMode::Browse));
}

#[test]
fn session_picker_shortcuts_require_empty_filter_unless_ctrl() {
    let mut state = session_picker_state();
    type_text(&mut state, "x");
    // With a non-empty filter, plain r/d/n edit the filter.
    press(&mut state, ch('r'));
    press(&mut state, ch('d'));
    press(&mut state, ch('n'));
    assert_eq!(picker_filter(&state), "xrdn");
    assert!(matches!(picker_mode(&state), PickerMode::Browse));
    assert_eq!(state.modals.len(), 1);

    // Ctrl shortcuts still work with a filter present.
    press(&mut state, ctrl('u'));
    type_text(&mut state, "session-2");
    let effects = press(&mut state, ctrl('d'));
    assert!(effects.is_empty());
    match picker_mode(&state) {
        PickerMode::ConfirmDelete { session_id } => assert_eq!(session_id, "session-2"),
        other => panic!("expected confirm delete, got {other:?}"),
    }
}

#[test]
fn session_picker_ctrl_r_enters_rename_with_filter() {
    let mut state = session_picker_state();
    type_text(&mut state, "session-2");
    press(&mut state, ctrl('r'));
    match picker_mode(&state) {
        PickerMode::Rename { session_id, name } => {
            assert_eq!(session_id, "session-2");
            assert_eq!(name.expanded_text(), "Second");
        }
        other => panic!("expected rename mode, got {other:?}"),
    }
}

#[test]
fn session_picker_alt_enter_opens_in_new_tab() {
    let mut state = session_picker_state();
    let effects = press(&mut state, alt_enter());
    assert_eq!(
        effects,
        vec![Effect::OpenSessionInNewTab {
            target: SessionTarget::Resume("session-1".to_string())
        }]
    );
    assert!(state.modals.is_empty());

    let mut state = session_picker_state();
    press(&mut state, key(KeyCode::Down));
    let effects = press(&mut state, alt_enter());
    assert_eq!(
        effects,
        vec![Effect::OpenSessionInNewTab {
            target: SessionTarget::Resume("session-2".to_string())
        }]
    );
    assert!(state.modals.is_empty());
}

fn model_picker_state() -> loom_tui::AppState {
    let mut state = new_state();
    state.modals.push(Modal::ModelPicker {
        models: models(),
        selected: 0,
        filter: Composer::new(),
        current: Some("claude-sonnet".to_string()),
        current_provider: Some("anthropic".to_string()),
    });
    state
}

fn model_selected(state: &loom_tui::AppState) -> usize {
    match state.modals.top() {
        Some(Modal::ModelPicker { selected, .. }) => *selected,
        other => panic!("expected model picker, got {other:?}"),
    }
}

#[test]
fn model_picker_navigation_and_selection() {
    let mut state = model_picker_state();
    press(&mut state, key(KeyCode::Up));
    assert_eq!(model_selected(&state), 0);
    press(&mut state, key(KeyCode::Down));
    assert_eq!(model_selected(&state), 1);
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::SetModel {
            model: "claude-opus".to_string(),
            provider: Some("anthropic".to_string()),
        }]
    );
    assert!(state.modals.is_empty());
}

#[test]
fn model_picker_filter_and_enter() {
    let mut state = model_picker_state();
    type_text(&mut state, "openai");
    assert_eq!(model_selected(&state), 0);
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::SetModel {
            model: "gpt-4o".to_string(),
            provider: Some("openai".to_string()),
        }]
    );

    let mut state = model_picker_state();
    type_text(&mut state, "nothing");
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert_eq!(state.modals.len(), 1);
}

#[test]
fn model_picker_esc_closes_and_paste_filters() {
    let mut state = model_picker_state();
    press(&mut state, key(KeyCode::Down));
    paste(&mut state, "anthropic\n");
    match state.modals.top() {
        Some(Modal::ModelPicker {
            filter, selected, ..
        }) => {
            assert_eq!(filter.expanded_text(), "anthropic ");
            assert_eq!(*selected, 0);
        }
        other => panic!("expected model picker, got {other:?}"),
    }
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(state.modals.is_empty());
}

fn thinking_state(selected: usize) -> loom_tui::AppState {
    let mut state = new_state();
    state.modals.push(Modal::ThinkingPicker {
        current: Some("off".to_string()),
        selected,
        options: ["off", "low", "medium", "high"]
            .into_iter()
            .map(str::to_string)
            .collect(),
    });
    state
}

#[test]
fn thinking_picker_navigation_and_selection() {
    let mut state = thinking_state(0);
    press(&mut state, key(KeyCode::Up));
    match state.modals.top() {
        Some(Modal::ThinkingPicker { selected, .. }) => assert_eq!(*selected, 0),
        other => panic!("expected thinking picker, got {other:?}"),
    }
    press(&mut state, key(KeyCode::Down));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(effects, vec![Effect::SetThinking("low".to_string())]);
    assert!(state.modals.is_empty());

    let mut state = thinking_state(3);
    press(&mut state, key(KeyCode::Down));
    match state.modals.top() {
        Some(Modal::ThinkingPicker { selected, .. }) => assert_eq!(*selected, 3),
        other => panic!("expected thinking picker, got {other:?}"),
    }
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(state.modals.is_empty());
}

fn permission_state(selected: usize) -> loom_tui::AppState {
    let mut state = new_state();
    state.modals.push(Modal::PermissionModePicker {
        modes: loom_app_client::PermissionMode::BUILTIN_MODES
            .iter()
            .map(|mode| mode.to_string())
            .collect(),
        descriptors: Vec::new(),
        current: Some("default".to_string()),
        selected,
        confirming: None,
    });
    state
}

#[test]
fn permission_mode_picker_navigation_and_selection() {
    let mut state = permission_state(0);
    press(&mut state, key(KeyCode::Down));
    press(&mut state, key(KeyCode::Down));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::SetPermissionMode {
            mode: "guarded".to_string(),
            quick_switch_id: None,
        }]
    );
    assert!(state.modals.is_empty());

    let mut state = permission_state(4);
    press(&mut state, key(KeyCode::Down));
    match state.modals.top() {
        Some(Modal::PermissionModePicker { selected, .. }) => assert_eq!(*selected, 4),
        other => panic!("expected permission picker, got {other:?}"),
    }
    press(&mut state, key(KeyCode::Up));
    match state.modals.top() {
        Some(Modal::PermissionModePicker { selected, .. }) => assert_eq!(*selected, 3),
        other => panic!("expected permission picker, got {other:?}"),
    }
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn permission_mode_picker_descriptors_digit_jump_and_high_risk_confirm() {
    use loom_app_client::{PermissionModeDescriptor, PermissionModeRisk};
    let descriptors = vec![
        PermissionModeDescriptor {
            id: "default".to_string(),
            label: Some("Request Review".to_string()),
            description: Some("Ask before editing files or running commands.".to_string()),
            risk: Some(PermissionModeRisk::Low),
            badge: Some("From settings".to_string()),
            disabled_reason: None,
            aliases: Vec::new(),
            cycle_eligible: true,
        },
        PermissionModeDescriptor {
            id: "bypass".to_string(),
            label: Some("Turbo (Bypass)".to_string()),
            description: Some("Run all tool calls without approval restrictions.".to_string()),
            risk: Some(PermissionModeRisk::High),
            badge: None,
            disabled_reason: None,
            aliases: Vec::new(),
            cycle_eligible: false,
        },
    ];
    let mut state = new_state();
    state.modals.push(Modal::PermissionModePicker {
        modes: vec!["default".to_string(), "bypass".to_string()],
        descriptors,
        current: Some("default".to_string()),
        selected: 0,
        confirming: None,
    });

    // Digit `2` selects the high-risk mode and enters confirmation instead of applying immediately.
    let effects = press(&mut state, key(KeyCode::Char('2')));
    assert!(effects.is_empty());
    match state.modals.top() {
        Some(Modal::PermissionModePicker {
            selected,
            confirming,
            ..
        }) => {
            assert_eq!(*selected, 1);
            assert_eq!(*confirming, Some(1));
        }
        other => panic!("expected confirming permission picker, got {other:?}"),
    }

    // Cancelling confirmation returns to the picker.
    assert!(press(&mut state, key(KeyCode::Char('n'))).is_empty());
    match state.modals.top() {
        Some(Modal::PermissionModePicker { confirming, .. }) => assert_eq!(*confirming, None),
        other => panic!("expected permission picker after cancel, got {other:?}"),
    }

    // Pressing Enter on high-risk enters confirmation, then 'y' applies it.
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    let effects = press(&mut state, key(KeyCode::Char('y')));
    assert_eq!(
        effects,
        vec![Effect::SetPermissionMode {
            mode: "bypass".to_string(),
            quick_switch_id: None,
        }]
    );
    assert!(state.modals.is_empty());
}

#[test]
fn fork_picker_selects_entry_or_current_leaf() {
    let mut state = new_state();
    state.modals.push(Modal::ForkPicker {
        choices: vec![
            ForkChoice {
                entry_id: Some("u1".to_string()),
                label: "first".to_string(),
            },
            ForkChoice {
                entry_id: None,
                label: "current leaf".to_string(),
            },
        ],
        selected: 0,
    });
    press(&mut state, key(KeyCode::Down));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(effects, vec![Effect::Fork(None)]);
    assert!(state.modals.is_empty());

    let mut state = new_state();
    state.modals.push(Modal::ForkPicker {
        choices: vec![ForkChoice {
            entry_id: Some("u1".to_string()),
            label: "first".to_string(),
        }],
        selected: 0,
    });
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(effects, vec![Effect::Fork(Some("u1".to_string()))]);
}

#[test]
fn fork_picker_handles_empty_choices_and_esc() {
    let mut state = new_state();
    state.modals.push(Modal::ForkPicker {
        choices: Vec::new(),
        selected: 0,
    });
    press(&mut state, key(KeyCode::Down));
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(state.modals.is_empty());

    let mut state = new_state();
    state.modals.push(Modal::ForkPicker {
        choices: vec![ForkChoice {
            entry_id: Some("u1".to_string()),
            label: "first".to_string(),
        }],
        selected: 0,
    });
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(state.modals.is_empty());
}

fn info_modal(body: &str) -> Modal {
    Modal::Info {
        title: "Info".to_string(),
        body: body.to_string(),
        scroll: 0,
    }
}

fn scroll_of(state: &loom_tui::AppState) -> usize {
    match state.modals.top() {
        Some(Modal::Info { scroll, .. }) => *scroll,
        other => panic!("expected scrollable modal, got {other:?}"),
    }
}

#[test]
fn info_scroll_view_clamps_within_bounds() {
    let body: String = (0..25)
        .map(|i| format!("line {i}"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut state = new_state();
    state.modals.push(info_modal(&body));
    press(&mut state, key(KeyCode::Up));
    assert_eq!(scroll_of(&state), 0);
    press(&mut state, key(KeyCode::Down));
    assert_eq!(scroll_of(&state), 1);
    press(&mut state, key(KeyCode::PageDown));
    assert_eq!(scroll_of(&state), 1 + MODAL_SCROLL_PAGE);
    press(&mut state, key(KeyCode::PageDown));
    press(&mut state, key(KeyCode::PageDown));
    assert_eq!(scroll_of(&state), 24);
    press(&mut state, key(KeyCode::PageUp));
    assert_eq!(scroll_of(&state), 24usize.saturating_sub(MODAL_SCROLL_PAGE));
    press(&mut state, key(KeyCode::Home));
    assert_eq!(scroll_of(&state), 0);
    press(&mut state, key(KeyCode::End));
    assert_eq!(scroll_of(&state), 24);
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn info_scrolls_and_closes() {
    let mut state = new_state();
    state.modals.push(info_modal("one\ntwo\nthree"));
    press(&mut state, key(KeyCode::PageDown));
    assert_eq!(scroll_of(&state), 2);
    press(&mut state, key(KeyCode::PageUp));
    assert_eq!(scroll_of(&state), 0);
    assert!(press(&mut state, ch('x')).is_empty());
    assert_eq!(scroll_of(&state), 0);
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn filter_helpers_match_case_insensitively() {
    let sessions = entries();
    assert_eq!(filter_sessions(&sessions, "").len(), 3);
    let matched = filter_sessions(&sessions, "SECOND");
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].session_id, "session-2");
    let by_id = filter_sessions(&sessions, "session-3");
    assert_eq!(by_id.len(), 1);
    assert_eq!(by_id[0].session_id, "session-3");
    assert!(filter_sessions(&sessions, "nothing").is_empty());

    let all_models = models();
    assert_eq!(filter_models(&all_models, "").len(), 3);
    let openai = filter_models(&all_models, "OPENAI");
    assert_eq!(openai.len(), 1);
    assert_eq!(openai[0].id, "gpt-4o");
    let claude = filter_models(&all_models, "claude");
    let ids: BTreeSet<&str> = claude.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains("claude-opus"));
    assert!(ids.contains("claude-sonnet"));
}

#[test]
fn ctrl_enter_does_not_close_scrollable_modal() {
    let mut state = new_state();
    state.modals.push(info_modal("one"));
    let ctrl_enter = KeyStroke::new(KeyCode::Enter, KeyModifiers::CONTROL);
    assert!(press(&mut state, ctrl_enter).is_empty());
    assert_eq!(state.modals.len(), 1);
}

#[test]
fn model_picker_disambiguates_duplicate_model_ids_by_provider() {
    fn render_modal(state: &mut loom_tui::AppState) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
        let theme = loom_tui::Theme::dark();
        terminal
            .draw(|frame| loom_tui::render_frame(frame, state, &theme))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..12)
            .map(|y| (0..80).map(|x| buffer[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    let mut state = new_state();
    let shared = vec![
        model("shared-model", "provider-a"),
        model("shared-model", "provider-b"),
    ];
    state.set_models(shared);
    state.info.model = Some("shared-model".to_string());
    state.info.provider = Some("provider-b".to_string());

    run_slash(&mut state, "/model");
    assert_eq!(model_selected(&state), 1);

    let rendered = render_modal(&mut state);
    assert!(
        rendered.contains("* shared-model (provider-b)"),
        "expected provider-b marked active, got:\n{rendered}"
    );
    assert!(
        !rendered.contains("* shared-model (provider-a)"),
        "provider-a must not be marked active, got:\n{rendered}"
    );

    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::SetModel {
            model: "shared-model".to_string(),
            provider: Some("provider-b".to_string()),
        }]
    );

    // Without info.provider, matching falls back to model id.
    let mut fallback_state = new_state();
    fallback_state.set_models(vec![
        model("shared-model", "provider-a"),
        model("shared-model", "provider-b"),
    ]);
    fallback_state.info.model = Some("shared-model".to_string());
    fallback_state.info.provider = None;
    run_slash(&mut fallback_state, "/model");
    let rendered = render_modal(&mut fallback_state);
    assert!(
        rendered.contains("* shared-model (provider-a)"),
        "{rendered}"
    );
    assert!(
        rendered.contains("* shared-model (provider-b)"),
        "{rendered}"
    );
}
