use crate::app_support::*;
use crossterm::event::{KeyCode, KeyModifiers};
use loom_app_client::{
    ApprovalMode, CommandAction, CommandActionKind, CommandInfo, CommandKind, GrantScope,
    InteractionKind, PendingInteraction, PermissionModeDescriptor, PermissionModeRisk,
    SessionEvent,
};
use loom_tui::{AppState, Effect, KeyStroke, Modal, RpcOutcome, Theme, render_frame};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::json;

fn five_mode_state() -> AppState {
    let mut state = new_state();
    state.capabilities.permission_modes = vec![
        "default".into(),
        "accept-edits".into(),
        "guarded".into(),
        "dont-ask".into(),
        "bypass".into(),
    ];
    state.capabilities.permission_mode_descriptors = vec![
        PermissionModeDescriptor {
            id: "default".into(),
            label: Some("Default (Ask)".into()),
            risk: Some(PermissionModeRisk::Low),
            aliases: vec!["review".into(), "request-review".into()],
            cycle_eligible: true,
            ..Default::default()
        },
        PermissionModeDescriptor {
            id: "accept-edits".into(),
            label: Some("Accept Edits".into()),
            risk: Some(PermissionModeRisk::Low),
            aliases: vec!["auto".into(), "edits".into()],
            cycle_eligible: true,
            ..Default::default()
        },
        PermissionModeDescriptor {
            id: "guarded".into(),
            label: Some("Guarded".into()),
            risk: Some(PermissionModeRisk::Medium),
            aliases: vec!["safe-auto".into()],
            cycle_eligible: true,
            ..Default::default()
        },
        PermissionModeDescriptor {
            id: "dont-ask".into(),
            label: Some("Don't Ask (Deny)".into()),
            risk: Some(PermissionModeRisk::Medium),
            aliases: vec!["ci".into()],
            cycle_eligible: false,
            ..Default::default()
        },
        PermissionModeDescriptor {
            id: "bypass".into(),
            label: Some("Bypass All (Turbo)".into()),
            risk: Some(PermissionModeRisk::High),
            aliases: vec!["turbo".into(), "yolo".into()],
            cycle_eligible: false,
            ..Default::default()
        },
    ];
    state.capabilities.approval_recorder = true;
    state.info.permission_mode = Some("default".into());
    state.set_commands(vec![CommandInfo {
        name: "mode".into(),
        description: "Set permission mode".into(),
        kind: CommandKind::Builtin,
        source: Some("builtin".into()),
        aliases: Vec::new(),
        argument_hint: None,
        output_action: loom_app_client::CommandOutputAction::Display,
        action: Some(CommandAction {
            kind: CommandActionKind::PickPermissionMode,
            options: Vec::new(),
        }),
        has_completions: false,
        hidden: false,
        overrides_local: false,
        keybinding_hint: None,
    }]);
    state
}

