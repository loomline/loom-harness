use std::path::PathBuf;

use crate::app_support::*;
use crossterm::event::KeyCode;
use loom_app_client::{CommandAction, CommandActionKind};
use loom_app_client::{CommandKind, PromptContent, StreamingBehavior};
use loom_tui::{AttachmentChip, Effect, KeymapSettings, Modal, PickerMode, builtin_commands};
use serde_json::json;

#[test]
fn model_with_argument_sets_model() {
    let mut state = new_state();
    let effects = run_slash(&mut state, "/model claude-opus");
    assert_eq!(
        effects,
        vec![Effect::SetModel {
            model: "claude-opus".to_string(),
            provider: None,
        }]
    );
    assert!(state.composer.is_empty());
    assert!(!state.palette.is_active());
    assert!(state.modals.is_empty());
}

#[test]
fn model_without_argument_opens_picker_and_loads_when_empty() {
    let mut state = new_state();
    let effects = run_slash(&mut state, "/model");
    assert_eq!(effects, vec![Effect::LoadModels]);
    match state.modals.top() {
        Some(Modal::ModelPicker {
            models,
            selected,
            filter,
            current,
            current_provider,
        }) => {
            assert!(models.is_empty());
            assert_eq!(*selected, 0);
            assert!(filter.is_empty());
            assert_eq!(current.as_deref(), Some("claude-sonnet"));
            assert_eq!(*current_provider, None);
        }
        other => panic!("expected model picker, got {other:?}"),
    }

    let mut state = new_state();
    state.set_models(models());
    let effects = run_slash(&mut state, "/model");
    assert_eq!(effects, vec![Effect::LoadModels]);
    match state.modals.top() {
        Some(Modal::ModelPicker {
            models,
            selected,
            current,
            ..
        }) => {
            assert_eq!(models.len(), 3);
            assert_eq!(*selected, 0);
            assert_eq!(current.as_deref(), Some("claude-sonnet"));
        }
        other => panic!("expected model picker, got {other:?}"),
    }
}

#[test]
fn model_picker_selects_current_model_with_unknown_fallback() {
    let mut state = new_state();
    state.set_models(models());
    state.info.model = Some("gpt-4o".to_string());
    run_slash(&mut state, "/model");
    match state.modals.top() {
        Some(Modal::ModelPicker { selected, .. }) => assert_eq!(*selected, 2),
        other => panic!("expected model picker, got {other:?}"),
    }

    let mut state = new_state();
    state.set_models(models());
    state.info.model = Some("missing".to_string());
    run_slash(&mut state, "/model");
    match state.modals.top() {
        Some(Modal::ModelPicker { selected, .. }) => assert_eq!(*selected, 0),
        other => panic!("expected model picker, got {other:?}"),
    }
}

#[test]
fn thinking_with_and_without_argument() {
    let mut state = new_state();
    assert_eq!(
        run_slash(&mut state, "/thinking high"),
        vec![Effect::SetThinking("high".to_string())]
    );

    let mut state = new_state();
    let effects = run_slash(&mut state, "/thinking");
    assert!(effects.is_empty());
    match state.modals.top() {
        Some(Modal::ThinkingPicker {
            current,
            selected,
            options,
        }) => {
            assert_eq!(current.as_deref(), Some("off"));
            assert_eq!(*selected, 0);
            assert_eq!(
                options,
                &["off", "low", "medium", "high"]
                    .into_iter()
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            );
        }
        other => panic!("expected thinking picker, got {other:?}"),
    }

    let mut state = new_state();
    state.set_commands(vec![action_command(
        "thinking",
        "Show or set the thinking level",
        CommandAction::with_options(
            CommandActionKind::PickThinking,
            ["off", "low", "medium", "high"],
        ),
        Some("[level]"),
    )]);
    state.info.thinking_level = Some("high".to_string());
    run_slash(&mut state, "/thinking");
    match state.modals.top() {
        Some(Modal::ThinkingPicker {
            selected, options, ..
        }) => {
            assert_eq!(*selected, 3);
            assert_eq!(options[*selected], "high");
        }
        other => panic!("expected thinking picker, got {other:?}"),
    }
}

