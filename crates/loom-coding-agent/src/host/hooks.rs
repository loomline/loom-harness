//! Coding-agent [`RuntimeHooks`] implementation for a runtime session.
//!
//! Hosts supply text, tools, prompt assembly, permission and compaction policy
//! through these seams; the runtime owns session persistence, turns, and
//! extension lifecycle. Every coding-agent behavior is wired through public
//! runtime seams rather than a parallel session stack.

use std::sync::Arc;

use async_trait::async_trait;
use loom_artifacts::BlobStore;
use loom_compaction::{CompactionHandler, CompactionRequest};
use loom_core::{
    HookRegistry, LoomError, Message, Middleware, MiddlewareContext, ModelRequest, ModelStream,
    Next, PermissionBroker, PermissionMode, Tool, ToolOrigin,
};
use loom_ext::abi::BackgroundWorkSummary;
use loom_providers::ModelCatalog;
use loom_resources::ResourceSet;
use loom_runtime::session::{
    BackgroundInputHook, ModelConfigValidator, PromptContext, ShutdownHook, ToolBuildContext,
};
use loom_runtime::{
    EnvKeys, MiddlewareLayer, MiddlewareSlot, PromptParts, RuntimeConfig, RuntimeHooks,
    ToolOverlayPolicy,
};

use crate::budget::{BudgetMiddleware, BudgetRequestContextHook, BudgetUsageHook};
use crate::builtin_policy::BuiltinKind;
use crate::compaction::CodingCompactionHandler;
use crate::config::{Config, ResolvedModel};
use crate::context_files::ContextPromptHook;
use crate::media::MediaMiddleware;
use crate::tools::{
    AskUserTool, DEFINE_SUBAGENT_TOOL_NAME, DefineSubagentTool, DelegateTool,
    LIST_SUBAGENTS_TOOL_NAME, ListSubagentsTool, SEND_MESSAGE_TOOL_NAME, STOP_SUBAGENT_TOOL_NAME,
    SendMessageTool, StopSubagentTool, TimeoutTool,
};

use super::commands::coding_command_specs;
use super::extension_policy::CodingExtensionLoadPolicy;
use super::rebuild::CodingRebuildHook;
use super::state::{CodingHostState, CodingSessionSwitchHook, UserInputSlot};

struct CodingHostToolPolicy {
    state: CodingHostState,
}

impl ToolOverlayPolicy for CodingHostToolPolicy {
    fn allow_external(&self, name: &str, _origin: &ToolOrigin) -> bool {
        crate::builtin_policy::allows_external_registration(BuiltinKind::Tool, name)
    }

    fn is_disabled(&self, name: &str) -> bool {
        if self.state.disabled_builtins().is_tool(name) {
            return true;
        }
        if let Some(profile) = self.state.profile() {
            if profile.disallowed_tools.iter().any(|t| t == name) {
                return true;
            }
            if let Some(allowed) = &profile.tools
                && !allowed.iter().any(|t| t == name)
            {
                return true;
            }
        }
        false
    }
}

fn profile_allows_tool(profile: &loom_subagent::SubagentDefinition, tool: &dyn Tool) -> bool {
    let name = tool.name();
    if profile.disallowed_tools.iter().any(|t| t == name) {
        return false;
    }
    if let Some(allowed) = &profile.tools
        && !allowed.iter().any(|t| t == name)
    {
        return false;
    }
    if profile.read_only && !tool.annotations().read_only_hint && !tool.is_read_only() {
        return false;
    }
    true
}

struct DynamicMediaMiddleware {
    state: CodingHostState,
    store: Arc<dyn BlobStore>,
}

#[async_trait]
impl Middleware for DynamicMediaMiddleware {
    async fn model_call(
        &self,
        ctx: &MiddlewareContext<'_>,
        request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        let capabilities = self.state.media_capabilities();
        let media = MediaMiddleware::new(Arc::clone(&self.store), capabilities);
        <MediaMiddleware as Middleware>::model_call(&media, ctx, request, next).await
    }
}

struct DynamicCompactionHandler {
    state: CodingHostState,
}