fn render_text(state: &mut AppState, width: u16, height: u16) -> String {
    let theme = Theme::dark();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("test terminal");
    terminal
        .draw(|frame| render_frame(frame, state, &theme))
        .expect("draw frame");
    let buf = terminal.backend().buffer();
    let mut out = String::new();
    for y in 0..height {
        for x in 0..width {
            out.push_str(buf[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

#[test]
fn mode_aliases_high_risk_confirm_safe_cycle_completions_and_notice() {
    let mut state = five_mode_state();

    // Direct alias `/mode auto` resolves to canonical `accept-edits`.
    type_text(&mut state, "/mode auto");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert_eq!(
        effects,
        vec![Effect::SetPermissionMode {
            mode: "accept-edits".into(),
            quick_switch_id: None,
        }]
    );

    // Direct high-risk alias `/mode turbo` opens confirmation modal instead of switching.
    type_text(&mut state, "/mode turbo");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert!(matches!(
        state.modals.top(),
        Some(Modal::PermissionModePicker {
            confirming: Some(_),
            ..
        })
    ));
    // Dismiss confirmation modal.
    press(&mut state, key(KeyCode::Char('n')));
    press(&mut state, key(KeyCode::Esc));

    // Shift+Tab cycles strictly over cycle_eligible modes (default -> accept-edits -> guarded -> default).
    let backtab = KeyStroke::new(KeyCode::BackTab, KeyModifiers::NONE);
    let e1 = press(&mut state, backtab);
    assert_eq!(
        e1,
        vec![Effect::SetPermissionMode {
            mode: "accept-edits".into(),
            quick_switch_id: None,
        }]
    );
    state.apply_rpc(RpcOutcome::PermissionModeSet {
        session_id: state.session_id.clone(),
        quick_switch_id: None,
        result: Ok("accept-edits".into()),
    });
    let e2 = press(&mut state, backtab);
    assert_eq!(
        e2,
        vec![Effect::SetPermissionMode {
            mode: "guarded".into(),
            quick_switch_id: None,
        }]
    );
    state.apply_rpc(RpcOutcome::PermissionModeSet {
        session_id: state.session_id.clone(),
        quick_switch_id: None,
        result: Ok("guarded".into()),
    });
    let e3 = press(&mut state, backtab);
    assert_eq!(
        e3,
        vec![Effect::SetPermissionMode {
            mode: "default".into(),
            quick_switch_id: None,
        }]
    );

    // Notice emitted on PermissionModeSet success and footer renders descriptor label.
    let rendered = render_text(&mut state, 100, 24);
    assert!(
        rendered.contains("Permission mode set to Guarded (guarded)"),
        "{rendered}"
    );
    assert!(rendered.contains("Guarded"), "{rendered}");

    // Local `/mode <prefix>` completion populates matching descriptor items.
    type_text(&mut state, "/mode au");
    assert!(state.command_completion.is_open());
    assert_eq!(
        state.command_completion.items()[0].insert_text,
        "accept-edits"
    );
}

#[test]
fn approval_modal_renders_unavailable_reason_and_quick_switch_guard() {
    let mut state = five_mode_state();
    let standard = PendingInteraction::tool_approval(
        "int-1",
        "c1",
        "bash",
        json!({"command": "cargo test"}),
        Some("tool `bash` requires approval".into()),
    )
    .with_execution_correlation(Some("inv-42".into()), Some("op-99".into()), Some(2))
    .with_argument_digest("sha256:abc123")
    .with_scope_options(vec![
        GrantScope::Once,
        GrantScope::Session {
            key: "Command prefix: cargo test *".into(),
        },
    ])
    .with_suggestions(vec!["Command prefix: cargo test *".into()])
    .with_execution_scope(Some("local".into()), Some("Local host".into()));
    state.handle_session_event(&event(
        11,
        SessionEvent::InteractionPending {
            interaction: standard,
        },
    ));
    let text = render_text(&mut state, 100, 28);
    assert!(text.contains("Local host"), "{text}");
    assert!(text.contains("g: Switch to Guarded & allow"), "{text}");

    // Bypass 1s guard and press 'g' -> emits ONLY SetPermissionMode first so
    // ResolveInteraction cannot race ahead on the control lane.
    if let Some(Modal::Approval { guard_until, .. }) = state.modals.top_mut() {
        *guard_until = None;
    }
    let effects = press(&mut state, key(KeyCode::Char('g')));
    let qs_id = match effects.as_slice() {
        [
            Effect::SetPermissionMode {
                mode,
                quick_switch_id: Some(id),
            },
        ] if mode == "guarded" => *id,
        other => panic!("expected quick-switch SetPermissionMode(guarded), got {other:?}"),
    };
    let resolve_effects = state.apply_rpc(loom_tui::RpcOutcome::PermissionModeSet {
        session_id: state.session_id.clone(),
        quick_switch_id: Some(qs_id),
        result: Ok("guarded".into()),
    });
    assert_eq!(resolve_effects.len(), 1);
    match &resolve_effects[0] {
        Effect::ResolveInteraction {
            interaction_id,
            invocation_id,
            operation_id,
            attempt,
            argument_digest,
            resolution,
            ..
        } => {
            assert_eq!(interaction_id, "int-1");
            assert_eq!(invocation_id.as_deref(), Some("inv-42"));
            assert_eq!(operation_id.as_deref(), Some("op-99"));
            assert_eq!(*attempt, Some(2));
            assert_eq!(argument_digest.as_deref(), Some("sha256:abc123"));
            assert_eq!(
                *resolution,
                loom_app_client::InteractionResolution::approved_with_scope(GrantScope::Once)
            );
        }
        other => panic!("expected ResolveInteraction, got {other:?}"),
    }

    // UserOnce approval shows unavailable reason and NEVER offers quick-switch.
    let user_once = PendingInteraction::new(
        "int-2",
        InteractionKind::ToolApproval {
            call_id: "c2".into(),
            tool_name: "bash".into(),
            arguments: json!({"command": "rm -rf /"}),
            reason: Some("dangerous command".into()),
            annotations: Default::default(),
        },
    )
    .with_approval_mode(ApprovalMode::UserOnce)
    .with_scope_options(vec![GrantScope::Once])
    .with_always_allow_unavailable_reason("Requires single-use human confirmation");
    state.handle_session_event(&event(
        12,
        SessionEvent::InteractionPending {
            interaction: user_once,
        },
    ));
    let text = render_text(&mut state, 100, 28);
    assert!(
        text.contains("Requires single-use human confirmation"),
        "{text}"
    );
    assert!(!text.contains("Switch to Guarded"), "{text}");
}

#[test]
fn high_risk_direct_mode_works_when_permission_modes_list_is_empty() {
    let mut state = five_mode_state();
    state.capabilities.permission_modes.clear();

    type_text(&mut state, "/mode turbo");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(effects.is_empty());
    match state.modals.top() {
        Some(Modal::PermissionModePicker {
            modes,
            selected,
            confirming,
            ..
        }) => {
            assert_eq!(
                modes,
                &vec!["default", "accept-edits", "guarded", "dont-ask", "bypass"]
            );
            assert_eq!(*selected, 4);
            assert_eq!(*confirming, Some(4));
        }
        other => panic!("expected PermissionModePicker confirmation modal, got {other:?}"),
    }
}

#[test]
fn stale_permission_mode_set_from_previous_session_is_ignored() {
    let mut state = five_mode_state();
    state.session_id = "session-b".into();
    state.info.permission_mode = Some("default".into());

    let effects = state.apply_rpc(RpcOutcome::PermissionModeSet {
        session_id: "session-a".into(),
        quick_switch_id: None,
        result: Ok("bypass".into()),
    });
    assert!(effects.is_empty());
    assert_eq!(state.info.permission_mode.as_deref(), Some("default"));
    let rendered = render_text(&mut state, 100, 24);
    assert!(
        !rendered.contains("Permission mode set to"),
        "stale session outcome must not emit notice: {rendered}"
    );

    let err_effects = state.apply_rpc(RpcOutcome::PermissionModeSet {
        session_id: "session-a".into(),
        quick_switch_id: None,
        result: Err(loom_app_client::ClientError::Protocol(
            "stale failure".into(),
        )),
    });
    assert!(err_effects.is_empty());
    let rendered = render_text(&mut state, 100, 24);
    assert!(
        !rendered.contains("stale failure"),
        "stale session error must not emit error notice: {rendered}"
    );
}

#[test]
fn mode_ceiling_filters_alias_completions_and_cycle_when_permission_modes_omits_descriptor() {
    let mut state = five_mode_state();
    state
        .capabilities
        .permission_modes
        .retain(|mode| mode != "bypass");

    // Direct alias for an omitted descriptor mode is rejected without effects or modals.
    type_text(&mut state, "/mode turbo");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(effects.is_empty());
    assert!(state.modals.is_empty());
    let rendered = render_text(&mut state, 100, 24);
    assert!(rendered.contains("unknown permission mode"), "{rendered}");

    // Completions never advertise the omitted high-risk mode.
    type_text(&mut state, "/mode bla");
    let items = state.command_completion.items().to_vec();
    assert!(
        items.iter().all(|item| item.insert_text != "bypass"),
        "{items:?}"
    );
    press(&mut state, key(KeyCode::Esc));

    // Shift+Tab from `guarded` wraps back to `default`, skipping omitted `bypass`.
    state.info.permission_mode = Some("guarded".into());
    let effects = press(
        &mut state,
        KeyStroke::new(KeyCode::BackTab, KeyModifiers::NONE),
    );
    assert_eq!(
        effects,
        vec![Effect::SetPermissionMode {
            mode: "default".into(),
            quick_switch_id: None,
        }]
    );
}

#[test]
fn shift_tab_cycle_fails_closed_without_mode_descriptors() {
    let mut state = five_mode_state();
    state.capabilities.permission_mode_descriptors.clear();
    state.info.permission_mode = Some("default".into());
    let effects = press(
        &mut state,
        KeyStroke::new(KeyCode::BackTab, KeyModifiers::NONE),
    );
    assert!(
        effects.is_empty(),
        "descriptor-less servers must not cycle raw modes blindly: {effects:?}"
    );
}