#[test]
fn local_commands_exclude_coding_domain_commands() {
    let names: Vec<_> = builtin_commands()
        .into_iter()
        .map(|command| command.name)
        .collect();
    for domain in ["init", "mode", "plan", "mcp", "ext"] {
        assert!(!names.iter().any(|name| name == domain), "{domain}");
    }
}

#[test]
fn coding_domain_commands_require_server_listing() {
    for line in [
        "/init",
        "/mode bypass",
        "/mode",
        "/plan",
        "/plan on",
        "/mcp list",
        "/mcp",
        "/ext",
        "/ext list",
        "/ext reload",
    ] {
        let mut state = new_state();
        state.set_capabilities(loom_app_client::ServerCapabilities::default());
        assert!(run_slash(&mut state, line).is_empty(), "{line}");
        let text = render(&mut state);
        assert!(text.contains("unknown command:"), "{line}: {text}");
        assert!(state.modals.is_empty(), "{line}");
    }
}

#[test]
fn server_commands_are_executed_through_command_run() {
    let mut state = new_state();
    state.set_commands(vec![
        command("init", "Create AGENTS.md", CommandKind::Template),
        command("mode", "Show or set mode", CommandKind::Extension),
        command("plan", "Show or toggle plan", CommandKind::Extension),
        command("mcp", "Manage MCP", CommandKind::Extension),
        command("ext", "Manage extensions", CommandKind::Extension),
    ]);
    assert_eq!(
        run_slash(&mut state, "/init"),
        vec![Effect::RunCommand {
            name: "init".to_string(),
            arguments: String::new(),
        }]
    );
    assert_eq!(
        run_slash(&mut state, "/mode bypass"),
        vec![Effect::RunCommand {
            name: "mode".to_string(),
            arguments: "bypass".to_string(),
        }]
    );
    assert_eq!(
        run_slash(&mut state, "/plan on"),
        vec![Effect::RunCommand {
            name: "plan".to_string(),
            arguments: "on".to_string(),
        }]
    );
    assert_eq!(
        run_slash(&mut state, "/mcp list"),
        vec![Effect::RunCommand {
            name: "mcp".to_string(),
            arguments: "list".to_string(),
        }]
    );
    assert_eq!(
        run_slash(&mut state, "/ext"),
        vec![Effect::RunCommand {
            name: "ext".to_string(),
            arguments: String::new(),
        }]
    );
    assert_eq!(
        run_slash(&mut state, "/EXT reload"),
        vec![Effect::RunCommand {
            name: "ext".to_string(),
            arguments: "reload".to_string(),
        }]
    );
    assert!(state.modals.is_empty());
}

#[test]
fn display_switches_and_validates_mode() {
    use loom_tui::TerminalMode;
    let mut state = new_state();
    assert_eq!(
        run_slash(&mut state, "/display"),
        vec![Effect::SetTerminalMode(TerminalMode::Inline)]
    );
    state.terminal_mode = TerminalMode::Inline;
    assert_eq!(
        run_slash(&mut state, "/display"),
        vec![Effect::SetTerminalMode(TerminalMode::Fullscreen)]
    );
    assert_eq!(
        run_slash(&mut state, "/display inline"),
        vec![Effect::SetTerminalMode(TerminalMode::Inline)]
    );
    assert_eq!(
        run_slash(&mut state, "/DISPLAY fullscreen"),
        vec![Effect::SetTerminalMode(TerminalMode::Fullscreen)]
    );
    assert!(run_slash(&mut state, "/display bogus").is_empty());
    assert!(
        render(&mut state)
            .contains("usage: /display [fullscreen|inline|reflow [off|nonmux|always]]"),
        "{}",
        render(&mut state)
    );
}

