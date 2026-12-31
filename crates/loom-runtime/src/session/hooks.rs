//! Host seams supplied to a [`RuntimeSession`](super::RuntimeSession).
//!
//! Hosts own text, tools, prompt assembly, permission and compaction policy;
//! the runtime owns persistence, ordering, and the agent loop.
//!
//! Fields are grouped by domain in [`super::hook_groups`] with zero
//! single-vs-Vec duplication and zero overlap with
//! [`SessionOptions`](crate::SessionOptions).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_compaction::CompactionHandler;
use loom_core::{
    Hook, HookRegistry, LoomError, Middleware, PermissionBroker, PromptSection, RequestProjector,
    Tool, ToolDefinition, ToolGroup,
};
use loom_protocol::results::CommandInfo;
use loom_resources::{
    ResourceFilterSet, ResourceSet, ResourceSnapshotHandle, SkillBodyReader, SkillIndexRenderer,
    SkillLoadCache,
};
use loom_session::{MicroCompactionConfig, SessionStore};
use loom_subagent::RolloutBudget;

use crate::catalog::{EnvKeys, ResolvedModel};
use crate::config::RuntimeConfig;
use crate::context::{
    ClockFn, ErrorEvidenceConfig, FailureLoopConfig, ProvenanceFormatter, S3BudgetConfig,
};
use crate::context_files::ContextFilePolicy;
use crate::extensions::ResourcePolicyFn;
#[cfg(feature = "extensions")]
use crate::extensions::RuntimeExtensionController;
use crate::middleware::{MiddlewareLayer, MiddlewareSlot};
use crate::model_rewrite::ModelRewritePolicy;
use crate::permission::PermissionOverlay;
use crate::prompt::PromptParts;
use crate::tools::{ContextToolsConfig, HandleAccessPolicy, ToolOverlayPolicy, ToolSearchIndex};

use super::commands::CommandSpec;
#[cfg(feature = "app-server")]
use super::contributors::ApprovalRecorderWrapper;
use super::contributors::{AsyncShutdownHook, SessionContributor};
pub use super::hook_groups::{
    ContextHooks, LifecycleHooks, PermissionHooks, PromptAndSkillsHooks, ToolHooks,
    UiAndCommandHooks,
};
use super::seams::{
    BackgroundInputHook, ExtensionLoadPolicy, ModelConfigValidator, RebuildHook, SessionSwitchHook,
    ShutdownHook,
};
use super::skills::SkillsRuntimeConfig;

/// Host-visible inputs to prompt assembly, evaluated on initial build and on
/// every agent rebuild (model switch, extension reload).
pub struct PromptContext<'a> {
    pub workspace: &'a Path,
    pub config: &'a RuntimeConfig,
    pub resources: &'a ResourceSet,
    pub context: &'a [PromptSection],
    pub tools: &'a [ToolDefinition],
    pub skills_config: &'a SkillsRuntimeConfig,
    /// Pre-rendered S0 skill metadata index body (`Some(...)` only when skills
    /// are enabled, a `"skill"` tool is registered in the effective toolkit,
    /// and the configured [`SkillIndexRenderer`] produces a non-empty body).
    pub skills_metadata_body: Option<&'a str>,
}

/// Callback producing host prompt parts from the current session state.
pub type PromptAssembler = Arc<dyn Fn(&PromptContext<'_>) -> PromptParts + Send + Sync>;

/// Host-visible inputs available while rebuilding base tools.
pub struct ToolBuildContext<'a> {
    pub resources: &'a ResourceSet,
    pub resource_snapshot: &'a ResourceSnapshotHandle,
    pub config: &'a RuntimeConfig,
    pub resolved: &'a ResolvedModel,
    pub store: &'a Arc<dyn SessionStore>,
    pub skills_config: &'a SkillsRuntimeConfig,
    pub skill_load_cache: &'a Arc<dyn SkillLoadCache>,
    pub skill_body_reader: Option<&'a Arc<dyn SkillBodyReader>>,
    #[cfg(feature = "extensions")]
    pub extension_controller: Option<&'a Arc<RuntimeExtensionController>>,
    #[cfg(feature = "extensions")]
    pub composite_host: Option<&'a Arc<loom_ext_host::CompositeExtensionHost>>,
    /// Active or candidate staged extension contributions for this rebuild.
    #[cfg(feature = "extensions")]
    pub extension_contributions: Option<&'a loom_ext::abi::ExtensionContributionSet>,
    /// Candidate package-discovered subagent definitions during pre-commit
    /// extension reload preparation (`None` on non-reload rebuilds).
    pub candidate_package_subagents: Option<&'a [loom_subagent::SubagentDefinition]>,
}

