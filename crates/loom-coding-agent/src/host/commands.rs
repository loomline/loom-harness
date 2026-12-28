//! Coding-agent built-in commands registered via [`loom_runtime::CommandSpec`].
//!
//! Every coding built-in command (stateful handlers such as `/mode`, `/plan`,
//! `/ext`, `/mcp`, `/init`, `/tasks`, `/agents`, `/board`, `/artifacts`, and
//! frontend `ActionOnly` descriptors such as `/model`, `/compact`, `/new`)
//! flows through [`loom_runtime::CommandRegistry`].

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{ErrorKind, LoomError, PermissionMode};
use loom_packages::Consent;
use loom_protocol::results::{CommandInfo, CommandKind, CommandOutputAction, ExtensionInfo};
use loom_runtime::{
    CommandContext, CommandExecutionOutcome, CommandSpec, RuntimeCommandHandler, RuntimeSession,
};

use crate::builtin_policy::BuiltinDisableSet;
use crate::builtins::{
    BUILTIN_GENERATION, BUILTIN_SOURCE, MCP_COMMAND_DESCRIPTION, builtin_extension_infos,
};
use crate::commands::INIT_PROMPT;
use crate::ext_commands;

use super::state::CodingHostState;

struct InitCommandHandler {
    explicit_api_key_store: bool,
}

#[async_trait]
impl RuntimeCommandHandler for InitCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        _args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        if ctx.session().active_provider_name() == loom_runtime::UNCONFIGURED_PROVIDER_NAME {
            let Some(broker) = super::setup_command::attached_ui_broker(ctx) else {
                return Ok(CommandExecutionOutcome::new(
                    "/init requires a configured model provider. Run `loom setup` or set ANTHROPIC_API_KEY / OPENAI_API_KEY.",
                )
                .with_output_action(CommandOutputAction::Display));
            };
            let _ =
                super::setup_command::run_setup_wizard(ctx, broker, self.explicit_api_key_store)
                    .await?;
            if ctx.session().active_provider_name() == loom_runtime::UNCONFIGURED_PROVIDER_NAME {
                return Ok(CommandExecutionOutcome::new(
                    "/init requires a configured model provider; run /setup first.",
                )
                .with_output_action(CommandOutputAction::Display));
            }
        }
        Ok(CommandExecutionOutcome::new(INIT_PROMPT))
    }
}

struct ModeCommandHandler {
    state: CodingHostState,
}

/// Map user-facing permission tier aliases to canonical `PermissionMode` names.
fn resolve_permission_mode_alias(input: &str) -> &str {
    match input.trim().to_ascii_lowercase().as_str() {
        "auto" => PermissionMode::ACCEPT_EDITS,
        "turbo" => PermissionMode::BYPASS,
        "request-review" | "review" => PermissionMode::DEFAULT,
        _ => input.trim(),
    }
}

fn describe_permission_mode(mode: &PermissionMode) -> &'static str {
    match mode.as_str() {
        PermissionMode::DEFAULT => {
            "Request Review / Default — auto-allow safe read-only calls; prompt for edits, shell, and outside-workspace access (logical boundary, no OS sandbox)"
        }
        PermissionMode::ACCEPT_EDITS => {
            "Auto — auto-allow workspace file edits and safe calls; prompt for dangerous or outside-workspace operations (logical boundary + heuristic, no OS sandbox)"
        }
        PermissionMode::BYPASS => {
            "Turbo — disable approval prompts for all tools (high risk; use only in isolated environments)"
        }
        PermissionMode::DONT_ASK => {
            "Don't Ask — fail-closed deny any call that would require approval (headless/CI)"
        }
        _ => "custom permission mode",
    }
}