#[test]
fn sessions_opens_picker_and_loads() {
    let mut state = new_state();
    let effects = run_slash(&mut state, "/sessions");
    let expected_load_id = match effects.as_slice() {
        [Effect::LoadSessions { request_id }] => *request_id,
        other => panic!("expected LoadSessions, got {other:?}"),
    };
    assert!(expected_load_id > 0);
    match state.modals.top() {
        Some(Modal::SessionPicker {
            entries,
            loading,
            load_id,
            filter,
            selected,
            mode,
            current_session,
        }) => {
            assert!(entries.is_empty());
            assert!(*loading);
            assert_eq!(*load_id, expected_load_id);
            assert!(filter.is_empty());
            assert_eq!(*selected, 0);
            assert!(matches!(mode, PickerMode::Browse));
            assert_eq!(current_session.as_deref(), Some(SESSION));
        }
        other => panic!("expected session picker, got {other:?}"),
    }
}

#[test]
fn new_emits_open_session_new() {
    let mut state = new_state();
    assert_eq!(
        run_slash(&mut state, "/new"),
        vec![Effect::OpenSession {
            target: loom_tui::SessionTarget::New { model: None }
        }]
    );
}

#[test]
fn rename_requires_and_uses_argument() {
    let mut state = new_state();
    assert_eq!(
        run_slash(&mut state, "/rename My Session"),
        vec![Effect::Rename {
            session_id: SESSION.to_string(),
            name: "My Session".to_string(),
        }]
    );

    let mut state = new_state();
    assert!(run_slash(&mut state, "/rename").is_empty());
    assert!(render(&mut state).contains("usage: /rename <name>"));

    let mut state = new_state();
    assert!(run_slash(&mut state, "/rename   ").is_empty());
    assert!(render(&mut state).contains("usage: /rename <name>"));
}

#[test]
fn fork_with_argument_and_picker() {
    let mut state = new_state();
    assert_eq!(
        run_slash(&mut state, "/fork entry-3"),
        vec![Effect::Fork(Some("entry-3".to_string()))]
    );

    let mut state = state_with(&snapshot_with(vec![
        entry("u1", user_message("first prompt")),
        entry("a1", assistant_message("answer")),
        entry("u2", user_message("second prompt")),
    ]));
    assert!(run_slash(&mut state, "/fork").is_empty());
    match state.modals.top() {
        Some(Modal::ForkPicker { choices, selected }) => {
            assert_eq!(*selected, 0);
            assert_eq!(choices.len(), 3);
            assert_eq!(choices[0].entry_id.as_deref(), Some("u1"));
            assert_eq!(choices[0].label, "first prompt");
            assert_eq!(choices[1].entry_id.as_deref(), Some("u2"));
            assert_eq!(choices[1].label, "second prompt");
            assert_eq!(choices[2].entry_id, None);
            assert_eq!(choices[2].label, "current leaf");
        }
        other => panic!("expected fork picker, got {other:?}"),
    }
}

#[test]
fn compact_and_quit() {
    let mut state = new_state();
    assert_eq!(
        run_slash(&mut state, "/compact"),
        vec![Effect::Compact { instructions: None }]
    );

    let mut state = new_state();
    assert_eq!(run_slash(&mut state, "/quit"), vec![Effect::Quit]);
    assert!(state.quit);
}

#[test]
fn cost_shows_usage_report() {
    let mut state = new_state();
    assert!(run_slash(&mut state, "/cost").is_empty());
    match state.modals.top() {
        Some(Modal::Info {
            title,
            body,
            scroll,
        }) => {
            assert_eq!(title, "Usage");
            assert_eq!(*scroll, 0);
            assert!(body.contains("session: session-1"), "{body}");
            assert!(body.contains("name: demo"), "{body}");
            assert!(body.contains("model: claude-sonnet"), "{body}");
            assert!(body.contains("input tokens: 120"), "{body}");
            assert!(body.contains("output tokens: 30"), "{body}");
            assert!(body.contains("cache read tokens: 40"), "{body}");
            assert!(body.contains("cache write tokens: 5"), "{body}");
            assert!(body.contains("cost: $0.012300"), "{body}");
            assert!(body.contains("context: 100 / 1000 tokens"), "{body}");
        }
        other => panic!("expected cost modal, got {other:?}"),
    }
}

