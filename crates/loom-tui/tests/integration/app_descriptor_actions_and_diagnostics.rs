use crate::app_support::*;
use loom_app_client::{
    CommandAction, CommandActionKind, CommandInfo, CommandKind, CommandListResult,
    CommandOutputAction, CommandRunResult, DiagnosticSeverity, ExtensionReloadResult,
    ResourceDiagnosticInfo, ResourceReloadResult, ServerCapabilities, SessionContinueResult,
    SessionStatus, methods,
};
use loom_tui::{AppState, Effect, Modal, OpenedSession, RpcOutcome, Theme, render_frame};
use ratatui::Terminal;
use ratatui::backend::TestBackend;

fn action_cmd(name: &str, kind: CommandActionKind) -> CommandInfo {
    CommandInfo {
        name: name.to_string(),
        description: format!("Custom {name}"),
        kind: CommandKind::Extension,
        source: Some("secondary-host".to_string()),
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: Some(CommandAction::new(kind)),
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }
}

fn render_footer(state: &mut AppState, width: usize) -> String {
    let theme = Theme::dark();
    let height = 12u16;
    let mut terminal = Terminal::new(TestBackend::new(width as u16, height)).expect("terminal");
    terminal
        .draw(|frame| render_frame(frame, state, &theme))
        .expect("draw frame");
    let buffer = terminal.backend().buffer();
    let y = height - 1;
    (0..width as u16)
        .map(|x| buffer[(x, y)].symbol())
        .collect::<String>()
}

fn diag(
    code: &str,
    severity: DiagnosticSeverity,
    path: &str,
    message: &str,
) -> ResourceDiagnosticInfo {
    ResourceDiagnosticInfo {
        code: code.to_string(),
        severity,
        kind: Some("skill".to_string()),
        name: None,
        path: path.to_string(),
        replaced_path: None,
        message: message.to_string(),
    }
}

#[test]
fn pick_permission_mode_opens_picker_sets_direct_and_warns_when_unavailable() {
    let mut state = new_state();
    let mut caps = test_capabilities();
    caps.permission_modes = vec![
        "read-only".to_string(),
        "prompt".to_string(),
        "auto".to_string(),
    ];
    state.set_capabilities(caps);
    state.info.permission_mode = Some("prompt".to_string());
    state.set_commands(vec![action_cmd(
        "guard",
        CommandActionKind::PickPermissionMode,
    )]);

    let effects = run_slash(&mut state, "/guard");
    assert!(effects.is_empty());
    match state.modals.top() {
        Some(Modal::PermissionModePicker {
            modes,
            current,
            selected,
            ..
        }) => {
            assert_eq!(modes, &["read-only", "prompt", "auto"]);
            assert_eq!(current.as_deref(), Some("prompt"));
            assert_eq!(*selected, 1);
        }
        other => panic!("expected PermissionModePicker, got {other:?}"),
    }
    state.modals.pop();

    // Direct argument emits SetPermissionMode.
    let effects = run_slash(&mut state, "/guard auto");
    assert_eq!(
        effects,
        vec![Effect::SetPermissionMode {
            mode: "auto".to_string(),
            quick_switch_id: None,
        }]
    );

    // Empty permission_modes warns instead of opening an empty picker.
    let mut empty_caps = test_capabilities();
    empty_caps.permission_modes.clear();
    state.set_capabilities(empty_caps);
    let effects = run_slash(&mut state, "/guard");
    assert!(effects.is_empty());
    assert!(state.modals.is_empty());
    assert!(render(&mut state).contains("no permission modes available"));

    // Unsupported method warns cleanly.
    state.set_capabilities(ServerCapabilities::default());
    let effects = run_slash(&mut state, "/guard");
    assert!(effects.is_empty());
    assert!(state.modals.is_empty());
    assert!(render(&mut state).contains("permission mode switching is not supported"));
}

