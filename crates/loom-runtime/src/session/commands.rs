//! Unified slash-command registry, execution context, and host command specs
//! for [`RuntimeSession`].
//!
//! All command listings (`command_infos`, `protocol_command_infos`) and command
//! executions (`run_command_outcome`, `run_command`) flow through
//! [`CommandRegistry`] so precedence, reserved `skill:` prefix enforcement,
//! alias collision suppression, and `CommandOutputAction` handling stay
//! consistent across runtime, app-server, TUI, REPL, and headless hosts.

use std::collections::HashSet;
use std::path::Path;
#[cfg(feature = "extensions")]
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError, PermissionMode};
use loom_protocol::results::{
    CommandInfo, CommandKind, CommandOutputAction, CommandRunResult, ExtensionInfo,
};
use loom_resources::{
    PromptTemplate, ResourceDiagnostic, ResourceSet, ResourceSnapshot, sort_diagnostics,
};
#[cfg(feature = "extensions")]
use loom_resources::{ResourceDiagnosticCode, ResourceDiagnosticSeverity, ResourceKind};

use crate::config::RuntimeConfig;

use super::RuntimeSession;
use super::hooks::CommandHandler;
use super::skills::SkillsRuntimeConfig;

/// Result produced by a [`RuntimeCommandHandler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandExecutionOutcome {
    pub output: String,
    /// Optional override for the command descriptor's `output_action`.
    /// When `None`, the descriptor's `output_action` is used.
    pub output_action: Option<CommandOutputAction>,
}

impl CommandExecutionOutcome {
    /// Construct an outcome that inherits its descriptor's `output_action`.
    pub fn new(output: impl Into<String>) -> Self {
        Self {
            output: output.into(),
            output_action: None,
        }
    }

    /// Override the descriptor's `output_action` for this execution.
    pub fn with_output_action(mut self, action: CommandOutputAction) -> Self {
        self.output_action = Some(action);
        self
    }
}

/// Controlled mutable context passed to [`RuntimeCommandHandler::handle`].
pub struct CommandContext<'a> {
    session: &'a mut RuntimeSession,
    cancel: CancellationToken,
}

impl<'a> CommandContext<'a> {
    pub(crate) fn new(session: &'a mut RuntimeSession) -> Self {
        Self {
            session,
            cancel: CancellationToken::new(),
        }
    }

    /// Replace the cancellation token carried by this command context.
    pub fn with_cancel_token(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    /// Cancellation token signalled when the caller cancels this command (for
    /// example via `session/cancel` or client disconnect).
    pub fn cancel_token(&self) -> &CancellationToken {
        &self.cancel
    }

    /// Returns `true` once command cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    pub fn session(&self) -> &RuntimeSession {
        self.session
    }

    pub fn session_mut(&mut self) -> &mut RuntimeSession {
        self.session
    }

    pub fn session_id(&self) -> &str {
        self.session.session_id()
    }

    pub fn workspace(&self) -> &Path {
        self.session.workspace()
    }

    pub fn config_dir(&self) -> Option<&Path> {
        self.session.services().config_dir()
    }

    pub fn config(&self) -> &RuntimeConfig {
        self.session.config()
    }

    pub fn resources(&self) -> &ResourceSet {
        self.session.resources()
    }

    pub fn resource_snapshot(&self) -> Arc<ResourceSnapshot> {
        self.session.resource_snapshot()
    }

    pub fn skills_config(&self) -> &SkillsRuntimeConfig {
        self.session.skills_config()
    }

    pub fn permission_mode(&self) -> &PermissionMode {
        self.session.permission_mode()
    }

    pub fn set_permission_mode(&mut self, mode: PermissionMode) -> Result<(), LoomError> {
        self.session.set_permission_mode(mode)
    }

    pub fn model(&self) -> &str {
        self.session.model()
    }

    pub fn provider_name(&self) -> &str {
        self.session.provider_name()
    }

    pub fn switch_model(&mut self, model: &str) -> Result<(), LoomError> {
        self.session.switch_model(model)
    }

