//! Coding-agent built-in command metadata exposed through the host command
//! registry and the app-server `command/*` methods.
//!
//! Terminal frontends are domain-agnostic and render whatever commands the
//! server lists; the host session executes them. UI-oriented shortcuts carry a
//! generic action descriptor so frontends without coding names still offer the
//! same affordances.

use loom_protocol::results::{
    CommandAction, CommandActionKind, CommandInfo, CommandKind, CommandOutputAction,
};

use crate::builtin_policy::BuiltinDisableSet;

/// Prompt used by `/init` to seed or refresh a workspace `AGENTS.md`.
pub const INIT_PROMPT: &str = "Inspect this workspace with the available tools and create or update \
AGENTS.md at the workspace root. Describe the build, test, and lint commands, the architecture and \
layout, coding conventions, and known gotchas. Keep it concise and only document what you verified \
from the repository.";
/// Thinking levels advertised by the coding agent.
pub const THINKING_LEVELS: &[&str] = &["off", "low", "medium", "high"];

pub(crate) const INIT_DESCRIPTION: &str = "Ask the model to create or update AGENTS.md";
pub(crate) const SETUP_DESCRIPTION: &str = "Configure model provider and onboarding";
pub(crate) const TRUST_DESCRIPTION: &str = "Inspect or change project trust for this workspace";
pub(crate) const MODE_DESCRIPTION: &str = "Show or set the permission mode";
pub(crate) const EXT_DESCRIPTION: &str = "Manage extension packages";
pub(crate) const EXTENSIONS_DESCRIPTION: &str = "List loaded extensions";
pub(crate) const RELOAD_EXTENSIONS_DESCRIPTION: &str = "Reload loaded extensions";
pub(crate) const RELOAD_RESOURCES_DESCRIPTION: &str = "Reload skills, prompts, and themes";
pub(crate) const CONTINUE_DESCRIPTION: &str = "Continue a paused or interrupted session";
pub(crate) const SKILLS_DESCRIPTION: &str = "List, inspect, or reload skills";
pub(crate) const TASKS_DESCRIPTION: &str = "List or stop background tasks";
pub(crate) const AGENTS_DESCRIPTION: &str = "Inspect and manage subagents";
pub(crate) const BOARD_DESCRIPTION: &str = "Inspect and post to collaboration boards";
pub(crate) const ARTIFACTS_DESCRIPTION: &str = "Inspect named milestone artifacts";
pub(crate) const MODEL_DESCRIPTION: &str = "Show or switch the model";
pub(crate) const NEW_DESCRIPTION: &str = "Start a new session";
pub(crate) const SESSIONS_DESCRIPTION: &str = "List, resume, rename, or delete sessions";
pub(crate) const RENAME_DESCRIPTION: &str = "Rename the current session";
pub(crate) const FORK_DESCRIPTION: &str = "Fork the session at an entry";
pub(crate) const TREE_DESCRIPTION: &str = "Browse the session tree and switch branches";
pub(crate) const COMPACT_DESCRIPTION: &str = "Compact the conversation context";
pub(crate) const THINKING_DESCRIPTION: &str = "Show or set the thinking level";
pub(crate) const COST_DESCRIPTION: &str = "Show token usage and estimated cost";
pub(crate) const STATUS_DESCRIPTION: &str =
    "Show session, model, context, MCP, and extension status";
pub(crate) const ATTACH_DESCRIPTION: &str = "Attach a file path to the next prompt";
pub(crate) const SHELL_DESCRIPTION: &str =
    "Run a local shell command and record its output in session context";
pub(crate) const SHELL_LOCAL_DESCRIPTION: &str =
    "Run a local shell command and display output without adding it to context";

struct CodingCommand {
    name: &'static str,
    description: &'static str,
    kind: CommandKind,
    hint: Option<&'static str>,
    output_action: CommandOutputAction,
    action: Option<CommandAction>,
}

fn action(kind: CommandActionKind) -> Option<CommandAction> {
    Some(CommandAction::new(kind))
}