#[test]
fn extension_and_resource_reload_actions_dispatch_and_report_results() {
    let mut state = new_state();
    state.set_commands(vec![
        action_cmd("plugins", CommandActionKind::ListExtensions),
        action_cmd("refresh-plugins", CommandActionKind::ReloadExtensions),
        action_cmd("refresh-res", CommandActionKind::ReloadResources),
    ]);

    assert_eq!(
        run_slash(&mut state, "/plugins"),
        vec![Effect::ListExtensions]
    );
    assert_eq!(
        run_slash(&mut state, "/refresh-plugins"),
        vec![Effect::ReloadExtensions]
    );
    assert_eq!(
        run_slash(&mut state, "/refresh-res"),
        vec![Effect::ReloadResources]
    );

    // Unexpected arguments produce usage errors.
    assert!(run_slash(&mut state, "/plugins extra").is_empty());
    assert!(render(&mut state).contains("usage: /plugins"));
    assert!(run_slash(&mut state, "/refresh-plugins extra").is_empty());
    assert!(render(&mut state).contains("usage: /refresh-plugins"));
    assert!(run_slash(&mut state, "/refresh-res extra").is_empty());
    assert!(render(&mut state).contains("usage: /refresh-res"));

    // ResourcesReloaded reports summary, diagnostics, and refreshes commands/models.
    let effects = state.apply_rpc(RpcOutcome::ResourcesReloaded {
        session_id: SESSION.to_string(),
        result: Ok(ResourceReloadResult {
            added: vec!["alpha".to_string()],
            updated: vec!["beta".to_string()],
            removed: vec![],
            invalid: vec!["broken".to_string()],
            generation: 4,
            diagnostics: vec![diag(
                "parse_error",
                DiagnosticSeverity::Error,
                "/ws/skills/broken/SKILL.md",
                "invalid frontmatter",
            )],
            model_index_changed: true,
            commands_changed: true,
        }),
    });
    assert_eq!(effects, vec![Effect::RefreshCommands, Effect::LoadModels]);
    let rendered = render(&mut state);
    assert!(
        rendered.contains("resources reloaded (gen 4)"),
        "{rendered}"
    );
    assert!(rendered.contains("+1 added"), "{rendered}");
    assert!(rendered.contains("~1 updated"), "{rendered}");
    assert!(rendered.contains("!1 invalid"), "{rendered}");
    // Resource diagnostics are aggregated in state.diagnostics instead of dumped into transcript.
    assert!(
        state
            .diagnostics
            .values()
            .any(|d| d.summary.contains("invalid frontmatter"))
    );

    // Stale resource reload result from another session is dropped.
    let stale = state.apply_rpc(RpcOutcome::ResourcesReloaded {
        session_id: "other-session".to_string(),
        result: Ok(ResourceReloadResult {
            added: vec!["stale".to_string()],
            updated: vec![],
            removed: vec![],
            invalid: vec![],
            generation: 99,
            diagnostics: vec![],
            model_index_changed: false,
            commands_changed: false,
        }),
    });
    assert!(stale.is_empty());
    assert!(!render(&mut state).contains("gen 99"));

    // Unsupported methods warn instead of emitting effects.
    state.set_capabilities(ServerCapabilities::default());
    assert!(run_slash(&mut state, "/plugins").is_empty());
    assert!(run_slash(&mut state, "/refresh-plugins").is_empty());
    assert!(run_slash(&mut state, "/refresh-res").is_empty());
    let rendered = render(&mut state);
    assert!(rendered.contains("extension listing is not supported"));
    assert!(rendered.contains("extension reload is not supported"));
    assert!(rendered.contains("resource reload is not supported"));
}

#[test]
fn continue_action_and_footer_render_pause_reason_and_resumable_state() {
    let mut snap = snapshot();
    snap.status = SessionStatus::Paused;
    snap.pause_reason = Some("quota_exhausted".to_string());
    snap.resumable = true;
    let mut state = state_with(&snap);
    state.set_capabilities(test_capabilities());
    state.set_commands(vec![action_cmd(
        "resume-work",
        CommandActionKind::ContinueSession,
    )]);

    let footer = render_footer(&mut state, 160);
    assert!(footer.contains("paused: quota_exhausted"), "{footer}");
    assert!(footer.contains("resumable"), "{footer}");

    // Empty args send ContinueSession without custom note; args send recovery_note.
    assert_eq!(
        run_slash(&mut state, "/resume-work"),
        vec![Effect::ContinueSession {
            recovery_note: None,
        }]
    );
    assert_eq!(
        run_slash(&mut state, "/resume-work check disk first"),
        vec![Effect::ContinueSession {
            recovery_note: Some("check disk first".to_string()),
        }]
    );

    // Continued clears pause_reason and resumable and refreshes snapshot.
    let effects = state.apply_rpc(RpcOutcome::Continued {
        session_id: SESSION.to_string(),
        result: Ok(SessionContinueResult {
            session_id: SESSION.to_string(),
            invocation_id: "inv-2".to_string(),
            parent_invocation_id: Some("inv-1".to_string()),
        }),
    });
    assert_eq!(effects, vec![Effect::RefreshSnapshot]);
    assert!(!state.resumable);
    assert!(state.pause_reason.is_none());
    let footer_after = render_footer(&mut state, 160);
    assert!(!footer_after.contains("quota_exhausted"), "{footer_after}");
    assert!(!footer_after.contains("resumable"), "{footer_after}");

    // Running and killed sessions warn instead of emitting ContinueSession.
    state.running = true;
    assert!(run_slash(&mut state, "/resume-work").is_empty());
    assert!(render(&mut state).contains("cannot continue while a turn is running"));
    state.running = false;
    state.status = SessionStatus::Killed;
    assert!(run_slash(&mut state, "/resume-work").is_empty());
    assert!(render(&mut state).contains("cannot continue a killed session"));

    // Missing capability warns cleanly.
    state.status = SessionStatus::Idle;
    state.set_capabilities(ServerCapabilities {
        methods: vec![methods::COMMAND_LIST.to_string()],
        ..ServerCapabilities::default()
    });
    assert!(run_slash(&mut state, "/resume-work").is_empty());
    assert!(render(&mut state).contains("session continuation is not supported"));
}