#[test]
fn cost_without_usage_or_context() {
    let mut snap = snapshot();
    snap.usage = None;
    snap.info.model = None;
    snap.info.name = None;
    snap.info.context = None;
    let mut state = state_with(&snap);
    run_slash(&mut state, "/cost");
    match state.modals.top() {
        Some(Modal::Info { body, .. }) => {
            assert!(!body.contains("model:"), "{body}");
            assert!(body.contains("usage: no usage recorded"), "{body}");
            assert!(!body.contains("name:"), "{body}");
            assert!(!body.contains("context:"), "{body}");
        }
        other => panic!("expected cost modal, got {other:?}"),
    }
}

#[test]
fn cost_with_unpriced_usage() {
    let mut snap = snapshot();
    snap.usage.as_mut().unwrap().cost_usd = None;
    let mut state = state_with(&snap);
    run_slash(&mut state, "/cost");
    match state.modals.top() {
        Some(Modal::Info { body, .. }) => assert!(body.contains("cost: unpriced"), "{body}"),
        other => panic!("expected cost modal, got {other:?}"),
    }
}

#[test]
fn attach_parses_path_and_rejects_missing_argument() {
    let mut state = new_state();
    assert_eq!(
        run_slash(&mut state, "/attach notes/todo.txt"),
        vec![Effect::AttachFile {
            path: PathBuf::from("notes/todo.txt"),
        }]
    );
    let mut state = new_state();
    assert!(run_slash(&mut state, "/attach").is_empty());
    assert!(render(&mut state).contains("usage: /attach <path>"));
}

#[test]
fn help_lists_commands_including_server_commands() {
    let mut state = new_state();
    let mut commands = domain_commands();
    commands.push(command("deploy", "Deploy the app", CommandKind::Extension));
    state.set_commands(commands);
    assert!(run_slash(&mut state, "/help").is_empty());
    match state.modals.top() {
        Some(Modal::Info { title, body, .. }) => {
            assert_eq!(title, "Help");
            assert!(body.contains("/model"), "{body}");
            assert!(body.contains("/display"), "{body}");
            assert!(body.contains("/keymap"), "{body}");
            assert!(body.contains("/deploy"), "{body}");
            assert!(body.contains("Deploy the app"), "{body}");
        }
        other => panic!("expected help modal, got {other:?}"),
    }
}

#[test]
fn help_reflects_rebound_and_disabled_keybindings() {
    let mut state = new_state();
    let settings: KeymapSettings = serde_json::from_value(serde_json::json!({
        "global": {
            "toggle_tools": "ctrl+k",
            "toggle_thinking": [],
            "close_tab": "f6",
            "next_tab": "alt+n",
            "help": "f2",
        }
    }))
    .expect("settings");
    state.set_keymap(settings.resolve().expect("resolves"));
    assert!(run_slash(&mut state, "/help").is_empty());
    match state.modals.top() {
        Some(Modal::Info { title, body, .. }) => {
            assert_eq!(title, "Help");
            assert!(
                body.lines()
                    .any(|line| line.contains("Ctrl+K") && line.contains("tool output")),
                "{body}"
            );
            assert!(
                !body
                    .lines()
                    .any(|line| line.contains("Ctrl+O") && line.contains("tool output")),
                "{body}"
            );
            assert!(
                !body
                    .lines()
                    .any(|line| line.contains("Kill to end of line")),
                "shadowed Ctrl+K must not advertise editor kill: {body}"
            );
            assert!(
                !body.lines().any(|line| line.contains("thinking blocks")),
                "disabled action should be omitted from Help: {body}"
            );
            assert!(
                body.lines()
                    .any(|line| line.contains("F6") && line.contains("Close the active tab")),
                "{body}"
            );
            assert!(
                !body
                    .lines()
                    .any(|line| line.contains("Ctrl+W") && line.contains("Close the active tab")),
                "{body}"
            );
            assert!(
                body.lines()
                    .any(|line| line.contains("Alt+N") && line.contains("Next tab")),
                "{body}"
            );
            assert!(
                body.lines()
                    .any(|line| line.contains("F2") && line.contains("Show help")),
                "{body}"
            );
            assert!(
                body.lines()
                    .any(|line| line.contains("Ctrl+W") && line.contains("Kill previous word")),
                "{body}"
            );
        }
        other => panic!("expected help modal, got {other:?}"),
    }
}

