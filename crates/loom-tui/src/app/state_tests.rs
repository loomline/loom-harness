use super::*;
use crate::vim::{VimMode, VimSettings};

fn state() -> AppState {
    let snapshot = Snapshot {
        session_id: "session-1".to_string(),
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
    };
    let mut state = AppState::from_snapshot(&snapshot).with_workspace("/work");
    state.set_vim_settings(VimSettings::enabled(true));
    state
}

#[test]
fn external_editor_success_replaces_text_and_resets_modal_state() {
    let mut state = state();
    state.composer.set_text("/mo");
    state.sync_palette();
    assert!(state.palette.is_active());
    state.vim.set_enabled(true);
    state.handle_term(crate::input::TermInput::Key(crate::input::KeyStroke::char(
        'i',
    )));
    assert_eq!(state.vim.mode(), VimMode::Insert);

    let effects = state.apply_external_editor_result(Ok("edited\ntext".to_string()));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), "edited\ntext");
    assert_eq!(state.vim.mode(), VimMode::Normal);
    assert!(state.status_hint.is_none());
    assert!(!state.palette.is_active());
    assert!(!state.file_search.is_open());
}

#[test]
fn external_editor_failure_keeps_previous_text_and_shows_hint() {
    let mut state = state();
    state.composer.set_text("keep me");
    state.handle_term(crate::input::TermInput::Key(crate::input::KeyStroke::char(
        'i',
    )));
    assert_eq!(state.vim.mode(), VimMode::Insert);

    let effects = state.apply_external_editor_result(Err(
        "external editor: editor exited with status 1".to_string(),
    ));
    assert!(effects.is_empty());
    assert_eq!(state.composer.expanded_text(), "keep me");
    assert_eq!(state.vim.mode(), VimMode::Insert);
    assert_eq!(
        state.status_hint.as_deref(),
        Some("external editor: editor exited with status 1")
    );
}

#[test]
fn external_editor_resets_stale_completion_and_mentions() {
    let mut state = state();
    state.set_capabilities(loom_app_client::ServerCapabilities {
        methods: vec![loom_app_client::methods::COMMAND_COMPLETE.to_string()],
        ..loom_app_client::ServerCapabilities::default()
    });
    state.set_commands(vec![CommandInfo {
        name: "deploy".to_string(),
        description: "Deploy".to_string(),
        kind: loom_app_client::CommandKind::Extension,
        source: Some("ext".to_string()),
        argument_hint: Some("<env>".to_string()),
        output_action: loom_app_client::CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: true,
        keybinding_hint: None,
    }]);
    state.composer.set_text("/deploy st");
    let _ = state.sync_mentions();
    assert!(state.command_completion.is_open());

    let effects = state.apply_external_editor_result(Ok("plain text".to_string()));
    assert!(effects.is_empty());
    assert!(!state.command_completion.is_open());
    assert!(state.command_completion.items().is_empty());
    assert!(!state.file_search.is_open());
    assert!(state.triggers.groups().is_empty());
}

#[test]
fn resolved_theme_preserves_fallback_color_depth_for_server_descriptors() {
    let mut state = state();
    state.set_themes(vec![ThemeDescriptor {
        name: "neon".to_string(),
        description: None,
        data: serde_json::json!({
            "base": "dark",
            "accent": "#ff00ff",
            "fg": "#112233",
        }),
    }]);
    state.set_theme_name(Some("neon".to_string()));

    let plain = state.resolved_theme(crate::theme::Theme::plain());
    assert_eq!(plain.color_depth, crate::term::ColorDepth::None);
    assert_eq!(plain.accent.fg, None);
    assert_eq!(plain.base.fg, None);

    let ansi16 = state.resolved_theme(
        crate::theme::Theme::dark().adapt_for_color_depth(crate::term::ColorDepth::Ansi16),
    );
    assert_eq!(ansi16.color_depth, crate::term::ColorDepth::Ansi16);
    assert!(!matches!(
        ansi16.accent.fg,
        Some(ratatui::style::Color::Rgb(_, _, _) | ratatui::style::Color::Indexed(_))
    ));
}

#[test]
fn cross_session_resync_clears_diagnostics_and_metrics_and_preserves_reveal_mode() {
    use crate::transcript::StreamingRevealMode;
    use loom_app_client::DiagnosticLevel;

    let mut state = state();
    state
        .transcript
        .set_reveal_mode(StreamingRevealMode::Instant);
    state.output_tokens_per_sec = Some(75.0);
    state.turn_output_tokens_baseline = 123;
    state.activity_started_at = Some(std::time::Instant::now());
    state
        .seen_diagnostics
        .push(loom_app_client::ResourceDiagnosticInfo {
            code: "c".to_string(),
            severity: loom_app_client::DiagnosticSeverity::Warning,
            kind: None,
            name: None,
            path: String::new(),
            replaced_path: None,
            message: "old".to_string(),
        });
    state.diagnostics.insert(
        "local:err".to_string(),
        crate::app::ClientDiagnostic {
            key: "local:err".to_string(),
            source: "Runtime".to_string(),
            level: DiagnosticLevel::Error,
            summary: "stale".to_string(),
            detail: None,
            remediation: None,
            count: 1,
            from_protocol: false,
        },
    );

    let other_snap = Snapshot {
        session_id: "sess-other".to_string(),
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
    };
    let _ = state.apply_resync(&other_snap);
    assert!(state.diagnostics.is_empty());
    assert!(state.seen_diagnostics.is_empty());
    assert_eq!(state.output_tokens_per_sec, None);
    assert_eq!(state.turn_output_tokens_baseline, 0);
    assert_eq!(state.activity_started_at, None);
    assert_eq!(state.transcript.reveal_mode(), StreamingRevealMode::Instant);
}