    pub fn thinking_level(&self) -> Option<&str> {
        self.session.thinking_level()
    }

    pub fn set_thinking_level(&mut self, level: &str) -> Result<(), LoomError> {
        self.session.set_thinking_level(level)
    }

    pub fn reload_extensions(&mut self) -> bool {
        self.session.reload_extensions()
    }

    pub fn try_reload_extensions(&mut self) -> Result<bool, LoomError> {
        self.session.try_reload_extensions()
    }

    pub fn reload_resources(
        &mut self,
    ) -> Result<super::resources::ResourceReloadReport, LoomError> {
        self.session.reload_resources()
    }

    pub fn extension_infos(&self) -> (u64, Vec<ExtensionInfo>) {
        self.session.extension_infos()
    }

    #[cfg(feature = "mcp")]
    pub async fn handle_mcp_command(
        &mut self,
        arg: &str,
    ) -> Result<crate::mcp::McpCommandOutcome, LoomError> {
        self.session.handle_mcp_command(arg).await
    }

    /// Flag that the command list changed so app-server hosts refresh cached
    /// descriptors and emit `commands_changed`.
    pub fn mark_commands_changed(&mut self) {
        self.session.mark_commands_changed();
    }
}

/// Stateful async command handler with controlled access to the owning
/// [`RuntimeSession`].
#[async_trait]
pub trait RuntimeCommandHandler: Send + Sync {
    async fn handle(
        &self,
        ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError>;
}

/// Adapts a stateless [`CommandHandler`] to [`RuntimeCommandHandler`].
pub struct StatelessCommandAdapter {
    inner: Arc<dyn CommandHandler>,
}

impl StatelessCommandAdapter {
    pub fn new(inner: Arc<dyn CommandHandler>) -> Self {
        Self { inner }
    }
}

#[async_trait]
impl RuntimeCommandHandler for StatelessCommandAdapter {
    async fn handle(
        &self,
        _ctx: &mut CommandContext<'_>,
        args: &str,
    ) -> Result<CommandExecutionOutcome, LoomError> {
        let output = self.inner.handle(args).await?;
        Ok(CommandExecutionOutcome::new(output))
    }
}

/// Execution strategy for a host-registered [`CommandSpec`].
#[derive(Clone)]
pub enum CommandExecution {
    /// Executable server-side handler.
    Handler(Arc<dyn RuntimeCommandHandler>),
    /// Frontend-only UI action descriptor (cannot execute via `command/run`).
    ActionOnly,
}

/// Complete command registration combining a protocol descriptor and an
/// execution strategy.
#[derive(Clone)]
pub struct CommandSpec {
    pub descriptor: CommandInfo,
    pub execution: CommandExecution,
}

impl CommandSpec {
    /// Register an executable command with a stateful [`RuntimeCommandHandler`].
    pub fn handler(descriptor: CommandInfo, handler: Arc<dyn RuntimeCommandHandler>) -> Self {
        Self {
            descriptor,
            execution: CommandExecution::Handler(handler),
        }
    }

    /// Register a frontend-only UI action command (no server-side execution).
    pub fn action_only(descriptor: CommandInfo) -> Self {
        Self {
            descriptor,
            execution: CommandExecution::ActionOnly,
        }
    }

