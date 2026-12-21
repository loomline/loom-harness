use loom_app_client::{CommandInfo, CommandKind, CommandOutputAction};
use loom_tui::slash::SlashCommand;
use loom_tui::{SlashInvocation, SlashPalette, builtin_commands, merge_commands, parse_slash};

fn names(commands: &[SlashCommand]) -> Vec<&str> {
    commands
        .iter()
        .map(|command| command.name.as_str())
        .collect()
}

#[test]
fn builtin_commands_are_unique_ordered_and_described() {
    let commands = builtin_commands();
    assert_eq!(
        names(&commands),
        [
            "model", "new", "sessions", "rename", "fork", "tree", "compact", "display", "thinking",
            "cost", "attach", "keymap", "vim", "help", "quit",
        ]
    );
    let mut sorted = names(&commands);
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), commands.len());
    for command in &commands {
        assert_eq!(command.kind, CommandKind::Builtin);
        assert!(!command.description.is_empty());
    }
}

#[test]
fn command_constructors_and_protocol_conversion() {
    let builtin = SlashCommand::builtin("help", "Show help");
    assert_eq!(builtin.kind, CommandKind::Builtin);
    let server = SlashCommand::server("deploy", "Deploy app", CommandKind::Extension);
    assert_eq!(server.kind, CommandKind::Extension);
    let info = CommandInfo {
        name: "review".to_string(),
        description: "Review changes".to_string(),
        kind: CommandKind::Skill,
        source: None,
        argument_hint: None,
        output_action: CommandOutputAction::SubmitToModel,
        hidden: false,
        overrides_local: false,
    };
    let converted = SlashCommand::from_info(&info);
    assert_eq!(converted.name, "review");
    assert_eq!(converted.description, "Review changes");
    assert_eq!(converted.output_action, CommandOutputAction::SubmitToModel);
    assert_eq!(converted.kind, CommandKind::Skill);
}

#[test]
fn merge_replaces_in_place_and_appends_new_commands() {
    let builtins = vec![
        SlashCommand::builtin("model", "Show or switch the model"),
        SlashCommand::builtin("new", "Start a new session"),
        SlashCommand::builtin("quit", "Exit the application"),
    ];
    let server = vec![
        SlashCommand::server("model", "Server model picker", CommandKind::Extension),
        SlashCommand::server("deploy", "Deploy the app", CommandKind::Extension),
        SlashCommand::server("review", "Review code", CommandKind::Skill),
    ];
    let merged = merge_commands(builtins, server);
    assert_eq!(names(&merged), ["model", "new", "quit", "deploy", "review"]);
    assert_eq!(merged[0].description, "Server model picker");
    assert_eq!(merged[0].kind, CommandKind::Extension);
    assert_eq!(merged[1].description, "Start a new session");
    assert_eq!(merged[3].kind, CommandKind::Extension);
    assert_eq!(merged[4].kind, CommandKind::Skill);

    // A later server command with an existing name replaces in place.
    let merged = merge_commands(
        vec![SlashCommand::builtin("a", "a")],
        vec![
            SlashCommand::server("b", "first", CommandKind::Template),
            SlashCommand::server("b", "second", CommandKind::Template),
        ],
    );
    assert_eq!(names(&merged), ["a", "b"]);
    assert_eq!(merged[1].description, "second");
}

#[test]
fn palette_activation_requires_bare_leading_slash() {
    let mut palette = SlashPalette::new();
    palette.set_commands(builtin_commands());
    assert!(!palette.is_active());
    assert!(palette.matches().is_empty());
    assert!(palette.selected().is_none());
    assert_eq!(palette.complete(), None);

    palette.update_from_input("/");
    assert!(palette.is_active());
    assert_eq!(palette.query(), "");
    assert_eq!(palette.matches().len(), builtin_commands().len());
    assert_eq!(palette.selected_index(), 0);
    assert_eq!(palette.selected().unwrap().name, "model");

    palette.update_from_input("/mod");
    assert!(palette.is_active());
    assert_eq!(palette.query(), "mod");

    // Leading whitespace, whitespace after the name, or no slash closes it.
    for text in [
        " /model",
        "/model ",
        "/model\tfoo",
        "/model\nfoo",
        "model",
        "",
        "hello /model",
    ] {
        palette.update_from_input(text);
        assert!(!palette.is_active(), "{text:?} should close palette");
        assert_eq!(palette.query(), "");
        assert!(palette.matches().is_empty());
        assert_eq!(palette.selected_index(), 0);
        assert!(palette.selected().is_none());
        assert_eq!(palette.complete(), None);
    }
}

#[test]
fn palette_ranks_prefix_before_substring_case_insensitively() {
    let mut palette = SlashPalette::new();
    palette.set_commands(vec![
        SlashCommand::builtin("display", "Show display"),
        SlashCommand::builtin("Play", "Play a round"),
        SlashCommand::builtin("player", "Player profile"),
        SlashCommand::builtin("splay", "Splay tree"),
        SlashCommand::builtin("other", "Unrelated"),
    ]);
    palette.update_from_input("/pl");
    assert_eq!(palette.query(), "pl");
    assert_eq!(
        names(palette.matches()),
        ["Play", "player", "display", "splay"]
    );

    // Empty query keeps registry order.
    palette.update_from_input("/");
    assert_eq!(
        names(palette.matches()),
        ["display", "Play", "player", "splay", "other"]
    );

    // No matches leaves selection at 0 with no selected command.
    palette.update_from_input("/zzz");
    assert!(palette.is_active());
    assert!(palette.matches().is_empty());
    assert_eq!(palette.selected_index(), 0);
    assert!(palette.selected().is_none());
    assert_eq!(palette.complete(), None);
}

