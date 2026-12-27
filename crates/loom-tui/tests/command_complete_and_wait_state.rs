//! Tests for authoritative UI prompt wait state footer rendering and async
//! slash-command argument completion in `loom-tui`.

#[path = "app_support/mod.rs"]
mod app_support;

use loom_app_client::{
    CommandCompleteResult, CommandInfo, CommandKind, CommandOutputAction, SessionEvent,
    SessionEventParams, TriggerItem, TriggerKind,
};
use loom_tui::command_complete::CommandCompletionState;
use loom_tui::editor::Composer;
use loom_tui::slash::SlashCommand;
use loom_tui::{AppState, Theme, view};
use ratatui::layout::Rect;

fn completable_command(name: &str) -> SlashCommand {
    SlashCommand::from_info(&CommandInfo {
        name: name.to_string(),
        description: "Deploy".to_string(),
        kind: CommandKind::Extension,
        source: Some("ext".to_string()),
        argument_hint: Some("<env>".to_string()),
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: true,
        keybinding_hint: None,
    })
}

#[test]
fn footer_reflects_waiting_for_input_from_snapshot_and_ui_prompt_events() {
    let mut snapshot = app_support::snapshot();
    snapshot.pending_ui_prompt_count = 2;
    let mut state = AppState::from_snapshot(&snapshot);
    state.set_capabilities(app_support::test_capabilities());
    assert!(state.is_waiting_for_input());

    let theme = Theme::dark();
    let area = Rect::new(0, 0, 80, 24);
    let scene = view::compose(&mut state, area, &theme);
    let footer_text: String = scene
        .footer
        .unwrap()
        .lines
        .iter()
        .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(
        footer_text.contains("waiting for input"),
        "expected waiting for input in footer, got: {footer_text:?}"
    );

    let event = SessionEventParams {
        session_id: snapshot.session_id.clone(),
        log_epoch: snapshot.log_epoch,
        seq: snapshot.seq,
        event_id: "ev-1".to_string(),
        timestamp: 0,
        execution: None,
        frame: None,
        event: SessionEvent::UiPromptStateChanged {
            active_count: 0,
            depth: 0,
            waiting_for_input: false,
        },
    };
    state.handle_session_event(&event);
    assert!(!state.is_waiting_for_input());

    let scene = view::compose(&mut state, area, &theme);
    let footer_text: String = scene
        .footer
        .unwrap()
        .lines
        .iter()
        .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(
        !footer_text.contains("waiting for input"),
        "indicator must clear once active_count reaches 0: {footer_text:?}"
    );
}

#[test]
fn waiting_for_input_suppresses_busy_spinner() {
    let mut snapshot = app_support::snapshot();
    snapshot.pending_ui_prompt_count = 1;
    let mut state = AppState::from_snapshot(&snapshot);
    state.set_capabilities(app_support::test_capabilities());
    state.activity = loom_tui::app::Activity::Working;

    let theme = Theme::dark();
    let area = Rect::new(0, 0, 80, 24);
    let scene = view::compose(&mut state, area, &theme);
    let footer_text: String = scene
        .footer
        .unwrap()
        .lines
        .iter()
        .flat_map(|line| line.spans.iter().map(|s| s.content.as_ref()))
        .collect();
    assert!(
        footer_text.contains("waiting for input"),
        "expected waiting for input: {footer_text:?}"
    );
    assert!(
        !footer_text.contains("working"),
        "waiting for input must not render alongside working spinner: {footer_text:?}"
    );
}

#[test]
fn command_completion_ignores_stale_responses_and_accepts_selection() {
    let commands = vec![completable_command("deploy")];
    let mut state = CommandCompletionState::new();

    assert_eq!(
        state.sync("/deploy s", &commands, true),
        Some(("deploy".to_string(), "s".to_string()))
    );
    assert_eq!(
        state.sync("/deploy st", &commands, true),
        Some(("deploy".to_string(), "st".to_string()))
    );
    // Stale response for earlier prefix "s" must be ignored.
    state.apply_result(
        "deploy",
        "s",
        Ok(CommandCompleteResult {
            items: vec![TriggerItem {
                id: "1".to_string(),
                label: "stale".to_string(),
                insert_text: "stale".to_string(),
                description: String::new(),
                kind: TriggerKind::Custom,
                group: None,
                color: None,
                disambiguator: None,
            }],
            truncated: false,
        }),
    );
    assert!(state.items().is_empty());

    // Current response applies cleanly and accepts into composer.
    state.apply_result(
        "deploy",
        "st",
        Ok(CommandCompleteResult {
            items: vec![TriggerItem {
                id: "2".to_string(),
                label: "staging".to_string(),
                insert_text: "staging".to_string(),
                description: "Staging cluster".to_string(),
                kind: TriggerKind::Custom,
                group: Some("deploy".to_string()),
                color: None,
                disambiguator: None,
            }],
            truncated: false,
        }),
    );
    assert_eq!(state.items().len(), 1);

    let mut composer = Composer::new();
    composer.set_text("/deploy st");
    assert!(state.accept_selected(&mut composer));
    assert_eq!(composer.expanded_text(), "/deploy staging");
    assert!(!state.is_open());
}