    /// Register an executable command backed by a stateless [`CommandHandler`].
    pub fn from_stateless(name: impl Into<String>, handler: Arc<dyn CommandHandler>) -> Self {
        let descriptor = stateless_command_info(name.into(), handler.description());
        Self::handler(descriptor, Arc::new(StatelessCommandAdapter::new(handler)))
    }
}

/// Resolved command descriptors and any command-registration diagnostics
/// (such as extensions attempting to claim the reserved `skill:` prefix).
#[derive(Debug, Clone, Default)]
pub struct ResolvedCommandCatalog {
    pub commands: Vec<CommandInfo>,
    pub diagnostics: Vec<ResourceDiagnostic>,
}

/// Returns true when `name` starts with the reserved `skill:` prefix
/// (case-insensitive).
pub fn is_reserved_skill_prefix(name: &str) -> bool {
    strip_reserved_skill_prefix(name).is_some()
}

fn strip_reserved_skill_prefix(name: &str) -> Option<&str> {
    let prefix_len = "skill:".len();
    if name.len() >= prefix_len
        && name.is_char_boundary(prefix_len)
        && name[..prefix_len].eq_ignore_ascii_case("skill:")
    {
        Some(&name[prefix_len..])
    } else {
        None
    }
}

#[cfg(feature = "extensions")]
pub(crate) fn protocol_command_output_action(
    mode: loom_ext::abi::CommandOutputMode,
) -> CommandOutputAction {
    match mode {
        loom_ext::abi::CommandOutputMode::SubmitToModel => CommandOutputAction::SubmitToModel,
        loom_ext::abi::CommandOutputMode::Display => CommandOutputAction::Display,
        loom_ext::abi::CommandOutputMode::Silent => CommandOutputAction::Silent,
    }
}

#[cfg(feature = "extensions")]
fn parse_extension_command_action(
    raw: Option<&str>,
) -> Option<loom_protocol::results::CommandAction> {
    let name = raw?.trim();
    if name.is_empty() {
        return None;
    }
    match serde_json::from_value::<loom_protocol::results::CommandActionKind>(
        serde_json::Value::String(name.to_string()),
    ) {
        Ok(kind) => Some(loom_protocol::results::CommandAction::new(kind)),
        Err(_) => {
            tracing::warn!(action = name, "ignoring unknown extension command action");
            None
        }
    }
}

#[cfg(feature = "extensions")]
fn extension_command_info(
    spec: &loom_ext::abi::RichCommandSpec,
    has_completions: bool,
) -> CommandInfo {
    CommandInfo {
        name: spec.name.clone(),
        description: spec.description.clone().unwrap_or_default(),
        kind: CommandKind::Extension,
        source: None,
        argument_hint: spec.argument_hint.clone(),
        output_action: protocol_command_output_action(spec.output_mode),
        action: parse_extension_command_action(spec.action.as_deref()),
        hidden: spec.hidden,
        overrides_local: spec.overrides_local,
        aliases: Vec::new(),
        has_completions,
        keybinding_hint: spec.keybinding_hint.clone(),
    }
}

fn stateless_command_info(name: impl Into<String>, description: &str) -> CommandInfo {
    CommandInfo {
        name: name.into(),
        description: description.to_string(),
        kind: CommandKind::Extension,
        source: None,
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }
}

#[cfg(feature = "mcp")]
fn mcp_command_info() -> CommandInfo {
    CommandInfo {
        name: "mcp".to_string(),
        description: crate::mcp::MCP_COMMAND_DESCRIPTION.to_string(),
        kind: CommandKind::Extension,
        source: None,
        argument_hint: None,
        output_action: CommandOutputAction::Display,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }
}

fn template_command_info(template: &PromptTemplate) -> CommandInfo {
    CommandInfo {
        name: template.name.clone(),
        description: template.description.clone().unwrap_or_default(),
        kind: CommandKind::Template,
        source: None,
        argument_hint: None,
        output_action: CommandOutputAction::SubmitToModel,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }
}

/// Unified command catalog resolver and executor for [`RuntimeSession`].
pub struct CommandRegistry;

impl CommandRegistry {
    /// Resolve all effective commands (extensions, host specs/handlers,
    /// runtime MCP command, templates, and skills with collision-free aliases)
    /// plus structured diagnostics.
    ///
    /// Pass 1 claims all canonical command names across every tier (ASCII
    /// case-insensitively) so no alias can ever shadow any canonical command.
    /// Pass 2 assigns collision-free aliases in tier order (host `CommandSpec`
    /// aliases first, then skill bare `<name>` aliases).
    pub fn resolve(session: &RuntimeSession) -> ResolvedCommandCatalog {
        let resources = session.resource_snapshot.resources();
        Self::resolve_with_resources(session, &resources)
    }