#[test]
fn silent_command_output_suppresses_transcript_notice_and_refreshes_state() {
    let mut state = new_state();
    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "quiet".to_string(),
        result: Ok(CommandRunResult {
            output: "do not print this".to_string(),
            command: None,
            output_action: CommandOutputAction::Silent,
        }),
    });
    assert_eq!(
        effects,
        vec![
            Effect::RefreshSnapshot,
            Effect::RefreshCommands,
            Effect::LoadModels,
        ]
    );
    let rendered = render(&mut state);
    assert!(!rendered.contains("do not print this"), "{rendered}");
    assert!(!rendered.contains("command completed"), "{rendered}");

    // Empty output with Silent also appends nothing.
    let effects = state.apply_rpc(RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "quiet-empty".to_string(),
        result: Ok(CommandRunResult {
            output: String::new(),
            command: None,
            output_action: CommandOutputAction::Silent,
        }),
    });
    assert_eq!(
        effects,
        vec![
            Effect::RefreshSnapshot,
            Effect::RefreshCommands,
            Effect::LoadModels,
        ]
    );
    assert!(!render(&mut state).contains("command completed"));
}

#[test]
fn resource_diagnostics_surface_and_deduplicate_across_open_commands_and_reloads() {
    let mut state = new_state();
    let d1 = diag(
        "collision",
        DiagnosticSeverity::Warning,
        "/ws/skills/a/SKILL.md",
        "skill a overridden",
    );
    let d2 = diag(
        "parse_error",
        DiagnosticSeverity::Error,
        "/ws/skills/b/SKILL.md",
        "bad yaml",
    );

    // Initial open records d1 in diagnostics without spamming transcript notices.
    state.apply_rpc(RpcOutcome::Opened(Ok(OpenedSession {
        session_id: SESSION.to_string(),
        snapshot: Box::new(snapshot()),
        commands: Vec::new(),
        command_diagnostics: vec![d1.clone()],
        models: Vec::new(),
        capabilities: test_capabilities(),
        read_only: false,
    })));
    assert_eq!(render(&mut state).matches("skill a overridden").count(), 0);
    assert_eq!(state.warning_or_error_diagnostic_count(), 1);
    assert!(
        state
            .diagnostics
            .values()
            .any(|d| d.summary.contains("skill a overridden"))
    );

    // Repeated command/list with identical d1 keeps count=1 and does not set a new-diagnostic hint.
    state.apply_rpc(RpcOutcome::Commands {
        session_id: SESSION.to_string(),
        result: Ok(CommandListResult {
            commands: Vec::new(),
            diagnostics: vec![d1.clone()],
        }),
    });
    assert_eq!(state.warning_or_error_diagnostic_count(), 1);
    assert_eq!(
        state
            .diagnostics
            .values()
            .find(|d| d.summary.contains("skill a overridden"))
            .unwrap()
            .count,
        1
    );
    assert!(state.status_hint.is_none());

    // New diagnostic d2 appears alongside d1.
    state.apply_rpc(RpcOutcome::Commands {
        session_id: SESSION.to_string(),
        result: Ok(CommandListResult {
            commands: Vec::new(),
            diagnostics: vec![d1.clone(), d2.clone()],
        }),
    });
    assert_eq!(state.warning_or_error_diagnostic_count(), 2);
    assert!(
        state
            .diagnostics
            .values()
            .any(|d| d.summary.contains("bad yaml"))
    );

    // Explicit extension reload updates dedupe state and emits hint only when new/changed diagnostics appear.
    state.apply_rpc(RpcOutcome::ExtensionsReloaded {
        session_id: SESSION.to_string(),
        result: Ok(ExtensionReloadResult {
            reloaded: true,
            diagnostics: vec![d1.clone()],
        }),
    });
    assert_eq!(state.warning_or_error_diagnostic_count(), 1);
    assert!(state.status_hint.is_none());

    // Clearing d1 then seeing it again counts as a new diagnostic and surfaces a hint.
    state.apply_rpc(RpcOutcome::Commands {
        session_id: SESSION.to_string(),
        result: Ok(CommandListResult {
            commands: Vec::new(),
            diagnostics: Vec::new(),
        }),
    });
    assert_eq!(state.warning_or_error_diagnostic_count(), 0);
    state.apply_rpc(RpcOutcome::Commands {
        session_id: SESSION.to_string(),
        result: Ok(CommandListResult {
            commands: Vec::new(),
            diagnostics: vec![d1],
        }),
    });
    assert_eq!(state.warning_or_error_diagnostic_count(), 1);
}