#[test]
fn command_completion_parses_multibyte_utf8_whitespace_without_panicking() {
    let parsed_nbsp =
        loom_tui::command_complete::parse_command_completion_context("/deploy\u{00A0}prod");
    assert_eq!(
        parsed_nbsp,
        Some(("deploy".to_string(), "prod".to_string()))
    );

    let parsed_ideographic =
        loom_tui::command_complete::parse_command_completion_context("/deploy\u{3000}prod");
    assert_eq!(
        parsed_ideographic,
        Some(("deploy".to_string(), "prod".to_string()))
    );

    let commands = vec![completable_command("deploy")];
    let mut state = CommandCompletionState::new();
    assert_eq!(
        state.sync("/deploy\u{3000}pr", &commands, true),
        Some(("deploy".to_string(), "pr".to_string()))
    );
}

#[test]
fn ctrl_c_resets_command_completion_triggers_and_file_search() {
    let mut state = app_support::new_state();
    state.set_commands(vec![CommandInfo {
        name: "deploy".to_string(),
        description: "Deploy".to_string(),
        kind: CommandKind::Extension,
        source: Some("ext".to_string()),
        argument_hint: Some("<env>".to_string()),
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: true,
        keybinding_hint: None,
    }]);
    app_support::type_text(&mut state, "/deploy st");
    assert!(state.command_completion.is_open());

    state.apply_rpc(loom_tui::RpcOutcome::CommandCompletions {
        session_id: app_support::SESSION.to_string(),
        command: "deploy".to_string(),
        prefix: "st".to_string(),
        result: Ok(CommandCompleteResult {
            items: vec![TriggerItem {
                id: "1".to_string(),
                label: "staging".to_string(),
                insert_text: "staging".to_string(),
                description: String::new(),
                kind: TriggerKind::Custom,
                group: None,
                color: None,
                disambiguator: None,
            }],
            truncated: false,
        }),
    });
    assert_eq!(state.command_completion.items().len(), 1);

    let _ = app_support::press(&mut state, app_support::ctrl('c'));
    assert!(state.composer.is_empty());
    assert!(!state.command_completion.is_open());
    assert!(state.command_completion.items().is_empty());
    assert!(!state.file_search.is_open());
    assert!(state.triggers.groups().is_empty());
}

#[test]
fn set_commands_invalidates_stale_command_completion() {
    let mut state = app_support::new_state();
    let deploy_cmd = CommandInfo {
        name: "deploy".to_string(),
        description: "Deploy".to_string(),
        kind: CommandKind::Extension,
        source: Some("ext".to_string()),
        argument_hint: Some("<env>".to_string()),
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: true,
        keybinding_hint: None,
    };
    state.set_commands(vec![deploy_cmd]);
    app_support::type_text(&mut state, "/deploy st");
    assert!(state.command_completion.is_open());
    state.apply_rpc(loom_tui::RpcOutcome::CommandCompletions {
        session_id: app_support::SESSION.to_string(),
        command: "deploy".to_string(),
        prefix: "st".to_string(),
        result: Ok(CommandCompleteResult {
            items: vec![TriggerItem {
                id: "1".to_string(),
                label: "staging".to_string(),
                insert_text: "staging".to_string(),
                description: String::new(),
                kind: TriggerKind::Custom,
                group: None,
                color: None,
                disambiguator: None,
            }],
            truncated: false,
        }),
    });
    assert_eq!(state.command_completion.items().len(), 1);

    state.set_commands(Vec::new());
    assert!(!state.command_completion.is_open());
    assert!(state.command_completion.items().is_empty());
}

#[test]
fn command_with_at_mention_activates_only_mention_palette() {
    let mut state = app_support::new_state();
    state.set_commands(vec![CommandInfo {
        name: "deploy".to_string(),
        description: "Deploy".to_string(),
        kind: CommandKind::Extension,
        source: Some("ext".to_string()),
        argument_hint: Some("<env>".to_string()),
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: true,
        keybinding_hint: None,
    }]);

    app_support::type_text(&mut state, "/deploy @foo");
    assert!(state.file_search.is_open());
    assert!(
        !state.command_completion.is_open(),
        "command completion must suspend when @ mention palette owns the active token"
    );
}