    /// Resolve all effective commands against an explicit [`ResourceSet`]
    /// without mutating the live [`ResourceSnapshotHandle`].
    pub(crate) fn resolve_with_resources(
        session: &RuntimeSession,
        resources: &ResourceSet,
    ) -> ResolvedCommandCatalog {
        let mut commands = Vec::new();
        let mut diagnostics = Vec::new();
        let mut claimed = HashSet::new();
        let mut pending_spec_aliases: Vec<(usize, Vec<String>)> = Vec::new();
        let mut pending_skill_aliases: Vec<(usize, String)> = Vec::new();

        // Pass 1, Tier 1: Extension commands (reserved `skill:` prefix is rejected).
        #[cfg(feature = "extensions")]
        if let Some(composite) = &session.composite_host {
            for command in composite.contributions().commands() {
                let spec = command.spec();
                if is_reserved_skill_prefix(&spec.name) {
                    diagnostics.push(ResourceDiagnostic {
                        code: ResourceDiagnosticCode::Other,
                        severity: ResourceDiagnosticSeverity::Warning,
                        kind: Some(ResourceKind::Skill),
                        name: Some(spec.name.clone()),
                        path: PathBuf::from("<extension-command>"),
                        replaced_path: None,
                        message: format!(
                            "extension command `{}` uses reserved `skill:` prefix and was ignored",
                            spec.name
                        ),
                    });
                    continue;
                }
                if claimed.insert(spec.name.to_ascii_lowercase()) {
                    let has_completions = command.supports_completion() || spec.has_completions;
                    commands.push(extension_command_info(&spec, has_completions));
                }
            }
        }

        // Pass 1, Tier 2: Host CommandSpec canonical names (including ActionOnly).
        for spec in session.hook_config.command_specs.values() {
            let key = spec.descriptor.name.to_ascii_lowercase();
            if claimed.insert(key) {
                let mut descriptor = spec.descriptor.clone();
                let candidate_aliases = std::mem::take(&mut descriptor.aliases);
                let idx = commands.len();
                commands.push(descriptor);
                if !candidate_aliases.is_empty() {
                    pending_spec_aliases.push((idx, candidate_aliases));
                }
            }
        }

        // Pass 1, Tier 3: Legacy stateless host CommandHandler canonical names.
        for (name, handler) in &session.hook_config.command_handlers {
            if claimed.insert(name.to_ascii_lowercase()) {
                commands.push(stateless_command_info(name.clone(), handler.description()));
            }
        }

        // Pass 1, Tier 4: Runtime built-in `/mcp` command when MCP is configured and enabled.
        #[cfg(feature = "mcp")]
        if session.mcp.is_some()
            && session.hook_config.register_mcp_command
            && claimed.insert("mcp".to_string())
        {
            commands.push(mcp_command_info());
        }

        // Pass 1, Tier 5: Prompt templates canonical names.
        for template in &resources.templates {
            if claimed.insert(template.name.to_ascii_lowercase()) {
                commands.push(template_command_info(template));
            }
        }

        // Pass 1, Tier 6: Skills canonical `skill:<name>` names.
        if session.hook_config.skills_config.enabled {
            for skill in &resources.skills {
                if skill.disable_slash_command {
                    continue;
                }
                let canonical = format!("skill:{}", skill.name);
                if claimed.insert(canonical.to_ascii_lowercase()) {
                    let idx = commands.len();
                    commands.push(CommandInfo {
                        name: canonical,
                        description: skill.description.clone(),
                        kind: CommandKind::Skill,
                        source: Some(format!("skills/{}", skill.name)),
                        argument_hint: None,
                        output_action: CommandOutputAction::SubmitToModel,
                        action: None,
                        hidden: false,
                        overrides_local: false,
                        aliases: Vec::new(),
                        has_completions: false,
                        keybinding_hint: None,
                    });
                    pending_skill_aliases.push((idx, skill.name.clone()));
                }
            }
        }

        // Pass 2: Assign collision-free aliases (host specs first, then skills).
        for (idx, aliases) in pending_spec_aliases {
            for alias in aliases {
                if claimed.insert(alias.to_ascii_lowercase()) {
                    commands[idx].aliases.push(alias);
                }
            }
        }
        for (idx, bare_name) in pending_skill_aliases {
            if claimed.insert(bare_name.to_ascii_lowercase()) {
                commands[idx].aliases.push(bare_name);
            }
        }

        commands.sort_by(|left, right| left.name.cmp(&right.name));
        sort_diagnostics(&mut diagnostics);
        diagnostics.dedup();
        ResolvedCommandCatalog {
            commands,
            diagnostics,
        }
    }