#[test]
fn unknown_command_forwards_when_command_run_supported_and_reports_error_otherwise() {
    // When server advertises `command/run`, unmatched slash commands forward
    // preserving original case so the server resolves them authoritatively.
    let mut supported = new_state();
    assert_eq!(
        run_slash(&mut supported, "/DoesNotExist arg1"),
        vec![Effect::RunCommand {
            name: "DoesNotExist".to_string(),
            arguments: "arg1".to_string(),
        }]
    );
    assert!(supported.composer.is_empty());

    // When `command/run` is not advertised, report local unknown-command error.
    let mut unsupported = new_state();
    unsupported.set_capabilities(loom_app_client::ServerCapabilities::default());
    assert!(run_slash(&mut unsupported, "/DoesNotExist").is_empty());
    assert!(
        render(&mut unsupported).contains("unknown command: /DoesNotExist"),
        "{}",
        render(&mut unsupported)
    );
    assert!(unsupported.composer.is_empty());
}

#[test]
fn server_commands_are_dispatched_case_insensitively_and_override_local_names() {
    let mut state = new_state();
    let mut hidden_command = command("deploy", "Deploy the app", CommandKind::Extension);
    hidden_command.hidden = true;
    let mut server_override = command("display", "Server display control", CommandKind::Extension);
    server_override.overrides_local = true;
    state.set_commands(vec![
        command("deploy", "Deploy the app", CommandKind::Extension),
        server_override,
        hidden_command,
    ]);
    assert_eq!(
        run_slash(&mut state, "/DEPLOY prod"),
        vec![Effect::RunCommand {
            name: "deploy".to_string(),
            arguments: "prod".to_string(),
        }]
    );
    // Server overrides merge in place, and hidden descriptors stay out of the
    // visible registry.
    assert_eq!(
        state
            .commands
            .iter()
            .find(|c| c.name == "display")
            .map(|c| c.description.as_str()),
        Some("Server display control")
    );
    assert!(!state.commands.iter().any(|c| c.name == "deploy"));
    // A server descriptor with overrides_local=false does not replace a local
    // command; clearing the server list returns to local-only UI controls.
    state.set_commands(Vec::new());
    state.set_capabilities(loom_app_client::ServerCapabilities::default());
    assert_eq!(state.commands.len(), builtin_commands().len());
    assert!(run_slash(&mut state, "/model gpt-4o").is_empty());
    assert!(render(&mut state).contains("unknown command: /model"));
}

