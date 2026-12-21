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
        ["display", "keymap", "vim", "help", "quit"]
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
        action: None,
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
fn merge_adds_replaces_overrides_and_hides_as_declared() {
    let builtins = vec![
        SlashCommand::builtin("display", "Show display mode"),
        SlashCommand::builtin("quit", "Exit the application"),
    ];
    let mut overriding =
        SlashCommand::server("display", "Server display control", CommandKind::Extension);
    overriding.overrides_local = true;
    let mut hidden = SlashCommand::server("quit", "", CommandKind::Extension);
    hidden.hidden = true;
    let server = vec![
        SlashCommand::server("model", "Server model picker", CommandKind::Extension),
        overriding,
        SlashCommand::server("review", "Review code", CommandKind::Skill),
        SlashCommand::server("deploy", "Deploy the app", CommandKind::Extension),
        hidden,
    ];
    let merged = merge_commands(builtins, server);
    assert_eq!(names(&merged), ["display", "model", "review", "deploy"]);
    assert_eq!(merged[0].description, "Server display control");
    assert_eq!(merged[0].kind, CommandKind::Extension);
    assert_eq!(merged[2].kind, CommandKind::Skill);

    // A same-name server descriptor without overrides_local keeps the local
    // entry; hidden descriptors hide the local entry and never appear.
    let kept = merge_commands(
        vec![SlashCommand::builtin("display", "local")],
        vec![SlashCommand::server(
            "display",
            "server",
            CommandKind::Extension,
        )],
    );
    assert_eq!(names(&kept), ["display"]);
    assert_eq!(kept[0].description, "local");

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
    assert_eq!(palette.selected().unwrap().name, "display");

    palette.update_from_input("/disp");
    assert!(palette.is_active());
    assert_eq!(palette.query(), "disp");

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
    assert_eq!(palette.selected().unwrap().name, "vim");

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
    palette.update_from_input("/h");
    assert_eq!(palette.selected_index(), 0);
    assert_eq!(palette.selected().unwrap().name, "help");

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
    palette.update_from_input("/di");
    assert_eq!(palette.selected().unwrap().name, "display");
    assert_eq!(palette.complete().as_deref(), Some("/display "));

    // Replacing commands while active re-filters the open query.
    palette.set_commands(vec![SlashCommand::server(
        "dispx",
        "Replacement",
        CommandKind::Extension,
    )]);
    assert!(palette.is_active());
    assert_eq!(palette.query(), "di");
    assert_eq!(names(palette.matches()), ["dispx"]);
    assert_eq!(palette.selected_index(), 0);
    assert_eq!(palette.complete().as_deref(), Some("/dispx "));

    palette.reset();
    assert!(!palette.is_active());
    assert_eq!(palette.query(), "");
    assert!(palette.matches().is_empty());
    assert_eq!(palette.complete(), None);
    // reset keeps the registry.
    palette.update_from_input("/");
    assert_eq!(names(palette.matches()), ["dispx"]);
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
