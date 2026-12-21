//! Coding-agent built-in command metadata exposed through the host command
//! registry and the app-server `command/*` methods.
//!
//! Terminal frontends are domain-agnostic and render whatever commands the
//! server lists; the host session executes them.

use loom_protocol::results::{CommandInfo, CommandKind, CommandOutputAction};

use crate::builtin_policy::BuiltinDisableSet;

/// Prompt used by `/init` to seed or refresh a workspace `AGENTS.md`.
pub const INIT_PROMPT: &str = "Inspect this workspace with the available tools and create or update \
AGENTS.md at the workspace root. Describe the build, test, and lint commands, the architecture and \
layout, coding conventions, and known gotchas. Keep it concise and only document what you verified \
from the repository.";

pub(crate) const INIT_DESCRIPTION: &str = "Ask the model to create or update AGENTS.md";
pub(crate) const MODE_DESCRIPTION: &str = "Show or set the permission mode";
pub(crate) const PLAN_DESCRIPTION: &str = "Show the plan or toggle plan mode";
pub(crate) const EXT_DESCRIPTION: &str = "Manage extension packages";

struct CodingCommand {
    name: &'static str,
    description: &'static str,
    kind: CommandKind,
    hint: Option<&'static str>,
    output_action: CommandOutputAction,
}

const CODING_COMMANDS: &[CodingCommand] = &[
    CodingCommand {
        name: "init",
        description: INIT_DESCRIPTION,
        kind: CommandKind::Template,
        hint: None,
        output_action: CommandOutputAction::SubmitToModel,
    },
    CodingCommand {
        name: "mode",
        description: MODE_DESCRIPTION,
        kind: CommandKind::Extension,
        hint: Some("[name]"),
        output_action: CommandOutputAction::Display,
    },
    CodingCommand {
        name: "plan",
        description: PLAN_DESCRIPTION,
        kind: CommandKind::Extension,
        hint: Some("[on|off]"),
        output_action: CommandOutputAction::Display,
    },
    CodingCommand {
        name: "ext",
        description: EXT_DESCRIPTION,
        kind: CommandKind::Extension,
        hint: Some("list|search|install|remove|update ..."),
        output_action: CommandOutputAction::Display,
    },
];

/// Protocol listing for enabled coding-agent built-in commands.
pub(crate) fn coding_command_infos(disabled: &BuiltinDisableSet) -> Vec<CommandInfo> {
    CODING_COMMANDS
        .iter()
        .filter(|command| !disabled.is_command(command.name))
        .map(|command| CommandInfo {
            name: command.name.to_string(),
            description: command.description.to_string(),
            kind: command.kind,
            source: Some("builtin".to_string()),
            argument_hint: command.hint.map(str::to_string),
            output_action: command.output_action,
            hidden: false,
            overrides_local: true,
        })
        .collect()
}
