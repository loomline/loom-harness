//! Coding-agent built-in commands registered via [`loom_runtime::CommandSpec`].
//!
//! Every coding built-in command (stateful handlers such as `/mode`, `/plan`,
//! `/ext`, `/mcp`, `/init`, `/tasks`, `/agents`, `/board`, `/artifacts`, and
//! frontend `ActionOnly` descriptors such as `/model`, `/compact`, `/new`)
//! flows through [`loom_runtime::CommandRegistry`].

use std::sync::Arc;

use async_trait::async_trait;
use loom_app_server::{ExtensionUiBroker, ExtensionUiRequest};
use loom_core::{ErrorKind, LoomError, PermissionMode};
use loom_packages::Consent;
use loom_protocol::results::{CommandInfo, CommandKind, CommandOutputAction, ExtensionInfo};
use loom_runtime::{
    CommandContext, CommandExecutionOutcome, CommandSpec, RuntimeCommandHandler, RuntimeSession,
};
use loom_ui_contract::{ExtensionUiAction, UiDocument, UiListItem, UiNode};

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

/// Map user-facing permission tier aliases to canonical `PermissionMode` names
/// using the single-source-of-truth descriptor table.
fn resolve_permission_mode_alias(input: &str) -> String {
    crate::permission_modes::resolve_coding_permission_mode(input)
        .map(|desc| desc.id)
        .unwrap_or_else(|| input.trim().to_string())
}

fn describe_permission_mode(mode: &PermissionMode) -> String {
    crate::permission_modes::describe_coding_permission_mode(mode)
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
                "permission mode: {current}{suffix}\n  {}\n\ntiers: default | accept-edits (auto) | guarded (safe-auto) | dont-ask (ci) | bypass (turbo)",
                describe_permission_mode(current)
            )));
        }
        let resolved = resolve_permission_mode_alias(arg);
        if !PermissionMode::BUILTIN_MODES.contains(&resolved.as_str()) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "unknown permission mode: {arg} (expected: default, accept-edits/auto, guarded/safe-auto, dont-ask/ci, bypass/turbo)"
                ),
            ));
        }
        let mode = PermissionMode::new(resolved.clone());
        ctx.set_permission_mode(mode.clone())?;
        Ok(CommandExecutionOutcome::new(format!(
            "permission mode set to {resolved}\n  {}",
            describe_permission_mode(&mode)
        )))
    }
}

const EXT_UI_EXTENSION_ID: &str = "loom.ext";
const EXT_CONSENT_CONFIRM_ID: &str = "approve";

async fn prompt_ext_consent(
    session_id: &str,
    broker: Arc<dyn ExtensionUiBroker>,
    added: &[String],
) -> Result<bool, LoomError> {
    let document = UiDocument {
        title: Some("Extension Capability Consent".to_string()),
        body: vec![
            UiNode::Text {
                text: "New capabilities require approval before continuing:".to_string(),
                link: None,
            },
            UiNode::List {
                items: added
                    .iter()
                    .map(|capability| UiListItem {
                        label: capability.clone(),
                        detail: None,
                        link: None,
                    })
                    .collect(),
            },
            UiNode::Confirm {
                id: EXT_CONSENT_CONFIRM_ID.to_string(),
                label: "Approve these capabilities?".to_string(),
                default: Some(false),
            },
        ],
        actions: Vec::new(),
    };
    let handle = broker
        .show(ExtensionUiRequest {
            session_id: session_id.to_string(),
            extension: EXT_UI_EXTENSION_ID.to_string(),
            generation: 1,
            document,
        })
        .await?;
    let response = broker.wait(&handle).await?;
    if response.action == ExtensionUiAction::Cancelled {
        return Ok(false);
    }
    Ok(response
        .values
        .get(EXT_CONSENT_CONFIRM_ID)
        .and_then(|v| v.as_bool())
        .unwrap_or(false))
}

fn ext_consent_guidance_error(added: &[String]) -> LoomError {
    LoomError::new(
        ErrorKind::Permission,
        format!(
            "new capabilities require consent: {}; run /ext interactively to approve",
            added.join(", ")
        ),
    )
}

fn map_ext_consent_error(err: LoomError, added: &[String]) -> LoomError {
    let is_unsupported = err
        .details
        .as_ref()
        .and_then(|d| d.get("reason"))
        .and_then(serde_json::Value::as_str)
        == Some("extension_ui_unsupported");
    if is_unsupported {
        ext_consent_guidance_error(added)
    } else {
        err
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
                ext_commands::OpOutcome::ConsentRequired { added, request } => {
                    let Some(broker) = super::setup_command::attached_ui_broker(ctx) else {
                        return Err(ext_consent_guidance_error(&added));
                    };
                    let approved = prompt_ext_consent(ctx.session_id(), broker, &added)
                        .await
                        .map_err(|err| map_ext_consent_error(err, &added))?;
                    if !approved {
                        return Err(LoomError::new(
                            ErrorKind::Permission,
                            format!(
                                "capability consent declined: {}; nothing changed",
                                added.join(", ")
                            ),
                        ));
                    }
                    match ext_commands::execute_request(
                        &manager,
                        request,
                        Consent::new().approve(added.iter().cloned()),
                    )
                    .await?
                    {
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
                                    "new capabilities still require consent: {}",
                                    added.join(", ")
                                ),
                            ));
                        }
                    }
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