#[async_trait]
impl CompactionHandler for DynamicCompactionHandler {
    async fn compact(
        &self,
        request: CompactionRequest<'_>,
    ) -> Result<Option<Vec<Message>>, LoomError> {
        let config = self.state.config();
        let resolved = self.state.resolved();
        let provider = self.state.provider_or_deferred();
        let compaction_config = crate::config::compaction_config(&resolved, &config);
        let summarizer = self.state.services().summarizer(
            provider,
            &resolved,
            self.state.budget(),
            None,
            Some(config.retry.resolved()),
        );
        let handler = CodingCompactionHandler::new(
            self.state.store(),
            self.state.session_id(),
            compaction_config,
            summarizer,
        )
        .with_middlewares(self.state.middleware_registry())
        .with_hooks(self.state.hook_registry());
        handler.compact(request).await
    }

    fn should_compact_threshold(&self, estimated_tokens: usize) -> bool {
        let config = self.state.config();
        let resolved = self.state.resolved();
        let compaction_config = crate::config::compaction_config(&resolved, &config);
        let store = self.state.store();
        let session_id = self.state.session_id();
        let Ok(session) = store.load(&session_id) else {
            return true;
        };
        loom_runtime::session::compaction::should_compact_for_threshold(
            &session,
            &compaction_config,
            estimated_tokens,
        )
        .unwrap_or(true)
    }
}

struct CodingBackgroundInputHook {
    state: CodingHostState,
}

impl BackgroundInputHook for CodingBackgroundInputHook {
    fn before_user_turn(&self) {
        let notifications = self.state.notifications();
        notifications.clear_wake_inputs();
        notifications.reset_wake_turns();
    }

    fn before_wake_turn(&self, input: &loom_core::AgentInput) {
        self.state.notifications().begin_wake_turn(input);
    }

    fn on_steered(&self, message: &Message) {
        if loom_session::is_subagent_notification_message(message) {
            self.state.notifications().release_steered(message);
        }
    }

    fn summary(&self) -> BackgroundWorkSummary {
        let task_registry = self.state.task_registry();
        let session_id = self.state.session_id();
        BackgroundWorkSummary {
            active: self.state.subagent().background_active_count()
                + task_registry.active_count(&session_id),
            queued: self.state.notifications().pending_wake_count()
                + task_registry.pending_wake_count(&session_id),
        }
    }

    fn summary_for_session(&self, session_id: &str) -> BackgroundWorkSummary {
        if session_id != self.state.session_id() {
            return BackgroundWorkSummary::default();
        }
        self.summary()
    }

    fn take_wake_inputs(&self, session_id: &str) -> Vec<loom_app_server::WakeInput> {
        if session_id != self.state.session_id() {
            return Vec::new();
        }
        self.state.notifications().take_wake_inputs()
    }

    fn set_wake_notifier(&self, notifier: Option<Arc<dyn Fn() + Send + Sync>>) {
        self.state.notifications().set_waker(notifier);
    }

    fn on_branch_changed(&self, session_id: &str, new_head: Option<&str>) {
        let subagent = self.state.subagent();
        for descendant_id in subagent.collect_descendants(session_id) {
            subagent.cancel_child_tasks(&descendant_id);
        }
        if new_head.is_none() {
            let task_registry = self.state.task_registry();
            task_registry.cancel_branch_sync(session_id);
            if let Some(task_notifications) = task_registry.notifications() {
                task_notifications.clear_wake_inputs(session_id);
            }
        }
    }

    fn shutdown(&self) {
        self.state.notifications().clear_wake_inputs();
        if let Some(task_notifications) = self.state.task_registry().notifications() {
            task_notifications.clear_wake_inputs(&self.state.session_id());
        }
    }
}

struct CodingShutdownHook {
    state: CodingHostState,
}

impl ShutdownHook for CodingShutdownHook {
    fn shutdown(&self) {
        self.state.cancel_skills_watcher();
        let session_id = self.state.session_id();
        self.state.task_registry().cancel_branch_sync(&session_id);
        if let Some(task_notifications) = self.state.task_registry().notifications() {
            task_notifications.clear_wake_inputs(&session_id);
        }
        self.state.subagent().shutdown();
    }
}

/// Validates candidate subagent configuration on construction, model switches,
/// and extension reloads.
pub struct CodingSubagentValidator {
    state: CodingHostState,
}

impl CodingSubagentValidator {
    pub fn new(state: CodingHostState) -> Self {
        Self { state }
    }
}

impl ModelConfigValidator for CodingSubagentValidator {
    fn validate(
        &self,
        config: &RuntimeConfig,
        catalog: &ModelCatalog,
        resolved: &ResolvedModel,
    ) -> Result<(), LoomError> {
        let coding_config = super::state::coding_config_from_runtime(&self.state.config(), config);
        crate::config::validate_subagent_config(&coding_config, catalog, &resolved.provider)
    }
}