#[async_trait]
impl RuntimeCommandHandler for ModeCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let arg = args.trim();
        if arg.is_empty() {
            let current = ctx.permission_mode();
            let suffix = if self.state.plan_ref().is_active() {
                " (plan mode active)"
            } else {
                ""
            };
            return Ok(CommandExecutionOutcome::new(format!(
                "permission mode: {current}{suffix}\n  {}\n\ntiers: default | auto (accept-edits) | turbo (bypass) | request-review | dont-ask",
                describe_permission_mode(current)
            )));
        }
        let resolved = resolve_permission_mode_alias(arg);
        if !PermissionMode::BUILTIN_MODES.contains(&resolved) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "unknown permission mode: {arg} (expected: default, auto/accept-edits, turbo/bypass, request-review, dont-ask)"
                ),
            ));
        }
        let mode = PermissionMode::new(resolved);
        ctx.set_permission_mode(mode.clone())?;
        Ok(CommandExecutionOutcome::new(format!(
            "permission mode set to {resolved}\n  {}",
            describe_permission_mode(&mode)
        )))
    }
}

struct ExtCommandHandler {
    state: CodingHostState,
}

#[async_trait]
impl RuntimeCommandHandler for ExtCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let arg = args.trim();
        let output = if arg.is_empty() {
            format!(
                "{}\n{}",
                extensions_report_for_session(ctx.session()),
                ext_commands::repl_usage()
            )
        } else if arg.eq_ignore_ascii_case("reload") {
            if ctx.try_reload_extensions()? {
                "extensions reloaded".to_string()
            } else {
                "extensions unchanged".to_string()
            }
        } else {
            let request = ext_commands::parse_repl_request(arg)
                .map_err(|message| LoomError::new(ErrorKind::InvalidRequest, message))?;
            let Some(request) = request else {
                return Ok(CommandExecutionOutcome::new(ext_commands::repl_usage()));
            };
            let config = self.state.config();
            let base = self
                .state
                .services()
                .load_base_resources_for_config(&config);
            let manager = crate::packages::build_package_manager_for_workspace_with_base(
                self.state.workspace(),
                &config,
                self.state.config_dir(),
                &base,
            )?;
            let is_mutation = request.is_mutation();
            match ext_commands::execute_request(&manager, request, Consent::new()).await? {
                ext_commands::OpOutcome::Done(text) => {
                    if is_mutation {
                        ctx.try_reload_extensions()?;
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
        };
        Ok(CommandExecutionOutcome::new(output))
    }
}

struct McpCommandHandler;

#[async_trait]
impl RuntimeCommandHandler for McpCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let outcome = ctx.handle_mcp_command(args).await?;
        Ok(CommandExecutionOutcome::new(outcome.output))
    }
}

struct StatusCommandHandler {
    state: CodingHostState,
}

fn format_status_report(state: &CodingHostState, ctx: &CommandContext<'_>) -> String {
    let session = ctx.session();
    let mode = ctx.permission_mode();
    let plan_suffix = if state.plan_ref().is_active() {
        " (plan mode active)"
    } else {
        ""
    };
    let thinking = session.thinking_level().unwrap_or("off");
    let mut lines = vec![
        format!("session: {}", ctx.session_id()),
        format!("workspace: {}", state.workspace().display()),
        format!(
            "model: {} ({})",
            session.model(),
            session.active_provider_name()
        ),
        format!("thinking: {thinking}"),
        format!("permission mode: {mode}{plan_suffix}"),
    ];
    match session.context_usage() {
        Ok(Some(usage)) => {
            lines.push(format!(
                "context: {} / {} tokens",
                usage.prompt_tokens, usage.context_window
            ));
        }
        _ => {
            lines.push(format!(
                "context: window {} tokens",
                session.effective_context_window()
            ));
        }
    }
    let mcp_statuses = session.mcp_statuses();
    if mcp_statuses.is_empty() {
        lines.push("mcp: none".to_string());
    } else {
        let connected = mcp_statuses
            .iter()
            .filter(|s| matches!(s.state, loom_runtime::McpServerState::Connected { .. }))
            .count();
        let failed: Vec<&str> = mcp_statuses
            .iter()
            .filter(|s| {
                matches!(s.state, loom_runtime::McpServerState::Failed { .. })
                    || s.last_error.is_some()
            })
            .map(|s| s.name.as_str())
            .collect();
        if failed.is_empty() {
            lines.push(format!("mcp: {connected}/{} connected", mcp_statuses.len()));
        } else {
            lines.push(format!(
                "mcp: {connected}/{} connected (errors: {})",
                mcp_statuses.len(),
                failed.join(", ")
            ));
        }
    }
    let (generation, extensions) = host_extension_infos(session);
    let ext_errors: usize = extensions.iter().map(|ext| ext.errors.len()).sum();
    if ext_errors == 0 {
        lines.push(format!(
            "extensions: {} loaded (gen {generation})",
            extensions.len()
        ));
    } else {
        lines.push(format!(
            "extensions: {} loaded (gen {generation}, {ext_errors} errors)",
            extensions.len()
        ));
    }
    lines.join("\n")
}

