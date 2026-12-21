//! Coding built-in commands registered on the runtime hooks.
//!
//! Stateless `/init` and plan-state commands work through shared host state.
//! `/mode` reads the runtime mirror, while mutating the session permission
//! mode, reloading extensions, and package mutations need a mutable
//! [`loom_runtime::RuntimeSession`] and therefore report the missing session
//! command context to callers. [`super::CodingHostSession`] exposes the
//! session-bound variants.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError, PermissionMode};
use loom_packages::Consent;
use loom_runtime::RuntimeSession;
use loom_runtime::session::CommandHandler;

use crate::builtin_policy::BuiltinDisableSet;
use crate::commands::{
    EXT_DESCRIPTION, INIT_DESCRIPTION, INIT_PROMPT, MODE_DESCRIPTION, PLAN_DESCRIPTION,
};
use crate::ext_commands;

use super::state::CodingHostState;

pub(crate) struct InitCommandHandler;

#[async_trait]
impl CommandHandler for InitCommandHandler {
    fn description(&self) -> &str {
        INIT_DESCRIPTION
    }

    async fn handle(&self, _args: &str) -> Result<String, LoomError> {
        Ok(INIT_PROMPT.to_string())
    }
}

pub(crate) struct PlanCommandHandler {
    state: CodingHostState,
}

impl PlanCommandHandler {
    pub(crate) fn new(state: CodingHostState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl CommandHandler for PlanCommandHandler {
    fn description(&self) -> &str {
        PLAN_DESCRIPTION
    }

    async fn handle(&self, args: &str) -> Result<String, LoomError> {
        let plan = self.state.plan();
        match args.trim().to_ascii_lowercase().as_str() {
            "" => match plan.plan_contents() {
                Some(contents) => Ok(format!(
                    "plan ({}):\n{contents}",
                    plan.plan_path().display()
                )),
                None => Ok(format!("no plan yet ({})", plan.plan_path().display())),
            },
            "on" => {
                plan.set_active(true);
                if let Some(runtime) = self.state.extension_runtime() {
                    runtime.set_plan_mode(true);
                }
                Ok("plan mode enabled".to_string())
            }
            "off" => {
                plan.set_active(false);
                if let Some(runtime) = self.state.extension_runtime() {
                    runtime.set_plan_mode(false);
                }
                Ok("plan mode disabled".to_string())
            }
            _ => Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "usage: /plan [on|off]",
            )),
        }
    }
}

pub(crate) struct ModeCommandHandler {
    state: CodingHostState,
}

impl ModeCommandHandler {
    pub(crate) fn new(state: CodingHostState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl CommandHandler for ModeCommandHandler {
    fn description(&self) -> &str {
        MODE_DESCRIPTION
    }

    async fn handle(&self, args: &str) -> Result<String, LoomError> {
        let arg = args.trim();
        if arg.is_empty() {
            let suffix = if self.state.plan().is_active() {
                " (plan mode active)"
            } else {
                ""
            };
            return Ok(format!(
                "permission mode: {}{suffix}",
                self.state.permission_mode()
            ));
        }
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "permission mode changes require the host session wrapper: use CodingHostSession::set_permission_mode",
        ))
    }
}

pub(crate) struct ExtCommandHandler {
    state: CodingHostState,
}

impl ExtCommandHandler {
    pub(crate) fn new(state: CodingHostState) -> Self {
        Self { state }
    }
}