fn delegate_description_for(
    state: &CodingHostState,
    config: &Config,
    context: &ToolBuildContext<'_>,
) -> Option<String> {
    let mut candidate = state.subagent().snapshot()?;
    candidate.config = super::state::coding_config_from_runtime(config, context.config);
    candidate.provider_name = context.resolved.provider.clone();
    candidate.model = context.resolved.model.clone();
    candidate.params = context.resolved.params.clone();
    candidate.model_info = Some(context.resolved.info.clone());
    candidate.resources_snapshot = context.resource_snapshot.clone();
    candidate.extension_definitions = state.merged_extension_definitions_from(
        context.candidate_package_subagents,
        context.extension_contributions,
        context.composite_host,
    );
    let catalog = match &candidate.services {
        Some(services) => services.build_model_catalog(&candidate.config),
        None => crate::config::build_catalog(&candidate.config),
    };
    let report = crate::config::discover_coding_subagents(
        state.workspace(),
        Some(state.config_dir()),
        &candidate.config,
        &catalog,
        &candidate.provider_name,
        &candidate.extension_definitions,
    )
    .ok()?;
    let defs: Vec<String> = report
        .registry
        .iter_loaded()
        .filter(|loaded| loaded.is_runnable_subagent())
        .map(|loaded| {
            let desc = loaded.definition.description.trim();
            if desc.is_empty() {
                loaded.definition.name.clone()
            } else {
                format!("{}: {desc}", loaded.definition.name)
            }
        })
        .collect();
    let list = if defs.is_empty() {
        "none".to_string()
    } else {
        defs.join("\n")
    };
    Some(format!(
        "Delegate a bounded task to a fresh subagent.\nAvailable subagent definitions:\n{list}\nSet worktree=true to isolate writes in a git worktree."
    ))
}

