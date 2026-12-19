//! Coding-agent built-in commands exposed through the session command
//! registry and the app-server `command/*` methods.
//!
//! The terminal frontend is domain-agnostic and renders whatever commands the
//! server lists. Coding-specific slash behavior (`/init`, `/mode`, `/plan`,
//! `/ext`, and the built-in `/mcp` command) lives here or in the built-in
//! extension layer.

use loom_core::{ErrorKind, LoomError, PermissionMode};
use loom_packages::Consent;
use loom_protocol::results::{CommandInfo, CommandKind};

use crate::builtin_policy::BuiltinDisableSet;
use crate::ext_commands;
use crate::session::CodingSession;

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
}

const CODING_COMMANDS: &[CodingCommand] = &[
    CodingCommand {
        name: "init",
        description: INIT_DESCRIPTION,
        kind: CommandKind::Template,
        hint: None,
    },
    CodingCommand {
        name: "mode",
        description: MODE_DESCRIPTION,
        kind: CommandKind::Extension,
        hint: Some("[name]"),
    },
    CodingCommand {
        name: "plan",
        description: PLAN_DESCRIPTION,
        kind: CommandKind::Extension,
        hint: Some("[on|off]"),
    },
    CodingCommand {
        name: "ext",
        description: EXT_DESCRIPTION,
        kind: CommandKind::Extension,
        hint: Some("list|search|install|remove|update ..."),
    },
];

/// Whether `name` is a coding-agent built-in command covered by the built-in
/// replacement policy.
pub(crate) fn is_builtin_command(name: &str) -> bool {
    CODING_COMMANDS.iter().any(|command| command.name == name)
}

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
        })
        .collect()
}

fn extensions_report(session: &CodingSession) -> String {
    let (generation, extensions) = session.extension_infos();
    let mut lines = vec![format!("generation: {generation}")];
    if extensions.is_empty() {
        lines.push("no extensions loaded".to_string());
    }
    for extension in &extensions {
        let mut header = extension.name.clone();
        if !extension.version.is_empty() {
            header.push_str(&format!(" {}", extension.version));
        }
        if let Some(api_version) = &extension.api_version {
            header.push_str(&format!(" (api v{api_version})"));
        }
        if let Some(source) = &extension.source {
            header.push_str(&format!(" — {source}"));
        }
        lines.push(header);
        if !extension.capabilities.is_empty() {
            lines.push(format!(
                "  capabilities: {}",
                extension.capabilities.join(", ")
            ));
        }
        for error in &extension.errors {
            lines.push(format!("  error: {error}"));
        }
    }
    lines.push("Install, update, or remove packages with `loom ext`.".to_string());
    lines.join("\n")
}

async fn run_ext_direct(session: &mut CodingSession, arg: &str) -> Result<String, LoomError> {
    let request = ext_commands::parse_repl_request(arg)
        .map_err(|message| LoomError::new(ErrorKind::InvalidRequest, message))?;
    let Some(request) = request else {
        return Ok(ext_commands::repl_usage());
    };
    let manager = session.package_manager()?;
    let is_mutation = request.is_mutation();
    match ext_commands::execute_request(&manager, request, Consent::new()).await? {
        ext_commands::OpOutcome::Done(text) => {
            if is_mutation {
                session.reload_extensions();
            }
            Ok(text)
        }
        ext_commands::OpOutcome::ConsentRequired { added, .. } => Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "new capabilities require consent: {}; run /ext interactively to approve",
                added.join(", ")
            ),
        )),
    }
}

/// Execute one coding-agent built-in command, returning `Ok(None)` when `name`
/// is not one of these built-ins or the built-in is disabled.
pub(crate) async fn run_builtin_command(
    session: &mut CodingSession,
    name: &str,
    args: &str,
) -> Result<Option<String>, LoomError> {
    if !is_builtin_command(name) || session.config().disabled_builtins().is_command(name) {
        return Ok(None);
    }
    let arg = args.trim();
    let output = match name {
        "init" => INIT_PROMPT.to_string(),
        "mode" => {
            if arg.is_empty() {
                let suffix = if session.is_plan_mode() {
                    " (plan mode active)"
                } else {
                    ""
                };
                format!("permission mode: {}{suffix}", session.permission_mode())
            } else {
                session.set_permission_mode(PermissionMode::new(arg))?;
                format!("permission mode set to {arg}")
            }
        }
        "plan" => match arg.to_ascii_lowercase().as_str() {
            "" => match session.plan_contents() {
                Some(contents) => format!("plan ({}):\n{contents}", session.plan_path().display()),
                None => format!("no plan yet ({})", session.plan_path().display()),
            },
            "on" => {
                session.set_plan_mode(true);
                "plan mode enabled".to_string()
            }
            "off" => {
                session.set_plan_mode(false);
                "plan mode disabled".to_string()
            }
            _ => {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "usage: /plan [on|off]",
                ));
            }
        },
        "ext" => {
            if arg.is_empty() {
                format!(
                    "{}\n{}",
                    extensions_report(session),
                    ext_commands::repl_usage()
                )
            } else if arg.eq_ignore_ascii_case("reload") {
                if session.reload_extensions() {
                    "extensions reloaded".to_string()
                } else {
                    "extensions unchanged".to_string()
                }
            } else {
                run_ext_direct(session, arg).await?
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(output))
}