#[test]
fn server_alias_dispatch_protects_local_commands_and_resolves_canonical_name() {
    let mut state = new_state();
    let mut help_cmd = command("ns:help", "Server help", CommandKind::Skill);
    help_cmd.aliases = vec!["help".to_string()];
    let mut review_cmd = command("ns:review", "Review code", CommandKind::Skill);
    review_cmd.aliases = vec!["review".to_string()];
    state.set_commands(vec![help_cmd, review_cmd]);

    // `/help` stays local and opens the Help modal; `/ns:help` runs on server.
    assert!(run_slash(&mut state, "/help").is_empty());
    assert!(matches!(
        state.modals.top(),
        Some(Modal::Info { title, .. }) if title == "Help"
    ));
    press(&mut state, key(KeyCode::Esc));

    assert_eq!(
        run_slash(&mut state, "/ns:help topic"),
        vec![Effect::RunCommand {
            name: "ns:help".to_string(),
            arguments: "topic".to_string(),
        }]
    );

    // Non-colliding alias resolves to canonical server name.
    assert_eq!(
        run_slash(&mut state, "/REVIEW src/lib.rs"),
        vec![Effect::RunCommand {
            name: "ns:review".to_string(),
            arguments: "src/lib.rs".to_string(),
        }]
    );
}

#[test]
fn hidden_server_command_without_overrides_local_does_not_hijack_local_quit() {
    let mut state = new_state();
    let mut hidden_quit = command("quit", "Hidden server quit", CommandKind::Extension);
    hidden_quit.hidden = true;
    hidden_quit.overrides_local = false;
    state.set_commands(vec![hidden_quit]);

    assert!(
        state.commands.iter().any(|c| c.name == "quit" && c.local),
        "local quit must remain visible when server descriptor has overrides_local=false"
    );
    assert_eq!(run_slash(&mut state, "/quit"), vec![Effect::Quit]);
    assert!(state.quit);
}

#[test]
fn slash_commands_are_not_added_to_history() {
    let mut state = new_state();
    run_slash(&mut state, "/compact");
    run_slash(&mut state, "/display inline");
    assert!(state.composer.history().is_empty());
    assert!(state.attachments.is_empty());
}

#[test]
fn attachments_are_sent_as_blocks_and_cleared() {
    let mut state = new_state();
    state.attachments.push(AttachmentChip {
        attachment: attachment_ref(),
        name: "note.txt".to_string(),
    });
    type_text(&mut state, "check this");
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[
            PromptContent::Text { text: "check this".to_string() },
            PromptContent::Attachment { attachment: attachment_ref() },
        ]
    ));
    assert!(state.attachments.is_empty());
    assert!(state.composer.is_empty());
}

#[test]
fn attachment_only_prompt_omits_text_block_and_history() {
    let mut state = new_state();
    state.attachments.push(AttachmentChip {
        attachment: attachment_ref(),
        name: "note.txt".to_string(),
    });
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Attachment { attachment: attachment_ref() }]
    ));
    assert!(state.composer.history().is_empty());
    assert!(state.attachments.is_empty());
}

#[test]
fn slash_text_with_attachments_is_sent_as_prompt() {
    let mut state = new_state();
    state.attachments.push(AttachmentChip {
        attachment: attachment_ref(),
        name: "note.txt".to_string(),
    });
    let effects = run_slash(&mut state, "/compact");
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[
            PromptContent::Text { text: "/compact".to_string() },
            PromptContent::Attachment { attachment: attachment_ref() },
        ]
    ));
    assert!(state.modals.is_empty());
}

#[test]
fn slash_command_name_is_case_insensitive() {
    let mut state = new_state();
    assert_eq!(
        run_slash(&mut state, "/COMPACT"),
        vec![Effect::Compact { instructions: None }]
    );
    let mut state = new_state();
    assert_eq!(
        run_slash(&mut state, "/Thinking low"),
        vec![Effect::SetThinking("low".to_string())]
    );
}

#[test]
fn blank_slash_text_is_sent_as_prompt_only_when_composer_has_text() {
    let mut state = new_state();
    // A lone slash is not a slash invocation and is submitted as plain text.
    type_text(&mut state, "/");
    press(&mut state, key(KeyCode::Esc));
    let effects = press(&mut state, key(KeyCode::Enter));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "/".to_string() }]
    ));
}