fn base_tools(
    state: &CodingHostState,
    config: &Config,
    context: &ToolBuildContext<'_>,
    user_input_slot: &UserInputSlot,
    delegate_description: Option<String>,
) -> Vec<Arc<dyn Tool>> {
    let disabled = config.disabled_builtins();
    let task_registry = Arc::clone(state.task_registry());
    let session_id_slot = state.session_id_shared();
    let tools_config = state.execution_backends().tools;
    let shell_backend = tools_config
        .shell_backend
        .clone()
        .unwrap_or_else(|| Arc::new(loom_tools::LocalShellBackend::new()));
    let mut tools: Vec<Arc<dyn Tool>> =
        crate::tools::base_builtin_tools_with_config(state.workspace().to_path_buf(), tools_config)
            .into_iter()
            .map(|tool| {
                if tool.name() == "bash" {
                    Arc::new(crate::tasks::BackgroundBashTool::with_shell_backend(
                        state.workspace().to_path_buf(),
                        Arc::clone(&shell_backend),
                        Arc::clone(&task_registry),
                        Arc::clone(&session_id_slot),
                    )) as Arc<dyn Tool>
                } else {
                    tool
                }
            })
            .collect();
    if !disabled.is_tool(loom_tasks::TASK_OUTPUT_TOOL_NAME) {
        tools.push(Arc::new(
            loom_tasks::TaskOutputTool::new(Arc::clone(&task_registry), "")
                .with_session_id_slot(Arc::clone(&session_id_slot))
                .with_scope(loom_core::ToolScope::All),
        ));
    }
    if !disabled.is_tool(loom_tasks::TASK_INPUT_TOOL_NAME) {
        tools.push(Arc::new(
            loom_tasks::TaskInputTool::new(Arc::clone(&task_registry), "")
                .with_session_id_slot(Arc::clone(&session_id_slot))
                .with_scope(loom_core::ToolScope::All),
        ));
    }
    if !disabled.is_tool(loom_tasks::TASK_STOP_TOOL_NAME) {
        tools.push(Arc::new(
            loom_tasks::TaskStopTool::new(Arc::clone(&task_registry), "")
                .with_session_id_slot(Arc::clone(&session_id_slot))
                .with_scope(loom_core::ToolScope::All),
        ));
    }
    if !disabled.is_tool(loom_tasks::TASK_LIST_TOOL_NAME) {
        tools.push(Arc::new(
            loom_tasks::TaskListTool::new(task_registry, "")
                .with_session_id_slot(session_id_slot)
                .with_scope(loom_core::ToolScope::All),
        ));
    }
    if !disabled.is_tool("ask_user") {
        tools.push(Arc::new(AskUserTool::new(user_input_slot.clone())));
    }
    let subagent = state.subagent().clone();
    let subagent_tool_host: Arc<dyn loom_subagent::SubagentToolHost> = Arc::new(subagent.clone());
    if !disabled.is_tool("delegate") {
        let mut delegate = DelegateTool::new(subagent);
        if let Some(description) = delegate_description {
            delegate = delegate.with_description(description);
        }
        tools.push(Arc::new(delegate));
    }
    if !disabled.is_tool(SEND_MESSAGE_TOOL_NAME) {
        tools.push(Arc::new(SendMessageTool::new(Arc::clone(
            &subagent_tool_host,
        ))));
    }
    if !disabled.is_tool(STOP_SUBAGENT_TOOL_NAME) {
        tools.push(Arc::new(StopSubagentTool::new(Arc::clone(
            &subagent_tool_host,
        ))));
    }
    if !disabled.is_tool(LIST_SUBAGENTS_TOOL_NAME) {
        tools.push(Arc::new(ListSubagentsTool::new(Arc::clone(
            &subagent_tool_host,
        ))));
    }
    if !disabled.is_tool(DEFINE_SUBAGENT_TOOL_NAME) {
        tools.push(Arc::new(DefineSubagentTool::new(subagent_tool_host)));
    }
    if context.skills_config.enabled
        && !disabled.is_tool("skill")
        && context.resources.has_model_invocable_skills()
    {
        tools.push(Arc::new(loom_runtime::build_skill_tool_from_handle(
            context.resource_snapshot.clone(),
            context.skills_config,
            Arc::clone(context.skill_load_cache),
            context.skill_body_reader.cloned(),
        )));
    }
    if config.tools.default_timeout_ms.is_some() || !config.tools.timeouts.is_empty() {
        tools = tools
            .into_iter()
            .map(|tool| {
                let timeout = config.tools.resolve_timeout(tool.name());
                Arc::new(TimeoutTool::new(tool, timeout)) as Arc<dyn Tool>
            })
            .collect();
    }
    if let Some(profile) = state.profile() {
        tools.retain(|tool| profile_allows_tool(&profile, tool.as_ref()));
    }
    tools
}

pub(crate) fn coding_tool_groups(config: &Config) -> Vec<loom_core::ToolGroup> {
    let disabled = config.disabled_builtins();
    let mut groups = crate::session_build::builtin_groups(&config.tools);
    for group in &mut groups {
        group.tools.retain(|name| !disabled.is_tool(name));
    }
    groups.retain(|group| !group.tools.is_empty());
    groups
}