fn canonical_extension_id(name: &str) -> &str {
    name.strip_prefix(BUILTIN_SOURCE)
        .and_then(|rest| rest.strip_prefix(':'))
        .unwrap_or(name)
}

/// Merge host-reported extension entries onto the built-in metadata list
/// without duplicating built-in adapters that explicitly carry
/// `ExtensionOrigin::Builtin`. Non-builtin programmatic extensions with
/// `source: None` are preserved as distinct entries even when their name
/// matches a built-in id.
fn merge_extension_infos(builtins: &mut Vec<ExtensionInfo>, external: Vec<(bool, ExtensionInfo)>) {
    let builtin_index: std::collections::HashMap<String, usize> = builtins
        .iter()
        .enumerate()
        .map(|(idx, info)| (canonical_extension_id(&info.name).to_string(), idx))
        .collect();
    for (is_builtin_origin, info) in external {
        if is_builtin_origin
            && let Some(&idx) = builtin_index.get(canonical_extension_id(&info.name))
        {
            builtins[idx].errors.extend(info.errors);
            continue;
        }
        builtins.push(info);
    }
}

/// Built-in extension metadata followed by non-duplicate extension metadata.
pub(crate) fn host_extension_infos(session: &RuntimeSession) -> (u64, Vec<ExtensionInfo>) {
    let mut infos = builtin_extension_infos();
    let generation = if let Some(host) = session.composite_host() {
        let generation = host.current_generation();
        let external = host
            .extension_infos()
            .into_iter()
            .map(|info| {
                (
                    info.origin.is_builtin(),
                    ExtensionInfo {
                        name: info.name,
                        version: info.version,
                        source: info.source,
                        api_version: info.api_version,
                        capabilities: info.capabilities,
                        errors: info
                            .errors
                            .into_iter()
                            .map(|error| {
                                format!(
                                    "{} ({}): {}",
                                    error.extension_id, error.runtime_kind, error.message
                                )
                            })
                            .collect(),
                    },
                )
            })
            .collect();
        merge_extension_infos(&mut infos, external);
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
        assert!(
            describe_permission_mode(&PermissionMode::new("accept-edits")).contains("Accept Edits")
        );
        assert!(describe_permission_mode(&PermissionMode::new("guarded")).contains("Guarded"));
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

    #[test]
    fn merge_extension_infos_deduplicates_builtins_and_preserves_external() {
        let mut infos = builtin_extension_infos();
        let builtin_count = infos.len();
        let external = vec![
            (
                true,
                ExtensionInfo {
                    name: "context".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    source: None,
                    api_version: Some(loom_ext::abi::ABI_API_VERSION.to_string()),
                    capabilities: vec![loom_ext::abi::HOOK_REGISTER.to_string()],
                    errors: vec!["boom".to_string()],
                },
            ),
            (
                true,
                ExtensionInfo {
                    name: "builtin:mcp".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    source: Some(BUILTIN_SOURCE.to_string()),
                    api_version: Some(loom_ext::abi::ABI_API_VERSION.to_string()),
                    capabilities: vec![loom_ext::abi::TOOL_REGISTER.to_string()],
                    errors: Vec::new(),
                },
            ),
            (
                true,
                ExtensionInfo {
                    name: "plan".to_string(),
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    source: None,
                    api_version: Some(loom_ext::abi::ABI_API_VERSION.to_string()),
                    capabilities: vec![loom_ext::abi::TOOL_REGISTER.to_string()],
                    errors: Vec::new(),
                },
            ),
            (
                false,
                ExtensionInfo {
                    name: "context".to_string(),
                    version: "1.0.0".to_string(),
                    source: Some("/tmp/user/context.lua".to_string()),
                    api_version: Some(loom_ext::abi::ABI_API_VERSION.to_string()),
                    capabilities: vec![loom_ext::abi::HOOK_REGISTER.to_string()],
                    errors: Vec::new(),
                },
            ),
            // Non-builtin programmatic extension with `source: None` and name
            // colliding with a built-in must NOT collapse into `builtin:context`.
            (
                false,
                ExtensionInfo {
                    name: "context".to_string(),
                    version: "2.0.0".to_string(),
                    source: None,
                    api_version: Some(loom_ext::abi::ABI_API_VERSION.to_string()),
                    capabilities: vec![loom_ext::abi::HOOK_REGISTER.to_string()],
                    errors: Vec::new(),
                },
            ),
        ];

        merge_extension_infos(&mut infos, external);

        assert_eq!(infos.len(), builtin_count + 3);
        let context_builtins: Vec<&ExtensionInfo> = infos
            .iter()
            .filter(|info| info.name == "builtin:context")
            .collect();
        assert_eq!(context_builtins.len(), 1);
        assert_eq!(context_builtins[0].source.as_deref(), Some(BUILTIN_SOURCE));
        assert_eq!(context_builtins[0].errors, vec!["boom".to_string()]);
        assert_eq!(
            infos
                .iter()
                .filter(|info| canonical_extension_id(&info.name) == "mcp")
                .count(),
            1
        );
        assert!(infos.iter().any(|info| info.name == "plan"));
        assert!(infos.iter().any(|info| info.name == "context"
            && info.source.as_deref() == Some("/tmp/user/context.lua")));
        assert!(
            infos.iter().any(|info| info.name == "context"
                && info.version == "2.0.0"
                && info.source.is_none()),
            "non-builtin extension with source: None must not collapse into builtin:context"
        );
    }

    #[test]
    fn host_extension_infos_deduplicates_builtins_and_keeps_metadata_when_disabled() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();
        let cfg_dir = dir.path().join("cfg");
        std::fs::create_dir_all(&cfg_dir).unwrap();
        let cfg = crate::config::Config {
            model: Some("test-model".to_string()),
            provider: Some("anthropic".to_string()),
            ..crate::config::Config::default()
        };
        let provider = Arc::new(loom_testing::ScriptedProvider::new(vec![]));
        let store = Arc::new(loom_testing::MemorySessionStore::new());

        let with_ext = crate::session::CodingSession::builder(&workspace)
            .config(cfg.clone())
            .provider(provider.clone())
            .options(
                crate::session::SessionOptions::new()
                    .with_config_dir(&cfg_dir)
                    .with_session_store(store.clone()),
            )
            .build()
            .unwrap();
        let (generation, infos) = host_extension_infos(with_ext.runtime_backend().session());
        assert_eq!(generation, 1);
        let expected = builtin_extension_infos();
        let expected_ids: std::collections::BTreeSet<&str> = expected
            .iter()
            .map(|info| canonical_extension_id(&info.name))
            .collect();
        let raw_composite = with_ext
            .runtime_backend()
            .session()
            .composite_host()
            .expect("composite host")
            .extension_infos();
        let extra_composite_count = raw_composite
            .iter()
            .filter(|info| {
                !(info.origin.is_builtin()
                    && expected_ids.contains(canonical_extension_id(&info.name)))
            })
            .count();
        assert_eq!(
            infos.len(),
            expected.len() + extra_composite_count,
            "host_extension_infos count mismatch: host={infos:?} composite={raw_composite:?}"
        );
        let mut seen = std::collections::BTreeSet::new();
        for info in &infos {
            let canonical = canonical_extension_id(&info.name).to_string();
            assert!(
                seen.insert(canonical.clone()),
                "duplicate extension id `{canonical}` in {infos:?}"
            );
        }
        assert!(seen.contains("plan"));
        for builtin in &expected {
            assert!(
                infos.iter().any(|info| info.name == builtin.name
                    && info.source.as_deref() == Some(BUILTIN_SOURCE)),
                "missing builtin `{}` in {infos:?}",
                builtin.name
            );
        }

        let without_ext = crate::session::CodingSession::builder(&workspace)
            .config(cfg)
            .provider(provider)
            .options(
                crate::session::SessionOptions::new()
                    .with_config_dir(&cfg_dir)
                    .with_session_store(store)
                    .without_extensions(),
            )
            .build()
            .unwrap();
        let (disabled_gen, disabled_infos) =
            host_extension_infos(without_ext.runtime_backend().session());
        assert_eq!(disabled_gen, BUILTIN_GENERATION);
        assert_eq!(disabled_infos.len(), expected.len());
    }

    #[test]
    fn ext_consent_ui_unsupported_maps_to_actionable_permission_guidance() {
        let added = vec!["net:http".to_string(), "exec".to_string()];
        let unsupported = LoomError::new(ErrorKind::InvalidRequest, "no interactive ui")
            .with_details(serde_json::json!({ "reason": "extension_ui_unsupported" }));
        let mapped = map_ext_consent_error(unsupported, &added);
        assert_eq!(mapped.kind, ErrorKind::Permission);
        assert!(
            mapped.message.contains("net:http, exec"),
            "missing capabilities in guidance: {}",
            mapped.message
        );
        assert!(
            mapped.message.contains("run /ext interactively to approve"),
            "missing interactive guidance: {}",
            mapped.message
        );

        let unrelated = LoomError::new(ErrorKind::Internal, "boom");
        let passthrough = map_ext_consent_error(unrelated, &added);
        assert_eq!(passthrough.kind, ErrorKind::Internal);
        assert_eq!(passthrough.message, "boom");
    }
}