/// Callback producing base tools from candidate session state on every rebuild.
pub type BaseToolsProvider = Arc<dyn Fn(&ToolBuildContext<'_>) -> Vec<Arc<dyn Tool>> + Send + Sync>;

/// Host eligibility check for a resolved model whose provider is not supplied
/// by an extension provider.
pub type ProviderPolicy = Arc<dyn Fn(&ResolvedModel) -> Result<(), LoomError> + Send + Sync>;

/// Host callback supplying extra metadata entries merged into
/// [`loom_ext::abi::AbiExecutionScope::host`].
pub type ScopeMetadataProvider = Arc<dyn Fn() -> BTreeMap<String, serde_json::Value> + Send + Sync>;

/// Host callback supplying extra UI descriptors merged with extension-owned UI
/// descriptors for `ui_descriptor_state`.
pub type HostUiDescriptorsProvider = Arc<
    dyn Fn() -> (
            Vec<loom_ui_contract::UiDescriptor>,
            Vec<loom_ui_contract::UiRenderDescriptor>,
        ) + Send
        + Sync,
>;

/// Host-provided command handler reachable through
/// [`RuntimeSession::run_command`](super::RuntimeSession::run_command).
#[async_trait]
pub trait CommandHandler: Send + Sync {
    fn description(&self) -> &str {
        ""
    }

    async fn handle(&self, args: &str) -> Result<String, LoomError>;
}

/// Adapter turning a boxed-future closure into a [`CommandHandler`].
pub struct CommandHandlerFn<F>(pub F);

impl<F> CommandHandlerFn<F> {
    pub fn new(handler: F) -> Self {
        Self(handler)
    }
}

#[async_trait]
impl<F> CommandHandler for CommandHandlerFn<F>
where
    F: for<'a> Fn(&'a str) -> BoxFuture<'a, Result<String, LoomError>> + Send + Sync,
{
    async fn handle(&self, args: &str) -> Result<String, LoomError> {
        (self.0)(args).await
    }
}

/// Host-supplied construction and rebuild seams for a runtime session.
///
/// Cross-struct host configuration (`extension_features`,
/// `custom_permission_modes`, `grant_store`, `context_report_observer`,
/// `response_observer`) lives exclusively on
/// [`SessionOptions`](crate::SessionOptions).
#[derive(Clone, Default)]
pub struct RuntimeHooks {
    pub tools: ToolHooks,
    pub prompt: PromptAndSkillsHooks,
    pub hooks: HookRegistry,
    pub middlewares: Vec<MiddlewareLayer>,
    pub permissions: PermissionHooks,
    pub context: ContextHooks,
    pub lifecycle: LifecycleHooks,
    pub ui: UiAndCommandHooks,
}

impl RuntimeHooks {
    pub fn new() -> Self {
        Self::default()
    }

    // --- Tools ---