pub(crate) fn build_runtime_hooks(
    state: &CodingHostState,
    config: &Config,
    permission_broker: Option<Arc<dyn PermissionBroker>>,
    base_resources: &ResourceSet,
    session_options: &crate::session::SessionOptions,
) -> Result<RuntimeHooks, LoomError> {
    let disabled = config.disabled_builtins();
    let user_input_slot = state.user_input_slot();
    let groups = coding_tool_groups(config);

    let prompt_config_dir = state.config_dir().to_path_buf();
    let workspace = state.workspace().to_path_buf();

    let mut hooks = RuntimeHooks::new();
    if config.permissions.readonly_shell.unwrap_or(true) {
        hooks = hooks.with_readonly_shell_classifier(loom_policy::ReadOnlyShellPolicy::default());
    }
    let policy_state = state.clone();
    hooks.lifecycle.provider_policy =
        Some(Arc::new(move |resolved: &crate::config::ResolvedModel| {
            policy_state
                .config()
                .disabled_builtins()
                .ensure_provider_enabled(&resolved.provider)
        }));
    let provider_state = state.clone();
    let provider_slot = user_input_slot.clone();
    hooks.tools.base_tools_provider = Some(Arc::new(move |context: &ToolBuildContext<'_>| {
        let live_config = provider_state.config();
        let description = delegate_description_for(&provider_state, &live_config, context);
        base_tools(
            &provider_state,
            &live_config,
            context,
            &provider_slot,
            description,
        )
    }));
    hooks.tools.groups = groups;
    hooks = hooks.with_context_tools(loom_runtime::ContextToolsConfig::enabled());
    hooks.tools.policy = Arc::new(CodingHostToolPolicy {
        state: state.clone(),
    });
    let assembler_config_dir = prompt_config_dir.clone();
    let skills_metadata_max_bytes = config.resolved_skills_metadata_max_bytes();
    let prompt_state = state.clone();
    config.validate_resources()?;
    hooks = hooks.with_skills_config(config.skills_runtime_config());
    hooks.prompt.skills_metadata_max_bytes = Some(skills_metadata_max_bytes);
    hooks.prompt.prompt_assembler = Some(Arc::new(move |context: &PromptContext<'_>| {
        let live_trust = prompt_state.config().trust_project;
        let mut prompt = crate::prompt::system_prompt_for_with_trust_and_config_dir_and_skills_body(
            context.workspace,
            context.tools,
            live_trust,
            &assembler_config_dir,
            context.skills_metadata_body,
        );
        if let Some(profile) = prompt_state.profile() {
            if profile.exclude_default_components {
                prompt.sections.clear();
            } else if profile.inject_context_files == Some(false) {
                prompt.sections.retain(|s| s.id != "context");
            }
            if let Some(body) = profile
                .prompt
                .as_deref()
                .map(str::trim)
                .filter(|body| !body.is_empty())
            {
                prompt.sections.push(loom_core::PromptSection::new(
                    "profile_definition",
                    "Profile Definition",
                    body,
                ));
            }
        }
        PromptParts {
            extra: prompt.sections,
            ..PromptParts::default()
        }
    }));
    let mut hook_registry = HookRegistry::new();
    if !disabled.is_hook("context") {
        hook_registry.add(Arc::new(DynamicContextPromptHook {
            state: state.clone(),
            workspace,
            user_config_dir: prompt_config_dir.clone(),
        }));
    }
    hooks.hooks = hook_registry;

    let blob_store = state.services().blob_store();
    hooks.middlewares.push(MiddlewareLayer::new(
        MiddlewareSlot::Media,
        "media",
        Arc::new(DynamicMediaMiddleware {
            state: state.clone(),
            store: blob_store,
        }),
    ));
    if let Some(budget) = state.budget() {
        hooks
            .hooks
            .add(Arc::new(BudgetUsageHook::new(budget.clone())));
        if !disabled.is_middleware("budget") {
            hooks
                .hooks
                .add(Arc::new(BudgetRequestContextHook::new(budget.clone())));
        }
        hooks.middlewares.push(MiddlewareLayer::new(
            MiddlewareSlot::Budget,
            "budget",
            Arc::new(BudgetMiddleware::new(budget)),
        ));
    }
    hooks.context.compaction_handler = Some(Arc::new(DynamicCompactionHandler {
        state: state.clone(),
    }));
    hooks.permissions.broker = permission_broker;
    hooks.permissions.default_mode = Some(PermissionMode::DEFAULT.to_string());
    hooks.permissions.protected_paths =
        crate::permission::coding_protected_paths(Some(&prompt_config_dir));
    hooks = hooks.with_permission_overlay(Arc::new(ChildWorktreePermissionOverlay {
        state: state.clone(),
        config_dir: prompt_config_dir.clone(),
    }));
    for overlay in &session_options.permission_overlays {
        hooks = hooks.add_permission_overlay(Arc::clone(overlay));
    }
    for wrapper in &session_options.approval_recorder_wrappers {
        hooks = hooks.add_approval_recorder_wrapper(Arc::clone(wrapper));
    }
    hooks = hooks
        .with_mcp_command(false)
        .with_command_specs(coding_command_specs(state, &disabled))
        .add_command_specs(session_options.extra_commands.clone());
    for provider in &session_options.extra_ui_descriptors {
        hooks = hooks.add_host_ui_descriptors(Arc::clone(provider));
    }
    hooks.lifecycle.env_keys = Some(
        EnvKeys::new("LOOM_MODEL", "LOOM_PROVIDER", "LOOM_BASE_URL")
            .with_provider_base_url("anthropic", "ANTHROPIC_BASE_URL"),
    );
    hooks.lifecycle.background_input_hook = Some(Arc::new(CodingBackgroundInputHook {
        state: state.clone(),
    }));
    hooks.lifecycle.model_config_validator =
        Some(Arc::new(CodingSubagentValidator::new(state.clone())));
    hooks.lifecycle.extension_load_policy =
        Some(Arc::new(CodingExtensionLoadPolicy::new(state.clone())));
    hooks.context.summarizer_budget = state.budget();
    hooks.lifecycle.session_switch_hook =
        Some(Arc::new(CodingSessionSwitchHook::new(state.clone())));
    hooks
        .lifecycle
        .rebuild_hooks
        .push(Arc::new(CodingRebuildHook::new(state.clone())));
    hooks = hooks.with_shutdown_hook(Arc::new(CodingShutdownHook {
        state: state.clone(),
    }));
    for hook in &session_options.shutdown_hooks {
        hooks = hooks.add_shutdown_hook(Arc::clone(hook));
    }
    for hook in &session_options.async_shutdown_hooks {
        hooks = hooks.add_async_shutdown_hook(Arc::clone(hook));
    }
    hooks.tools.capability_tools = crate::builtins::capability_tool_names(base_resources);
    hooks.prompt.resource_filters = crate::config::resource_filters(config)?;
    let resource_state = state.clone();
    hooks.prompt.resource_policy = Some(Arc::new(move |resources: &mut ResourceSet| {
        crate::builtin_policy::apply_resource_policy(resources, &resource_state.config());
    }));
    let meta_state = state.clone();
    hooks = hooks.with_scope_metadata_provider(move || {
        let mut metadata = std::collections::BTreeMap::new();
        metadata.insert(
            "plan_mode".to_string(),
            serde_json::Value::Bool(meta_state.plan().is_active()),
        );
        metadata
    });
    Ok(hooks)
}