    /// Resolve a command descriptor by canonical name or registered alias
    /// (ASCII case-insensitive).
    pub fn resolve_descriptor(session: &RuntimeSession, name: &str) -> Option<CommandInfo> {
        let catalog = Self::resolve(session);
        if let Some(skill_name) = strip_reserved_skill_prefix(name) {
            let canonical = format!("skill:{skill_name}");
            return catalog
                .commands
                .into_iter()
                .find(|cmd| cmd.name.eq_ignore_ascii_case(&canonical));
        }
        if let Some(found) = catalog
            .commands
            .iter()
            .find(|cmd| cmd.name.eq_ignore_ascii_case(name))
        {
            return Some(found.clone());
        }
        catalog.commands.into_iter().find(|cmd| {
            cmd.aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(name))
        })
    }

    /// Execute a command by canonical name or registered alias (ASCII
    /// case-insensitive), returning the structured [`CommandRunResult`] with
    /// canonical descriptor and effective [`CommandOutputAction`].
    pub async fn execute(
        session: &mut RuntimeSession,
        name: &str,
        args: &str,
    ) -> Result<CommandRunResult, LoomError> {
        Self::execute_with_cancel(session, name, args, CancellationToken::new()).await
    }

    /// Execute a command like [`Self::execute`], propagating `cancel` into
    /// extension and host command contexts.
    pub async fn execute_with_cancel(
        session: &mut RuntimeSession,
        name: &str,
        args: &str,
        cancel: CancellationToken,
    ) -> Result<CommandRunResult, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }

        // Explicit `skill:<name>` prefix always targets skills directly.
        if let Some(skill_name) = strip_reserved_skill_prefix(name) {
            return execute_skill_by_name(session, skill_name, args).await;
        }

        // Tier 1: Extension commands (ignoring reserved `skill:` commands).
        #[cfg(feature = "extensions")]
        if let Some(composite) = session.composite_host.clone() {
            let scope = session.main_scope();
            let scoped = composite.scoped_contributions_guarded(scope.clone());
            let matching = scoped
                .contributions()
                .commands()
                .find(|command| {
                    let cmd_name = command.spec().name;
                    !is_reserved_skill_prefix(&cmd_name) && cmd_name.eq_ignore_ascii_case(name)
                })
                .cloned();
            if let Some(command) = matching {
                let spec = command.spec();
                let descriptor = extension_command_info(
                    &spec,
                    command.supports_completion() || spec.has_completions,
                );
                let outcome = command
                    .execute(
                        args,
                        loom_ext::abi::CommandContext {
                            scope,
                            cancel: cancel.clone(),
                        },
                    )
                    .await?;
                let output_action = outcome
                    .output_mode
                    .map(protocol_command_output_action)
                    .unwrap_or(descriptor.output_action);
                return Ok(CommandRunResult::new(
                    outcome.output.unwrap_or_default(),
                    Some(descriptor),
                    output_action,
                ));
            }
        }

        // Tier 2: Host CommandSpec canonical entries.
        if let Some(spec) = session
            .hook_config
            .command_specs
            .values()
            .find(|spec| spec.descriptor.name.eq_ignore_ascii_case(name))
            .cloned()
        {
            let descriptor = Self::resolve_descriptor(session, &spec.descriptor.name)
                .unwrap_or_else(|| spec.descriptor.clone());
            return execute_host_spec(session, spec, descriptor, args, cancel).await;
        }

        // Tier 3: Stateless host CommandHandler canonical entries.
        if let Some((canonical_name, handler)) = session
            .hook_config
            .command_handlers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(key, handler)| (key.clone(), Arc::clone(handler)))
        {
            let descriptor = stateless_command_info(canonical_name, handler.description());
            let output = handler.handle(args).await?;
            return Ok(CommandRunResult::new(
                output,
                Some(descriptor),
                CommandOutputAction::Display,
            ));
        }

        // Tier 4: Runtime built-in `/mcp` command.
        #[cfg(feature = "mcp")]
        if name.eq_ignore_ascii_case("mcp")
            && session.mcp.is_some()
            && session.hook_config.register_mcp_command
        {
            let descriptor = mcp_command_info();
            let output = session.handle_mcp_command(args).await?.output;
            return Ok(CommandRunResult::new(
                output,
                Some(descriptor),
                CommandOutputAction::Display,
            ));
        }

        // Tier 5: Prompt templates.
        let resources = session.resource_snapshot.resources();
        if let Some(template) = resources
            .templates
            .iter()
            .find(|template| template.name.eq_ignore_ascii_case(name))
        {
            let descriptor = template_command_info(template);
            return Ok(CommandRunResult::new(
                template.render_args(args),
                Some(descriptor),
                CommandOutputAction::SubmitToModel,
            ));
        }

        // Tier 6: Registered collision-free aliases (host CommandSpec or skills).
        let catalog = Self::resolve(session);
        if let Some(canonical) = catalog.commands.into_iter().find(|cmd| {
            cmd.aliases
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(name))
        }) {
            if let Some(skill_name) = strip_reserved_skill_prefix(&canonical.name) {
                return execute_skill_by_name(session, skill_name, args).await;
            }
            if let Some(spec) = session
                .hook_config
                .command_specs
                .values()
                .find(|spec| spec.descriptor.name.eq_ignore_ascii_case(&canonical.name))
                .cloned()
            {
                return execute_host_spec(session, spec, canonical, args, cancel).await;
            }
        }

        Err(LoomError::new(
            ErrorKind::NotFound,
            format!("unknown command: {name}"),
        ))
    }
}