#[test]
fn palette_selection_wraps_and_resets_on_query_change() {
    let mut palette = SlashPalette::new();
    palette.set_commands(builtin_commands());
    palette.update_from_input("/");
    let total = palette.matches().len();
    assert_eq!(palette.selected_index(), 0);

    palette.move_selection(-1);
    assert_eq!(palette.selected_index(), total - 1);
    palette.move_selection(1);
    assert_eq!(palette.selected_index(), 0);
    palette.move_selection(2);
    assert_eq!(palette.selected_index(), 2);
    assert_eq!(palette.selected().unwrap().name, "sessions");

    // The local command list no longer includes coding-agent domain commands.
    assert!(
        builtin_commands()
            .iter()
            .all(|command| !["init", "mode", "plan", "mcp", "ext"].contains(&command.name.as_str()))
    );

    // Moving selection without changing the query keeps it.
    palette.update_from_input("/");
    assert_eq!(palette.selected_index(), 2);

    // Query change resets selection to 0.
    palette.update_from_input("/s");
    assert_eq!(palette.selected_index(), 0);
    assert_eq!(palette.selected().unwrap().name, "sessions");

    // Wrap works with negative delta larger than the list.
    palette.move_selection(-10);
    let expected = (0isize - 10).rem_euclid(palette.matches().len() as isize);
    assert_eq!(palette.selected_index(), expected as usize);

    // Selection resets when matches become empty.
    palette.update_from_input("/nothing");
    palette.move_selection(5);
    assert_eq!(palette.selected_index(), 0);
}

#[test]
fn palette_complete_reset_and_set_commands() {
    let mut palette = SlashPalette::new();
    palette.set_commands(builtin_commands());
    palette.update_from_input("/mo");
    assert_eq!(palette.selected().unwrap().name, "model");
    assert_eq!(palette.complete().as_deref(), Some("/model "));

    // Replacing commands while active re-filters the open query.
    palette.set_commands(vec![SlashCommand::server(
        "modx",
        "Replacement",
        CommandKind::Extension,
    )]);
    assert!(palette.is_active());
    assert_eq!(palette.query(), "mo");
    assert_eq!(names(palette.matches()), ["modx"]);
    assert_eq!(palette.selected_index(), 0);
    assert_eq!(palette.complete().as_deref(), Some("/modx "));

    palette.reset();
    assert!(!palette.is_active());
    assert_eq!(palette.query(), "");
    assert!(palette.matches().is_empty());
    assert_eq!(palette.complete(), None);
    // reset keeps the registry.
    palette.update_from_input("/");
    assert_eq!(names(palette.matches()), ["modx"]);
    assert_eq!(palette.commands().len(), 1);
}

#[test]
fn parse_slash_variants() {
    assert_eq!(
        parse_slash("/foo"),
        Some(SlashInvocation {
            name: "foo".to_string(),
            arguments: String::new(),
        })
    );
    assert_eq!(
        parse_slash("/foo bar baz"),
        Some(SlashInvocation {
            name: "foo".to_string(),
            arguments: "bar baz".to_string(),
        })
    );
    assert_eq!(
        parse_slash("/foo   bar  "),
        Some(SlashInvocation {
            name: "foo".to_string(),
            arguments: "bar".to_string(),
        })
    );
    assert_eq!(
        parse_slash("/Model KeepCase"),
        Some(SlashInvocation {
            name: "Model".to_string(),
            arguments: "KeepCase".to_string(),
        })
    );
    assert_eq!(
        parse_slash("/foo\tbar"),
        Some(SlashInvocation {
            name: "foo".to_string(),
            arguments: "bar".to_string(),
        })
    );
    assert_eq!(
        parse_slash("/foo line1\nline2\n"),
        Some(SlashInvocation {
            name: "foo".to_string(),
            arguments: "line1\nline2".to_string(),
        })
    );
    assert_eq!(
        parse_slash("/foo\nline1\nline2"),
        Some(SlashInvocation {
            name: "foo".to_string(),
            arguments: "line1\nline2".to_string(),
        })
    );
    assert_eq!(parse_slash("/"), None);
    assert_eq!(parse_slash("/ foo"), None);
    assert_eq!(parse_slash("/\tfoo"), None);
    assert_eq!(parse_slash("/\nfoo"), None);
    assert_eq!(parse_slash("foo /bar"), None);
    assert_eq!(parse_slash(" /foo"), None);
    assert_eq!(parse_slash(""), None);
    assert_eq!(
        parse_slash("//foo bar"),
        Some(SlashInvocation {
            name: "/foo".to_string(),
            arguments: "bar".to_string()
        })
    );
}