/// Reads `trust_project` from live [`CodingHostState`] so in-session `/trust`
/// toggles take effect immediately on the next prompt build.
struct DynamicContextPromptHook {
    state: CodingHostState,
    workspace: std::path::PathBuf,
    user_config_dir: std::path::PathBuf,
}

#[async_trait]
impl loom_core::Hook for DynamicContextPromptHook {
    async fn on_system_prompt(
        &self,
        ctx: &loom_core::ReadonlyContext,
        sections: &mut Vec<loom_core::PromptSection>,
    ) -> Result<(), LoomError> {
        let trusted = self.state.config().trust_project;
        let profile = self.state.profile();
        let exclude_default_components = profile
            .as_ref()
            .is_some_and(|p| p.exclude_default_components);
        let inject_context_files = profile
            .as_ref()
            .and_then(|p| p.inject_context_files)
            .unwrap_or(!exclude_default_components);
        ContextPromptHook::new(&self.workspace, &self.user_config_dir)
            .with_trust_project(trusted)
            .with_inject_context_files(inject_context_files)
            .with_exclude_default_components(exclude_default_components)
            .on_system_prompt(ctx, sections)
            .await
    }
}

/// Exempts owned non-running child worktrees (`.loom/worktrees/<child_id>`)
/// from `.loom/**` protection for the owning parent, and blocks concurrent
/// parent writes while the child is `ChildState::Running`.
struct ChildWorktreePermissionOverlay {
    state: CodingHostState,
    config_dir: std::path::PathBuf,
}

impl loom_runtime::PermissionOverlay for ChildWorktreePermissionOverlay {
    fn overlay(
        &self,
        request: &loom_core::PermissionRequest,
        base: loom_core::PermissionDecision,
        _base_has_matching_rule: bool,
    ) -> loom_core::PermissionDecision {
        let ws = self.state.workspace();
        let hook = self
            .state
            .subagent()
            .child_worktree_access_hook(self.state.session_id());
        match crate::permission::check_child_worktree_access(Some(ws), Some(&hook), request) {
            crate::permission::ChildWorktreeAccess::ConflictRunning { child_session_id } => {
                crate::permission::worktree_conflict_denial(&child_session_id)
            }
            crate::permission::ChildWorktreeAccess::Allowed { .. } => {
                let protected = crate::permission::coding_protected_paths(Some(&self.config_dir));
                let (mode, rules) = match self.state.live_permission_source() {
                    Some(source) => (source.mode(), source.rules()),
                    None => (self.state.permission_mode(), self.state.permission_rules()),
                };
                crate::permission::evaluate_protected_without_loom(
                    &mode,
                    &rules,
                    Some(ws),
                    &protected,
                    request,
                    false,
                )
            }
            crate::permission::ChildWorktreeAccess::NotOwned => base,
        }
    }
}