    pub fn with_base_tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.tools.base_tools = tools.into_iter().collect();
        self
    }

    pub fn with_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.tools.base_tools.push(tool);
        self
    }

    pub fn with_base_tools_provider<F>(mut self, provider: F) -> Self
    where
        F: Fn(&ToolBuildContext<'_>) -> Vec<Arc<dyn Tool>> + Send + Sync + 'static,
    {
        self.tools.base_tools_provider = Some(Arc::new(provider));
        self
    }

    pub fn with_tool_groups(mut self, groups: impl IntoIterator<Item = ToolGroup>) -> Self {
        self.tools.groups = groups.into_iter().collect();
        self
    }

    pub fn with_tool_policy(mut self, policy: Arc<dyn ToolOverlayPolicy>) -> Self {
        self.tools.policy = policy;
        self
    }

    pub fn with_capability_tools<I, S>(mut self, tools: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.tools.capability_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_capability_tool(mut self, tool: impl Into<String>) -> Self {
        self.tools.capability_tools.push(tool.into());
        self
    }

    pub fn with_context_tools(mut self, config: ContextToolsConfig) -> Self {
        self.tools.context_tools = config;
        self
    }

    pub fn with_context_read(mut self, enabled: bool) -> Self {
        self.tools.context_tools.enable_context_read = enabled;
        self
    }

    pub fn with_context_search(mut self, enabled: bool) -> Self {
        self.tools.context_tools.enable_context_search = enabled;
        self
    }

    pub fn with_handle_access_policy(mut self, policy: HandleAccessPolicy) -> Self {
        self.tools.context_tools.handle_access_policy = Some(policy);
        self
    }

    pub fn with_tool_search_index(mut self, index: Arc<dyn ToolSearchIndex>) -> Self {
        self.tools.search_index = Some(index);
        self
    }

    // --- Prompt, resources, and skills ---

    pub fn with_prompt_parts(mut self, parts: PromptParts) -> Self {
        self.prompt.prompt_parts = parts;
        self
    }

    pub fn with_prompt_assembler<F>(mut self, assembler: F) -> Self
    where
        F: Fn(&PromptContext<'_>) -> PromptParts + Send + Sync + 'static,
    {
        self.prompt.prompt_assembler = Some(Arc::new(assembler));
        self
    }

    pub fn with_context_files(mut self, policy: ContextFilePolicy) -> Self {
        self.prompt.context_files = policy;
        self
    }

    pub fn with_resource_filters(mut self, filters: ResourceFilterSet) -> Self {
        self.prompt.resource_filters = filters;
        self
    }

    pub fn with_resource_policy(mut self, policy: ResourcePolicyFn) -> Self {
        self.prompt.resource_policy = Some(policy);
        self
    }

    pub fn with_skills_metadata_max_bytes(mut self, max_bytes: Option<usize>) -> Self {
        self.prompt.skills_metadata_max_bytes = Some(max_bytes);
        self
    }

    pub fn with_skills_config(mut self, config: SkillsRuntimeConfig) -> Self {
        self.prompt.skills_config = config;
        self
    }

    pub fn without_skills(mut self) -> Self {
        self.prompt.skills_config = SkillsRuntimeConfig::disabled();
        self
    }

    pub fn with_skill_index_renderer(mut self, renderer: Arc<dyn SkillIndexRenderer>) -> Self {
        self.prompt.skill_index_renderer = Some(renderer);
        self
    }

    pub fn with_skill_body_reader(mut self, reader: Arc<dyn SkillBodyReader>) -> Self {
        self.prompt.skill_body_reader = Some(reader);
        self
    }

    pub fn with_skill_load_cache(mut self, cache: Arc<dyn SkillLoadCache>) -> Self {
        self.prompt.skill_load_cache = Some(cache);
        self
    }

    // --- Hooks and middlewares ---

    pub fn with_hooks(mut self, hooks: HookRegistry) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn with_hook(mut self, hook: Arc<dyn Hook>) -> Self {
        self.hooks.add(hook);
        self
    }

    pub fn with_middlewares(mut self, middlewares: Vec<MiddlewareLayer>) -> Self {
        self.middlewares = middlewares;
        self
    }

    pub fn with_middleware(mut self, layer: MiddlewareLayer) -> Self {
        self.middlewares.push(layer);
        self
    }

    /// Appends a middleware into [`MiddlewareSlot::Extension`] using an
    /// `extra:<index>` layer name so reporting and disable rules remain stable.
    pub fn with_extra_middleware(mut self, middleware: Arc<dyn Middleware>) -> Self {
        let index = self
            .middlewares
            .iter()
            .filter(|layer| layer.name.starts_with("extra:"))
            .count();
        self.middlewares.push(MiddlewareLayer::new(
            MiddlewareSlot::Extension,
            format!("extra:{index}"),
            middleware,
        ));
        self
    }

    // --- Permissions ---

    /// Replaces registered permission overlays with `[overlay]`.
    pub fn with_permission_overlay(mut self, overlay: Arc<dyn PermissionOverlay>) -> Self {
        self.permissions.overlays = vec![overlay];
        self
    }

    /// Appends a [`PermissionOverlay`] evaluated after previously registered
    /// overlays. Any denial short-circuits subsequent overlays.
    pub fn add_permission_overlay(mut self, overlay: Arc<dyn PermissionOverlay>) -> Self {
        self.permissions.overlays.push(overlay);
        self
    }

    /// Returns the composed permission overlay in registration order.
    pub fn effective_permission_overlay(&self) -> Option<Arc<dyn PermissionOverlay>> {
        crate::permission::PermissionOverlayChain::from_host_and_extras(
            None,
            &self.permissions.overlays,
        )
    }

    pub fn with_permission_broker(mut self, broker: Arc<dyn PermissionBroker>) -> Self {
        self.permissions.broker = Some(broker);
        self
    }

    pub fn with_protected_paths(
        mut self,
        paths: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.permissions.protected_paths = paths.into_iter().map(Into::into).collect();
        self
    }

    pub fn with_readonly_shell_classifier(
        mut self,
        policy: loom_policy::ReadOnlyShellPolicy,
    ) -> Self {
        self.permissions.readonly_shell_classifier = Some(policy);
        self
    }

    pub fn without_readonly_shell_classifier(mut self) -> Self {
        self.permissions.readonly_shell_classifier = None;
        self
    }

    pub fn with_session_grants(
        mut self,
        cache: crate::permission_grants::SessionGrantCache,
    ) -> Self {
        self.permissions.session_grants = Some(cache);
        self
    }

    pub fn with_default_permission_mode(mut self, mode: impl Into<String>) -> Self {
        self.permissions.default_mode = Some(mode.into());
        self
    }

    // --- Context and compaction ---

    pub fn with_compaction_handler(mut self, handler: Arc<dyn CompactionHandler>) -> Self {
        self.context.compaction_handler = Some(handler);
        self
    }

    pub fn with_session_compaction(mut self, enabled: bool) -> Self {
        self.context.session_compaction = enabled;
        self
    }

    pub fn with_summarizer_budget(mut self, budget: Option<Arc<RolloutBudget>>) -> Self {
        self.context.summarizer_budget = budget;
        self
    }

    pub fn with_request_projector(mut self, projector: Arc<dyn RequestProjector>) -> Self {
        self.context.request_projector = Some(projector);
        self
    }

    pub fn with_s3_budget(mut self, config: S3BudgetConfig) -> Self {
        self.context.s3_budget = config;
        self
    }

    pub fn without_s3_budget(mut self) -> Self {
        self.context.s3_budget = S3BudgetConfig::disabled();
        self
    }

    pub fn with_provenance_formatter(mut self, formatter: Arc<dyn ProvenanceFormatter>) -> Self {
        self.context.provenance_formatter = Some(formatter);
        self
    }

    pub fn without_provenance_formatter(mut self) -> Self {
        self.context.provenance_formatter = None;
        self
    }

    pub fn with_loop_guard(mut self, config: FailureLoopConfig) -> Self {
        self.context.loop_guard = config;
        self
    }

    pub fn without_loop_guard(mut self) -> Self {
        self.context.loop_guard = FailureLoopConfig::disabled();
        self
    }

    pub fn with_error_evidence(mut self, config: ErrorEvidenceConfig) -> Self {
        self.context.error_evidence = config;
        self
    }

    pub fn without_error_evidence(mut self) -> Self {
        self.context.error_evidence = ErrorEvidenceConfig::disabled();
        self
    }

    pub fn with_microcompact_config(mut self, config: MicroCompactionConfig) -> Self {
        self.context.microcompact_config = Some(config);
        self
    }

    pub fn with_idle_cache_ttl(mut self, ttl: Option<Duration>) -> Self {
        self.context.idle_cache_ttl = Some(ttl);
        self
    }

    pub fn with_media_hysteresis_slack(mut self, slack: usize) -> Self {
        self.context.media_hysteresis_slack = Some(slack);
        self
    }

    pub fn with_projector_clock(mut self, clock: ClockFn) -> Self {
        self.context.projector_clock = Some(clock);
        self
    }

    pub fn with_hard_input_limit(mut self, enabled: bool) -> Self {
        self.context.hard_input_limit = enabled;
        self
    }

    pub fn without_hard_input_limit(mut self) -> Self {
        self.context.hard_input_limit = false;
        self
    }

    // --- Lifecycle ---

    pub fn with_provider_policy(mut self, policy: ProviderPolicy) -> Self {
        self.lifecycle.provider_policy = Some(policy);
        self
    }

    pub fn with_env_keys(mut self, keys: EnvKeys) -> Self {
        self.lifecycle.env_keys = Some(keys);
        self
    }

    pub fn with_background_input_hook(mut self, hook: Arc<dyn BackgroundInputHook>) -> Self {
        self.lifecycle.background_input_hook = Some(hook);
        self
    }

    pub fn with_model_config_validator(mut self, validator: Arc<dyn ModelConfigValidator>) -> Self {
        self.lifecycle.model_config_validator = Some(validator);
        self
    }

    pub fn with_model_rewrite_policy(mut self, policy: ModelRewritePolicy) -> Self {
        self.lifecycle.model_rewrite_policy = policy;
        self
    }

    pub fn with_model_rewrite_validator(
        mut self,
        validator: loom_core::ModelCallRewriteValidator,
    ) -> Self {
        self.lifecycle.model_rewrite_policy = ModelRewritePolicy::Extend(validator);
        self
    }

    pub fn without_model_rewrite_validator(mut self) -> Self {
        self.lifecycle.model_rewrite_policy = ModelRewritePolicy::Disabled;
        self
    }

    pub fn with_extension_load_policy(mut self, policy: Arc<dyn ExtensionLoadPolicy>) -> Self {
        self.lifecycle.extension_load_policy = Some(policy);
        self
    }

    pub fn with_package_dirs(mut self, dirs: impl IntoIterator<Item = PathBuf>) -> Self {
        self.lifecycle.package_dirs = dirs.into_iter().collect();
        self
    }

    pub fn with_package_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.lifecycle.package_dirs.push(dir.into());
        self
    }

    pub fn with_rebuild_hook(mut self, hook: Arc<dyn RebuildHook>) -> Self {
        self.lifecycle.rebuild_hooks.push(hook);
        self
    }

    pub fn with_rebuild_hooks(
        mut self,
        hooks: impl IntoIterator<Item = Arc<dyn RebuildHook>>,
    ) -> Self {
        self.lifecycle.rebuild_hooks.extend(hooks);
        self
    }

    /// Replaces registered synchronous shutdown hooks with `[hook]`.
    pub fn with_shutdown_hook(mut self, hook: Arc<dyn ShutdownHook>) -> Self {
        self.lifecycle.shutdown_hooks = vec![hook];
        self
    }

    /// Replaces registered synchronous shutdown hooks with a single closure.
    pub fn with_shutdown_fn<F>(mut self, hook: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.lifecycle.shutdown_hooks = vec![Arc::new(super::seams::ShutdownHookFn::new(hook))];
        self
    }

    /// Appends a synchronous shutdown hook executed in reverse registration order.
    pub fn add_shutdown_hook(mut self, hook: Arc<dyn ShutdownHook>) -> Self {
        self.lifecycle.shutdown_hooks.push(hook);
        self
    }

    /// Appends a closure as a synchronous shutdown hook.
    pub fn add_shutdown_fn<F>(mut self, hook: F) -> Self
    where
        F: Fn() + Send + Sync + 'static,
    {
        self.lifecycle
            .shutdown_hooks
            .push(Arc::new(super::seams::ShutdownHookFn::new(hook)));
        self
    }

    /// Appends an async shutdown hook executed in reverse registration order
    /// under [`LifecycleHooks::async_shutdown_timeout`] before sync hooks.
    pub fn add_async_shutdown_hook(mut self, hook: Arc<dyn AsyncShutdownHook>) -> Self {
        self.lifecycle.async_shutdown_hooks.push(hook);
        self
    }

    pub fn with_async_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.lifecycle.async_shutdown_timeout = timeout;
        self
    }

    #[cfg(feature = "app-server")]
    pub fn add_approval_recorder_wrapper(mut self, wrapper: ApprovalRecorderWrapper) -> Self {
        self.lifecycle.approval_recorder_wrappers.push(wrapper);
        self
    }

    pub fn add_session_contributor(mut self, contributor: Arc<dyn SessionContributor>) -> Self {
        self.lifecycle.session_contributors.push(contributor);
        self
    }

    pub fn with_session_switch_hook(mut self, hook: Arc<dyn SessionSwitchHook>) -> Self {
        self.lifecycle.session_switch_hook = Some(hook);
        self
    }

    pub fn with_interactive(mut self, interactive: bool) -> Self {
        self.lifecycle.interactive = interactive;
        self
    }

    // --- UI and commands ---

    pub fn with_scope_metadata_provider<F>(mut self, provider: F) -> Self
    where
        F: Fn() -> BTreeMap<String, serde_json::Value> + Send + Sync + 'static,
    {
        self.ui.scope_metadata_provider = Some(Arc::new(provider));
        self
    }

    /// Replaces registered host UI descriptor providers with `[provider]`.
    pub fn with_host_ui_descriptors(mut self, provider: HostUiDescriptorsProvider) -> Self {
        self.ui.host_ui_descriptors = vec![provider];
        self
    }

    /// Appends an additive host UI descriptor provider merged in order.
    pub fn add_host_ui_descriptors(mut self, provider: HostUiDescriptorsProvider) -> Self {
        self.ui.host_ui_descriptors.push(provider);
        self
    }

    /// Collects and merges UI descriptors from all registered providers in order.
    pub fn collect_host_ui_descriptors(
        &self,
    ) -> (
        Vec<loom_ui_contract::UiDescriptor>,
        Vec<loom_ui_contract::UiRenderDescriptor>,
    ) {
        let mut descriptors = Vec::new();
        let mut renders = Vec::new();
        for provider in &self.ui.host_ui_descriptors {
            let (extra_descriptors, extra_renders) = provider();
            descriptors.extend(extra_descriptors);
            renders.extend(extra_renders);
        }
        (descriptors, renders)
    }

    /// Registers a stateless [`CommandHandler`] adapted into [`CommandSpec`].
    pub fn with_command_handler(
        self,
        name: impl Into<String>,
        handler: Arc<dyn CommandHandler>,
    ) -> Self {
        self.with_command_spec(CommandSpec::from_stateless(name, handler))
    }

    pub fn with_command_spec(mut self, spec: CommandSpec) -> Self {
        self.ui
            .command_specs
            .insert(spec.descriptor.name.clone(), spec);
        self
    }

    pub fn with_command_specs(mut self, specs: impl IntoIterator<Item = CommandSpec>) -> Self {
        for spec in specs {
            self.ui
                .command_specs
                .insert(spec.descriptor.name.clone(), spec);
        }
        self
    }

    /// Appends a [`CommandSpec`] only when no existing spec matches its name
    /// case-insensitively.
    pub fn add_command_spec(mut self, spec: CommandSpec) -> Self {
        let exists = self
            .ui
            .command_specs
            .keys()
            .any(|key| key.eq_ignore_ascii_case(&spec.descriptor.name));
        if !exists {
            self.ui
                .command_specs
                .insert(spec.descriptor.name.clone(), spec);
        }
        self
    }

    pub fn add_command_specs(mut self, specs: impl IntoIterator<Item = CommandSpec>) -> Self {
        for spec in specs {
            self = self.add_command_spec(spec);
        }
        self
    }

    pub fn with_action_command(self, descriptor: CommandInfo) -> Self {
        self.with_command_spec(CommandSpec::action_only(descriptor))
    }

    pub fn with_mcp_command(mut self, enabled: bool) -> Self {
        self.ui.register_mcp_command = enabled;
        self
    }
}