async fn execute_host_spec(
    session: &mut RuntimeSession,
    spec: CommandSpec,
    descriptor: CommandInfo,
    args: &str,
    cancel: CancellationToken,
) -> Result<CommandRunResult, LoomError> {
    match spec.execution {
        CommandExecution::Handler(handler) => {
            let mut ctx = CommandContext::new(session).with_cancel_token(cancel);
            let outcome = handler.handle(&mut ctx, args).await?;
            let output_action = outcome.output_action.unwrap_or(descriptor.output_action);
            Ok(CommandRunResult::new(
                outcome.output,
                Some(descriptor),
                output_action,
            ))
        }
        CommandExecution::ActionOnly => Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!("command `{}` is a client-side action", descriptor.name),
        )),
    }
}

async fn execute_skill_by_name(
    session: &RuntimeSession,
    skill_name: &str,
    args: &str,
) -> Result<CommandRunResult, LoomError> {
    if !session.hook_config.skills_config.enabled {
        return Err(LoomError::new(
            ErrorKind::NotFound,
            format!("unknown skill: {skill_name}"),
        ));
    }
    let resources = session.resource_snapshot.resources();
    match resources
        .skills
        .iter()
        .find(|skill| skill.name.eq_ignore_ascii_case(skill_name))
    {
        Some(skill) if !skill.disable_slash_command => {
            let canonical_name = format!("skill:{}", skill.name);
            let descriptor = CommandRegistry::resolve_descriptor(session, &canonical_name);
            let output = session.expand_skill_for_command(skill, args).await?;
            Ok(CommandRunResult::new(
                output,
                descriptor,
                CommandOutputAction::SubmitToModel,
            ))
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

impl RuntimeSession {
    /// Commands contributed by the composite extension host (excluding any
    /// command rejected for claiming the reserved `skill:` prefix).
    pub fn extension_commands(&self) -> Vec<CommandInfo> {
        #[cfg_attr(not(feature = "extensions"), allow(unused_mut))]
        let mut commands = Vec::new();
        #[cfg(feature = "extensions")]
        if let Some(composite) = &self.composite_host {
            for command in composite.contributions().commands() {
                let spec = command.spec();
                if is_reserved_skill_prefix(&spec.name) {
                    continue;
                }
                commands.push(extension_command_info(
                    &spec,
                    command.supports_completion() || spec.has_completions,
                ));
            }
        }
        commands
    }

    /// Diagnostics emitted by the command registry (for example extension
    /// commands rejected for using the reserved `skill:` prefix).
    pub(crate) fn command_registry_diagnostics(&self) -> Vec<ResourceDiagnostic> {
        CommandRegistry::resolve(self).diagnostics
    }

    /// Unified list of available commands (extensions, host specs/handlers,
    /// runtime MCP, templates, and skills with collision-free aliases).
    pub fn command_infos(&self) -> Vec<CommandInfo> {
        CommandRegistry::resolve(self).commands
    }

    /// Protocol command listing for `command/list` (identical to
    /// [`Self::command_infos`]).
    pub fn protocol_command_infos(&self) -> Vec<CommandInfo> {
        self.command_infos()
    }

    /// Look up a command descriptor by canonical name or registered alias.
    pub fn resolve_command_info(&self, name: &str) -> Option<CommandInfo> {
        CommandRegistry::resolve_descriptor(self, name)
    }

    /// Execute a command by canonical name or registered alias, returning the
    /// full [`CommandRunResult`] (output, canonical descriptor, and effective
    /// [`CommandOutputAction`]).
    pub async fn run_command_outcome(
        &mut self,
        name: &str,
        args: &str,
    ) -> Result<CommandRunResult, LoomError> {
        self.run_command_outcome_with_cancel(name, args, CancellationToken::new())
            .await
    }

    /// Execute a command like [`Self::run_command_outcome`], propagating
    /// `cancel` into the command context.
    pub async fn run_command_outcome_with_cancel(
        &mut self,
        name: &str,
        args: &str,
        cancel: CancellationToken,
    ) -> Result<CommandRunResult, LoomError> {
        if cancel.is_cancelled() {
            return Err(LoomError::cancel());
        }
        self.note_user_prompt();
        self.reload_extensions();
        let result = CommandRegistry::execute_with_cancel(self, name, args, cancel).await;
        let result = self.process_controls_keep_result(result).await;
        self.sync_commands_changed();
        result
    }

    /// Execute a command and return only its output text.
    pub async fn run_command(&mut self, name: &str, args: &str) -> Result<String, LoomError> {
        self.run_command_outcome(name, args)
            .await
            .map(|result| result.output)
    }

    /// Execute a command with a cancellation token and return only its output text.
    pub async fn run_command_with_cancel(
        &mut self,
        name: &str,
        args: &str,
        cancel: CancellationToken,
    ) -> Result<String, LoomError> {
        self.run_command_outcome_with_cancel(name, args, cancel)
            .await
            .map(|result| result.output)
    }

    /// Mark the command list as changed so the next [`Self::take_commands_changed`]
    /// returns `true`.
    pub fn mark_commands_changed(&mut self) {
        self.commands_changed = true;
    }

    /// Compare the current resolved command list against the last observed
    /// snapshot and set `commands_changed` when it changed.
    pub(crate) fn sync_commands_changed(&mut self) {
        let current = self.command_infos();
        if current != self.last_command_list {
            self.last_command_list = current;
            self.commands_changed = true;
        }
    }

    /// Drain the `commands_changed` flag (also synchronizing against the
    /// current command list so snapshot swaps or reloads are never missed).
    pub fn take_commands_changed(&mut self) -> bool {
        self.sync_commands_changed();
        std::mem::replace(&mut self.commands_changed, false)
    }

    /// Current structured MCP diagnostics; empty when MCP is disabled or unconfigured.
    pub fn mcp_diagnostics(&self) -> Vec<loom_protocol::DiagnosticEntry> {
        #[cfg(feature = "mcp")]
        {
            self.mcp
                .as_ref()
                .map(crate::mcp::McpManager::diagnostics)
                .unwrap_or_default()
        }
        #[cfg(not(feature = "mcp"))]
        {
            Vec::new()
        }
    }
}
