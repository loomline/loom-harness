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
use loom_protocol::results::{
    CommandInfo as ProtocolCommandInfo, CommandKind, CommandOutputAction, ExtensionInfo,
};
use loom_runtime::RuntimeSession;
use loom_runtime::session::CommandHandler;

use crate::builtin_policy::BuiltinDisableSet;
use crate::builtins::{BUILTIN_GENERATION, MCP_COMMAND_DESCRIPTION, builtin_extension_infos};
use crate::commands::{
    AGENTS_DESCRIPTION, ARTIFACTS_DESCRIPTION, BOARD_DESCRIPTION, EXT_DESCRIPTION,
    INIT_DESCRIPTION, INIT_PROMPT, MODE_DESCRIPTION, PLAN_DESCRIPTION, TASKS_DESCRIPTION,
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
                Ok("plan mode enabled".to_string())
            }
            "off" => {
                plan.set_active(false);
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
    let Some(host) = state.composite_host() else {
        return "no extensions loaded".to_string();
    };
    let mut lines = vec![format!("generation: {}", host.current_generation())];
    let extensions = host.extension_infos();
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
            lines.push(format!(
                "  error: {} ({}): {}",
                error.extension_id, error.runtime_kind, error.message
            ));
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
    if !disabled.is_command("tasks") {
        handlers.insert(
            "tasks".to_string(),
            Arc::new(TasksCommandHandler::new(state.clone())),
        );
    }
    if !disabled.is_command("agents") {
        handlers.insert(
            "agents".to_string(),
            Arc::new(AgentsCommandHandler::new(state.clone())),
        );
    }
    if !disabled.is_command("board") {
        handlers.insert("board".to_string(), Arc::new(BoardCommandHandler));
    }
    if !disabled.is_command("artifacts") {
        handlers.insert("artifacts".to_string(), Arc::new(ArtifactsCommandHandler));
    }
    handlers
}

pub(crate) struct BoardCommandHandler;

#[async_trait]
impl CommandHandler for BoardCommandHandler {
    fn description(&self) -> &str {
        BOARD_DESCRIPTION
    }

    async fn handle(&self, _args: &str) -> Result<String, LoomError> {
        Ok("use the TUI board view or board/* app-server RPCs".to_string())
    }
}

pub(crate) struct ArtifactsCommandHandler;

#[async_trait]
impl CommandHandler for ArtifactsCommandHandler {
    fn description(&self) -> &str {
        ARTIFACTS_DESCRIPTION
    }

    async fn handle(&self, _args: &str) -> Result<String, LoomError> {
        Ok("use the TUI artifacts view or artifact/list app-server RPC".to_string())
    }
}

pub(crate) struct AgentsCommandHandler {
    state: CodingHostState,
}

impl AgentsCommandHandler {
    pub(crate) fn new(state: CodingHostState) -> Self {
        Self { state }
    }
}

fn format_agents_report(state: &CodingHostState, session_id: &str) -> String {
    let children = state.subagent().runtime().list_children(Some(session_id));
    if children.is_empty() {
        return "no subagents".to_string();
    }
    children
        .into_iter()
        .map(|child| {
            let label = child
                .name
                .or(child.definition)
                .unwrap_or_else(|| child.child_session_id.clone());
            format!(
                "{} ({}) [{}]",
                label,
                child.child_session_id,
                child.state.as_str()
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[async_trait]
impl CommandHandler for AgentsCommandHandler {
    fn description(&self) -> &str {
        AGENTS_DESCRIPTION
    }

    async fn handle(&self, args: &str) -> Result<String, LoomError> {
        let trimmed = args.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
            let session_id = self.state.session_id();
            return Ok(format_agents_report(&self.state, &session_id));
        }
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "usage: /agents [list]",
        ))
    }
}

pub(crate) struct TasksCommandHandler {
    state: CodingHostState,
}

impl TasksCommandHandler {
    pub(crate) fn new(state: CodingHostState) -> Self {
        Self { state }
    }
}

#[async_trait]
impl CommandHandler for TasksCommandHandler {
    fn description(&self) -> &str {
        TASKS_DESCRIPTION
    }

    async fn handle(&self, args: &str) -> Result<String, LoomError> {
        let session_id = self.state.session_id();
        let registry = self.state.task_registry();
        let trimmed = args.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
            let summaries = registry.list(&session_id);
            return Ok(crate::tasks::format_tasks_list(&summaries));
        }
        if let Some(task_id) = trimmed.strip_prefix("stop ") {
            let task_id = task_id.trim();
            if task_id.is_empty() {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "usage: /tasks [list|stop <task_id>]",
                ));
            }
            let snapshot = registry.stop(&session_id, task_id).await?;
            return Ok(format!(
                "stopped task {} [{}]",
                snapshot.record.id,
                snapshot.record.state.status_label()
            ));
        }
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "usage: /tasks [list|stop <task_id>]",
        ))
    }
}