#[test]
fn keymap_command_shows_effective_bindings_and_tombstones() {
    let mut state = new_state();
    let settings: KeymapSettings = serde_json::from_value(serde_json::json!({
        "global": {"help": "f2", "toggle_tools": "ctrl+k"},
        "composer": {"history_prev": []},
    }))
    .expect("settings");
    state.set_keymap(settings.resolve().expect("resolves"));
    assert!(run_slash(&mut state, "/keymap").is_empty());
    match state.modals.top() {
        Some(Modal::Info { title, body, .. }) => {
            assert_eq!(title, "Keymap");
            assert!(body.contains("[global]"), "{body}");
            assert!(body.contains("help: F2"), "{body}");
            assert!(body.contains("toggle_tools: Ctrl+K"), "{body}");
            assert!(body.contains("clear_or_quit: Ctrl+C"), "{body}");
            assert!(body.contains("[composer]"), "{body}");
            assert!(
                body.contains("history_prev: (disabled) [unbound Up]"),
                "{body}"
            );
            assert!(body.contains("[modal]"), "{body}");
            assert!(body.contains("modal_cancel: Ctrl+C, Esc"), "{body}");
        }
        other => panic!("expected keymap modal, got {other:?}"),
    }
    // Esc stays reserved and closes the info modal.
    assert!(press(&mut state, key(KeyCode::Esc)).is_empty());
    assert!(state.modals.is_empty());
}

#[test]
fn keymap_command_reflects_remapped_submit_behavior() {
    let mut state = new_state();
    let settings: KeymapSettings = serde_json::from_value(serde_json::json!({
        "composer": {"submit": "ctrl+s"},
    }))
    .expect("settings");
    state.set_keymap(settings.resolve().expect("resolves"));
    type_text(&mut state, "hello");
    assert!(press(&mut state, key(KeyCode::Enter)).is_empty());
    assert_eq!(state.composer.expanded_text(), "hello");
    let effects = press(&mut state, ctrl('s'));
    assert!(matches!(
        effects.as_slice(),
        [Effect::Prompt {
            content,
            behavior: StreamingBehavior::FollowUp,
            ..
        }] if content == &[PromptContent::Text { text: "hello".to_string() }]
    ));
}

#[test]
fn composer_is_cleared_after_each_command() {
    let mut state = new_state();
    assert_eq!(run_slash(&mut state, "/model"), vec![Effect::LoadModels]);
    assert!(state.composer.is_empty());
    assert!(!state.palette.is_active());
    assert_eq!(state.modals.len(), 1);
    press(&mut state, key(KeyCode::Esc));
    assert_eq!(
        run_slash(&mut state, "/compact"),
        vec![Effect::Compact { instructions: None }]
    );
    assert!(state.composer.is_empty());
    assert!(!state.palette.is_active());
}

#[test]
fn submit_to_model_command_output_scrolls_transcript_to_bottom() {
    let mut messages = Vec::new();
    for i in 0..40 {
        messages.push(entry(
            &format!("u{i}"),
            assistant_message(&format!("assistant message {i}")),
        ));
    }
    let mut state = state_with(&snapshot_with(messages));
    let _ = render(&mut state);
    press(&mut state, key(KeyCode::PageUp));
    assert!(!state.transcript.is_following());
    state
        .transcript
        .push_notice("unseen", loom_tui::NoticeLevel::Dim);
    assert!(state.transcript.has_unseen_output());

    let effects = state.apply_rpc(loom_tui::RpcOutcome::CommandRun {
        session_id: SESSION.to_string(),
        name: "expand".to_string(),
        result: Ok(loom_app_client::CommandRunResult {
            command: None,
            output: "expanded prompt".to_string(),
            output_action: loom_app_client::CommandOutputAction::SubmitToModel,
        }),
    });
    assert!(matches!(
        effects.as_slice(),
        [
            Effect::Prompt {
                record_history: false,
                ..
            },
            Effect::RefreshSnapshot,
            Effect::RefreshCommands,
            Effect::LoadModels,
        ]
    ));
    assert!(state.transcript.is_following());
    assert!(!state.transcript.has_unseen_output());
}