fn coding_commands() -> Vec<CodingCommand> {
    vec![
        CodingCommand {
            name: "init",
            description: INIT_DESCRIPTION,
            kind: CommandKind::Template,
            hint: None,
            output_action: CommandOutputAction::SubmitToModel,
            action: None,
        },
        CodingCommand {
            name: "setup",
            description: SETUP_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[status]"),
            output_action: CommandOutputAction::Display,
            action: None,
        },
        CodingCommand {
            name: "trust",
            description: TRUST_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[status|prompt|enable|disable]"),
            output_action: CommandOutputAction::Display,
            action: None,
        },
        CodingCommand {
            name: "mode",
            description: MODE_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[name]"),
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::PickPermissionMode),
        },
        CodingCommand {
            name: "ext",
            description: EXT_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("list|search|install|remove|update ..."),
            output_action: CommandOutputAction::Display,
            action: None,
        },
        CodingCommand {
            name: "extensions",
            description: EXTENSIONS_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: None,
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::ListExtensions),
        },
        CodingCommand {
            name: "reload-extensions",
            description: RELOAD_EXTENSIONS_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: None,
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::ReloadExtensions),
        },
        CodingCommand {
            name: "reload-resources",
            description: RELOAD_RESOURCES_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: None,
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::ReloadResources),
        },
        CodingCommand {
            name: "continue",
            description: CONTINUE_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[note]"),
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::ContinueSession),
        },
        CodingCommand {
            name: "skills",
            description: SKILLS_DESCRIPTION,
            kind: CommandKind::Builtin,
            hint: Some("list | show <name> | reload"),
            output_action: CommandOutputAction::Display,
            action: None,
        },
        CodingCommand {
            name: "tasks",
            description: TASKS_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[list|stop <task_id>]"),
            output_action: CommandOutputAction::Display,
            action: None,
        },
        CodingCommand {
            name: "agents",
            description: AGENTS_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[list]"),
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::InspectSubsessions),
        },
        CodingCommand {
            name: "board",
            description: BOARD_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[board_id]"),
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::InspectBoard),
        },
        CodingCommand {
            name: "artifacts",
            description: ARTIFACTS_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[scope_id]"),
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::InspectArtifacts),
        },
        CodingCommand {
            name: "model",
            description: MODEL_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[id]"),
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::PickModel),
        },
        CodingCommand {
            name: "new",
            description: NEW_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: None,
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::NewSession),
        },
        CodingCommand {
            name: "sessions",
            description: SESSIONS_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: None,
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::PickSession),
        },
        CodingCommand {
            name: "rename",
            description: RENAME_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("<name>"),
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::RenameSession),
        },
        CodingCommand {
            name: "fork",
            description: FORK_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[entry-id]"),
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::PickFork),
        },
        CodingCommand {
            name: "tree",
            description: TREE_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: None,
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::PickTree),
        },
        CodingCommand {
            name: "compact",
            description: COMPACT_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: None,
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::Compact),
        },
        CodingCommand {
            name: "thinking",
            description: THINKING_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("[level]"),
            output_action: CommandOutputAction::Display,
            action: Some(CommandAction::with_options(
                CommandActionKind::PickThinking,
                THINKING_LEVELS.iter().copied(),
            )),
        },
        CodingCommand {
            name: "cost",
            description: COST_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: None,
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::ShowUsage),
        },
        CodingCommand {
            name: "status",
            description: STATUS_DESCRIPTION,
            kind: CommandKind::Builtin,
            hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
        },
        CodingCommand {
            name: "attach",
            description: ATTACH_DESCRIPTION,
            kind: CommandKind::Extension,
            hint: Some("<path>"),
            output_action: CommandOutputAction::Display,
            action: action(CommandActionKind::Attach),
        },
        CodingCommand {
            name: "shell",
            description: SHELL_DESCRIPTION,
            kind: CommandKind::Builtin,
            hint: Some("<command>"),
            output_action: CommandOutputAction::Display,
            action: None,
        },
        CodingCommand {
            name: "shell-local",
            description: SHELL_LOCAL_DESCRIPTION,
            kind: CommandKind::Builtin,
            hint: Some("<command>"),
            output_action: CommandOutputAction::Display,
            action: None,
        },
    ]
}

/// Protocol listing for enabled coding-agent built-in commands.
pub(crate) fn coding_command_infos(disabled: &BuiltinDisableSet) -> Vec<CommandInfo> {
    coding_commands()
        .into_iter()
        .filter(|command| !disabled.is_command(command.name))
        .map(|command| CommandInfo {
            name: command.name.to_string(),
            description: command.description.to_string(),
            kind: command.kind,
            source: Some("builtin".to_string()),
            argument_hint: command.hint.map(str::to_string),
            output_action: command.output_action,
            action: command.action,
            hidden: false,
            overrides_local: command.name != "tasks",
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        })
        .collect()
}