fn extensions_report_for_session(session: &RuntimeSession, state: &CodingHostState) -> String {
    let (generation, extensions) = host_extension_infos(session);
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
    let _ = state;
    lines.push("Install, update, or remove packages with `loom ext`.".to_string());
    lines.join("\n")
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
    if !matches!(
        name,
        "init" | "mode" | "plan" | "ext" | "tasks" | "agents" | "board" | "artifacts"
    ) || disabled.is_command(name)
    {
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
                if !PermissionMode::BUILTIN_MODES.contains(&arg) {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!("unknown permission mode: {arg}"),
                    ));
                }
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
                    extensions_report_for_session(session, state),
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
                let config = state.config();
                let base = state.services().load_base_resources_for_config(&config);
                let manager = crate::packages::build_package_manager_for_workspace_with_base(
                    state.workspace(),
                    &config,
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
        "agents" => {
            if arg.is_empty() || arg.eq_ignore_ascii_case("list") {
                let session_id = session.session_id().to_string();
                format_agents_report(state, &session_id)
            } else {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "usage: /agents [list]",
                ));
            }
        }
        "tasks" => {
            let session_id = session.session_id().to_string();
            let registry = state.task_registry();
            if arg.is_empty() || arg.eq_ignore_ascii_case("list") {
                crate::tasks::format_tasks_list(&registry.list(&session_id))
            } else if let Some(task_id) = arg.strip_prefix("stop ") {
                let task_id = task_id.trim();
                if task_id.is_empty() {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        "usage: /tasks [list|stop <task_id>]",
                    ));
                }
                let snapshot = registry.stop(&session_id, task_id).await?;
                format!(
                    "stopped task {} [{}]",
                    snapshot.record.id,
                    snapshot.record.state.status_label()
                )
            } else {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    "usage: /tasks [list|stop <task_id>]",
                ));
            }
        }
        "board" => "use the TUI board view or board/* app-server RPCs".to_string(),
        "artifacts" => "use the TUI artifacts view or artifact/list app-server RPC".to_string(),
        _ => return Ok(None),
    };
    Ok(Some(output))
}