#[test]
fn thinking_picker_options_fall_back_to_session_metadata() {
    let mut state = new_state();
    state.set_commands(vec![action_command(
        "thinking",
        "Show or set the thinking level",
        CommandAction::new(CommandActionKind::PickThinking),
        None,
    )]);
    state
        .info
        .metadata
        .insert("thinking_levels".to_string(), json!(["off", "max"]));
    assert!(run_slash(&mut state, "/thinking").is_empty());
    match state.modals.top() {
        Some(Modal::ThinkingPicker {
            options, selected, ..
        }) => {
            assert_eq!(options, &vec!["off".to_string(), "max".to_string()]);
            assert_eq!(*selected, 0);
        }
        other => panic!("expected thinking picker, got {other:?}"),
    }
}

#[test]
fn model_picker_refreshes_non_empty_cache_and_updates_open_picker() {
    let mut state = new_state();
    state.set_models(models());
    let effects = run_slash(&mut state, "/model");
    assert_eq!(effects, vec![Effect::LoadModels]);
    assert!(matches!(
        state.modals.top(),
        Some(Modal::ModelPicker { .. })
    ));

    type_text(&mut state, "claude");
    press(&mut state, key(KeyCode::Down));
    let refreshed = vec![
        model("claude-haiku", "anthropic"),
        model("claude-sonnet", "anthropic"),
        model("claude-opus", "anthropic"),
    ];
    let effects = state.apply_rpc(loom_tui::RpcOutcome::Models {
        session_id: state.session_id.clone(),
        result: Ok(loom_app_client::ModelListResult {
            models: refreshed.clone(),
        }),
    });
    assert!(effects.is_empty());
    assert_eq!(state.models, refreshed);
    match state.modals.top() {
        Some(Modal::ModelPicker {
            models,
            selected,
            filter,
            ..
        }) => {
            assert_eq!(models, &refreshed);
            assert_eq!(filter.expanded_text(), "claude");
            assert_eq!(*selected, 2);
        }
        other => panic!("expected model picker, got {other:?}"),
    }
}

#[test]
fn diagnostics_and_warnings_resist_hidden_non_overriding_server_commands() {
    let mut state = new_state();
    let mut hidden_diag = command("diagnostics", "Hidden diag", CommandKind::Extension);
    hidden_diag.hidden = true;
    hidden_diag.overrides_local = false;
    let mut hidden_warn = command("warnings", "Hidden warn", CommandKind::Extension);
    hidden_warn.hidden = true;
    hidden_warn.overrides_local = false;
    state.set_commands(vec![hidden_diag, hidden_warn]);

    let effects = run_slash(&mut state, "/warnings");
    assert!(effects.is_empty(), "must not dispatch Effect::RunCommand");
    assert!(matches!(state.modals.top(), Some(Modal::Diagnostics(_))));
    state.modals.clear();

    let effects = run_slash(&mut state, "/diagnostics");
    assert!(effects.is_empty(), "must not dispatch Effect::RunCommand");
    assert!(matches!(state.modals.top(), Some(Modal::Diagnostics(_))));
}

#[test]
fn tasks_without_overrides_local_opens_local_modal_while_running() {
    let mut state = new_state();
    let mut caps = test_capabilities();
    caps.tasks = true;
    state.set_capabilities(caps);
    let mut server_tasks = command(
        "tasks",
        "List or stop background tasks",
        CommandKind::Extension,
    );
    server_tasks.overrides_local = false;
    state.set_commands(vec![server_tasks]);
    state.running = true;

    let effects = run_slash(&mut state, "/tasks");
    assert!(
        !effects
            .iter()
            .any(|e| matches!(e, Effect::RunCommand { .. })),
        "non-overriding server /tasks must open local modal instead of calling command/run: {effects:?}"
    );
    assert!(matches!(state.modals.top(), Some(Modal::Subsessions(_))));
}