#[async_trait]
impl RuntimeCommandHandler for StatusCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        _args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        Ok(CommandExecutionOutcome::new(format_status_report(
            &self.state,
            ctx,
        )))
    }
}

struct AgentsCommandHandler {
    state: CodingHostState,
}

#[async_trait]
impl RuntimeCommandHandler for AgentsCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let trimmed = args.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
            return Ok(CommandExecutionOutcome::new(format_agents_report(
                &self.state,
                ctx.session_id(),
            )));
        }
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "usage: /agents [list]",
        ))
    }
}

struct TasksCommandHandler {
    state: CodingHostState,
}

#[async_trait]
impl RuntimeCommandHandler for TasksCommandHandler {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let session_id = ctx.session_id().to_string();
        let registry = self.state.task_registry();
        let trimmed = args.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
            let summaries = registry.list(&session_id);
            return Ok(CommandExecutionOutcome::new(
                crate::tasks::format_tasks_list(&summaries),
            ));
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
            return Ok(CommandExecutionOutcome::new(format!(
                "stopped task {} [{}]",
                snapshot.record.id,
                snapshot.record.state.status_label()
            )));
        }
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "usage: /tasks [list|stop <task_id>]",
        ))
    }
}

struct StaticMessageHandler(&'static str);

#[async_trait]
impl RuntimeCommandHandler for StaticMessageHandler {
    async fn handle(
        &self,
        _ctx: &mut CommandContext<'_>,
        _args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        Ok(CommandExecutionOutcome::new(self.0))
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

pub(crate) fn format_extensions_report(generation: u64, extensions: &[ExtensionInfo]) -> String {
    let mut lines = vec![format!("generation: {generation}")];
    if extensions.is_empty() {
        lines.push("no extensions loaded".to_string());
    }
    for extension in extensions {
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

fn extensions_report_for_session(session: &RuntimeSession) -> String {
    let (generation, extensions) = host_extension_infos(session);
    format_extensions_report(generation, &extensions)
}

/// Build all enabled coding-agent [`CommandSpec`] registrations (both stateful
/// server-side handlers and frontend `ActionOnly` descriptors).
pub(crate) fn coding_command_specs(
    state: &CodingHostState,
    disabled: &BuiltinDisableSet,
) -> Vec<CommandSpec> {
    let mut specs = Vec::new();
    if !disabled.is_command("mcp") {
        let descriptor = CommandInfo {
            name: "mcp".to_string(),
            description: MCP_COMMAND_DESCRIPTION.to_string(),
            kind: CommandKind::Extension,
            source: Some(BUILTIN_SOURCE.to_string()),
            argument_hint: None,
            output_action: CommandOutputAction::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            aliases: Vec::new(),
            has_completions: false,
            keybinding_hint: None,
        };
        specs.push(CommandSpec::handler(
            descriptor,
            Arc::new(McpCommandHandler),
        ));
    }
    for descriptor in crate::commands::coding_command_infos(disabled) {
        let spec = match descriptor.name.as_str() {
            "init" => CommandSpec::handler(
                descriptor,
                Arc::new(InitCommandHandler {
                    explicit_api_key_store: state.services().has_explicit_api_key_store(),
                }),
            ),
            "setup" => CommandSpec::handler(
                descriptor,
                Arc::new(super::setup_command::SetupCommandHandler::new(
                    state.services().has_explicit_api_key_store(),
                )),
            ),
            "trust" => CommandSpec::handler(
                descriptor,
                Arc::new(super::trust_command::TrustCommandHandler::new(
                    state.clone(),
                )),
            ),
            "mode" => CommandSpec::handler(
                descriptor,
                Arc::new(ModeCommandHandler {
                    state: state.clone(),
                }),
            ),
            "status" => CommandSpec::handler(
                descriptor,
                Arc::new(StatusCommandHandler {
                    state: state.clone(),
                }),
            ),
            "ext" => CommandSpec::handler(
                descriptor,
                Arc::new(ExtCommandHandler {
                    state: state.clone(),
                }),
            ),
            "skills" => CommandSpec::handler(
                descriptor,
                Arc::new(super::skills_command::SkillsCommandHandler),
            ),
            "tasks" => CommandSpec::handler(
                descriptor,
                Arc::new(TasksCommandHandler {
                    state: state.clone(),
                }),
            ),
            "agents" => CommandSpec::handler(
                descriptor,
                Arc::new(AgentsCommandHandler {
                    state: state.clone(),
                }),
            ),
            "board" => CommandSpec::handler(
                descriptor,
                Arc::new(StaticMessageHandler(
                    "use the TUI board view or board/* app-server RPCs",
                )),
            ),
            "artifacts" => CommandSpec::handler(
                descriptor,
                Arc::new(StaticMessageHandler(
                    "use the TUI artifacts view or artifact/list app-server RPC",
                )),
            ),
            "shell" => CommandSpec::handler(
                descriptor,
                Arc::new(super::shell_command::ShellCommandHandler {
                    state: state.clone(),
                    record_in_context: true,
                }),
            ),
            "shell-local" => CommandSpec::handler(
                descriptor,
                Arc::new(super::shell_command::ShellCommandHandler {
                    state: state.clone(),
                    record_in_context: false,
                }),
            ),
            _ => CommandSpec::action_only(descriptor),
        };
        specs.push(spec);
    }
    specs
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_mode_aliases_map_to_canonical_builtin_modes() {
        assert_eq!(
            resolve_permission_mode_alias("auto"),
            PermissionMode::ACCEPT_EDITS
        );
        assert_eq!(
            resolve_permission_mode_alias("AUTO"),
            PermissionMode::ACCEPT_EDITS
        );
        assert_eq!(
            resolve_permission_mode_alias("turbo"),
            PermissionMode::BYPASS
        );
        assert_eq!(
            resolve_permission_mode_alias("request-review"),
            PermissionMode::DEFAULT
        );
        assert_eq!(
            resolve_permission_mode_alias("review"),
            PermissionMode::DEFAULT
        );
        assert_eq!(
            resolve_permission_mode_alias("default"),
            PermissionMode::DEFAULT
        );
        assert_eq!(
            resolve_permission_mode_alias("dont-ask"),
            PermissionMode::DONT_ASK
        );
        assert_eq!(resolve_permission_mode_alias("unknown"), "unknown");

        assert!(
            describe_permission_mode(&PermissionMode::new("default")).contains("no OS sandbox")
        );
        assert!(describe_permission_mode(&PermissionMode::new("accept-edits")).contains("Auto"));
        assert!(describe_permission_mode(&PermissionMode::new("bypass")).contains("Turbo"));
        assert!(describe_permission_mode(&PermissionMode::new("dont-ask")).contains("Don't Ask"));
    }

    #[test]
    fn status_command_and_plan_markdown_ui_are_wired() {
        let infos = crate::commands::coding_command_infos(&BuiltinDisableSet::default());
        assert!(infos.iter().any(|info| info.name == "status"));

        let doc = crate::builtins::plan_ui_document(
            std::path::Path::new("/tmp/plan.md"),
            Some("# Step 1\n- verify"),
        );
        assert!(matches!(
            doc.body.get(1),
            Some(loom_ui_contract::UiNode::Markdown { text }) if text.contains("# Step 1")
        ));
    }
}