/// Protocol command listing with coding built-in command kinds and hints,
/// external extension overrides, and skills/templates in name order.
pub(crate) fn host_command_infos(
    session: &RuntimeSession,
    state: &CodingHostState,
) -> Vec<ProtocolCommandInfo> {
    let disabled = state.disabled_builtins();
    let mut commands: Vec<ProtocolCommandInfo> = Vec::new();
    if !disabled.is_command("mcp") {
        commands.push(ProtocolCommandInfo {
            name: "mcp".to_string(),
            description: MCP_COMMAND_DESCRIPTION.to_string(),
            kind: CommandKind::Extension,
            source: Some(crate::builtins::BUILTIN_SOURCE.to_string()),
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
        });
    }
    commands.extend(crate::commands::coding_command_infos(&disabled));
    for command in session.extension_commands() {
        let info = ProtocolCommandInfo {
            name: command.name,
            description: command.description,
            kind: CommandKind::Extension,
            source: None,
            argument_hint: command.argument_hint,
            output_action: command.output_action,
            action: None,
            hidden: command.hidden,
            overrides_local: command.overrides_local,
        };
        if let Some(slot) = commands
            .iter_mut()
            .find(|existing| existing.name == info.name)
        {
            *slot = info;
        } else {
            commands.push(info);
        }
    }
    let resources = session.resources();
    if session.skills_config().enabled {
        for skill in &resources.skills {
            if skill.disable_slash_command {
                continue;
            }
            commands.push(ProtocolCommandInfo {
                name: format!("skill:{}", skill.name),
                description: skill.description.clone(),
                kind: CommandKind::Skill,
                source: Some(format!("skills/{}", skill.name)),
                argument_hint: None,
                output_action: CommandOutputAction::SubmitToModel,
                action: None,
                hidden: false,
                overrides_local: false,
            });
        }
    }
    for template in &resources.templates {
        commands.push(ProtocolCommandInfo {
            name: template.name.clone(),
            description: template.description.clone().unwrap_or_default(),
            kind: CommandKind::Template,
            source: None,
            argument_hint: None,
            output_action: CommandOutputAction::SubmitToModel,
            action: None,
            hidden: false,
            overrides_local: false,
        });
    }
    commands.sort_by(|left, right| left.name.cmp(&right.name));
    commands.dedup_by(|later, first| later.name == first.name);
    commands
}

/// Built-in extension metadata followed by external extension metadata.
pub(crate) fn host_extension_infos(session: &RuntimeSession) -> (u64, Vec<ExtensionInfo>) {
    let mut infos = builtin_extension_infos();
    let generation = if session.composite_host().is_some() {
        let (generation, external) = session.extension_infos();
        infos.extend(external);
        generation
    } else {
        BUILTIN_GENERATION
    };
    (generation, infos)
}

/// Run only an external extension command or the built-in `/mcp` command.
pub(crate) async fn run_extension_only_command(
    session: &mut RuntimeSession,
    state: &CodingHostState,
    name: &str,
    args: &str,
) -> Result<Option<String>, LoomError> {
    if let Some(composite) = session.composite_host().cloned() {
        let matching = composite
            .contributions()
            .commands()
            .find(|command| command.spec().name == name)
            .cloned();
        if let Some(command) = matching {
            let outcome = command
                .execute(
                    args,
                    loom_ext::abi::CommandContext {
                        scope: session.main_scope(),
                        cancel: loom_core::CancellationToken::new(),
                    },
                )
                .await?;
            return Ok(Some(outcome.output.unwrap_or_default()));
        }
    }
    if name == "mcp"
        && !state.disabled_builtins().is_command("mcp")
        && session.mcp_manager().is_some()
    {
        let outcome = session.handle_mcp_command(args).await?;
        return Ok(Some(outcome.output));
    }
    Ok(None)
}

/// Expand an explicit `skill:<name>` slash command through the runtime
/// session, enforcing `skills_config.enabled`, `disable_slash_command`, and
/// the session's `SkillBodyReader` / `max_file_bytes`.
pub(crate) async fn run_skill_prefix_command(
    session: &RuntimeSession,
    skill_name: &str,
    args: &str,
) -> Result<String, LoomError> {
    if !session.skills_config().enabled {
        return Err(LoomError::new(
            ErrorKind::NotFound,
            format!("unknown skill: {skill_name}"),
        ));
    }
    match session.resources().skill(skill_name) {
        Some(skill) if !skill.disable_slash_command => {
            session.expand_skill_for_command(skill, args).await
        }
        Some(_) => Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("skill `{skill_name}` has disable-slash-command set"),
        )),
        None => Err(LoomError::new(
            ErrorKind::NotFound,
            format!("unknown skill: {skill_name}"),
        )),
    }
}