fn extensions_report(state: &CodingHostState) -> String {
    let Some(host) = state.extension_host() else {
        return "no extensions loaded".to_string();
    };
    let mut lines = vec![format!("generation: {}", host.generation())];
    let extensions = host.extensions();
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
        if !extension.source.is_empty() {
            header.push_str(&format!(" — {}", extension.source));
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
    lines.join("\n")
}

#[async_trait]
impl CommandHandler for ExtCommandHandler {
    fn description(&self) -> &str {
        EXT_DESCRIPTION
    }

    async fn handle(&self, args: &str) -> Result<String, LoomError> {
        let arg = args.trim();
        if arg.is_empty() {
            return Ok(format!(
                "{}\n{}",
                extensions_report(&self.state),
                ext_commands::repl_usage()
            ));
        }
        if arg.eq_ignore_ascii_case("reload")
            || crate::ext_commands::parse_repl_request(arg).is_ok()
        {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "extension package operations require the host session wrapper: use CodingHostSession::run_command",
            ));
        }
        Ok(ext_commands::repl_usage())
    }
}

pub(crate) fn coding_command_handlers(
    state: &CodingHostState,
    disabled: &crate::builtin_policy::BuiltinDisableSet,
) -> std::collections::BTreeMap<String, Arc<dyn CommandHandler>> {
    let mut handlers: std::collections::BTreeMap<String, Arc<dyn CommandHandler>> =
        std::collections::BTreeMap::new();
    if !disabled.is_command("init") {
        handlers.insert("init".to_string(), Arc::new(InitCommandHandler));
    }
    if !disabled.is_command("mode") {
        handlers.insert(
            "mode".to_string(),
            Arc::new(ModeCommandHandler::new(state.clone())),
        );
    }
    if !disabled.is_command("plan") {
        handlers.insert(
            "plan".to_string(),
            Arc::new(PlanCommandHandler::new(state.clone())),
        );
    }
    if !disabled.is_command("ext") {
        handlers.insert(
            "ext".to_string(),
            Arc::new(ExtCommandHandler::new(state.clone())),
        );
    }
    handlers
}

/// Execute one coding built-in command against a mutable runtime session,
/// returning `Ok(None)` when `name` is not a coding built-in or is disabled.
pub(crate) async fn run_host_builtin_command(
    session: &mut RuntimeSession,
    state: &CodingHostState,
    disabled: &BuiltinDisableSet,
    name: &str,
    args: &str,
) -> Result<Option<String>, LoomError> {
    if !matches!(name, "init" | "mode" | "plan" | "ext") || disabled.is_command(name) {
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
            "" => {
                let plan = state.plan();
                match session.plan_contents() {
                    Some(contents) => {
                        format!("plan ({}):\n{contents}", plan.plan_path().display())
                    }
                    None => format!("no plan yet ({})", plan.plan_path().display()),
                }
            }
            "on" => {
                session.set_plan_mode(true)?;
                "plan mode enabled".to_string()
            }
            "off" => {
                session.set_plan_mode(false)?;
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
                    extensions_report(state),
                    ext_commands::repl_usage()
                )
            } else if arg.eq_ignore_ascii_case("reload") {
                if session.reload_extensions() {
                    "extensions reloaded".to_string()
                } else {
                    "extensions unchanged".to_string()
                }
            } else {
                let request = ext_commands::parse_repl_request(arg)
                    .map_err(|message| LoomError::new(ErrorKind::InvalidRequest, message))?;
                let Some(request) = request else {
                    return Ok(Some(ext_commands::repl_usage()));
                };
                let base = state
                    .services()
                    .load_base_resources(session.config().trust_project);
                let manager = crate::packages::build_package_manager_for_workspace_with_base(
                    state.workspace(),
                    &state.config(),
                    state.config_dir(),
                    &base,
                )?;
                let is_mutation = request.is_mutation();
                match ext_commands::execute_request(&manager, request, Consent::new()).await? {
                    ext_commands::OpOutcome::Done(text) => {
                        if is_mutation {
                            session.reload_extensions();
                        }
                        text
                    }
                    ext_commands::OpOutcome::ConsentRequired { added, .. } => {
                        return Err(LoomError::new(
                            ErrorKind::Permission,
                            format!(
                                "new capabilities require consent: {}; run /ext interactively to approve",
                                added.join(", ")
                            ),
                        ));
                    }
                }
            }
        }
        _ => return Ok(None),
    };
    Ok(Some(output))
}
