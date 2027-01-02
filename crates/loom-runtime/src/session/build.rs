//! Agent assembly and rebuilds for `RuntimeSession`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::{Arc, Mutex, Weak};

use loom_artifacts::{OutputBudgetConfig, OutputBudgetMiddleware};
use loom_compaction::CompactionMiddleware;
use loom_core::{
    Agent, LoomError, Middleware, ModelProvider, PermissionPolicy, RetryMiddleware, SystemPrompt,
    Tool, ToolGroup, ToolOrigin,
};
use loom_ext::abi::AbiExecutionScope;

use crate::catalog::ResolvedModel;
use crate::config::RuntimeConfig;
use crate::context::capability_health::CapabilityHealthHook;
use crate::context::error_evidence::RuntimeErrorEvidenceHook;
use crate::context::loop_guard::RuntimeFailureLoopGuardHook;
use crate::context::projector_commit::{ProjectionCommitMiddleware, ProjectorPressureEstimator};
use crate::context::s3_budget::RuntimeRequestHook;
use crate::context_files::load_context_files;
#[cfg(feature = "mcp")]
use crate::mcp::McpManager;
use crate::middleware::{
    MiddlewareLayer, MiddlewareSlot, order_middlewares, order_middlewares_for_point_with_rank,
};
use crate::prompt::{PromptParts, build_prompt};
use crate::services::SessionServices;
use crate::tools::{ContextReadTool, ContextSearchTool, ToolOverlayPolicy, overlay_tools};

use super::RuntimeSession;
pub(crate) use super::build_policy::{
    HostToolPolicy, RuntimePermissionPolicy, is_allowed_permission_mode,
    tool_names_from_definitions,
};
use super::capture::{ModelRequestCaptureMiddleware, SystemPromptCaptureMiddleware};
use super::compaction::RuntimeCompactionHandler;
use super::hooks::{PromptContext, RuntimeHooks};
use super::seams::RebuildView;

pub(crate) fn session_scope(
    session_id: &str,
    workspace: &Path,
    config_dir: Option<&Path>,
    resolved: &ResolvedModel,
    permission_mode: &loom_core::PermissionMode,
    trigger: &str,
    metadata: BTreeMap<String, serde_json::Value>,
) -> AbiExecutionScope {
    let mut scope = AbiExecutionScope::root(session_id)
        .with_model(resolved.model.clone())
        .with_trigger(trigger.to_string())
        .with_host_metadata("provider", resolved.provider.clone())
        .with_host_metadata("permission_mode", permission_mode.as_str().to_string());
    if !workspace.as_os_str().is_empty() {
        scope = scope.with_workspace(workspace.to_path_buf());
    }
    if let Some(dir) = config_dir
        && !dir.as_os_str().is_empty()
    {
        scope = scope.with_host_metadata("config_dir", dir.to_string_lossy().into_owned());
    }
    for (key, value) in metadata {
        scope = scope.with_host_metadata(key, value);
    }
    scope
}

/// Select an extension-provided provider matching the resolved provider name,
/// else build one from config with injected auth and header hooks.
pub(crate) fn select_provider(
    services: &SessionServices,
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
    #[cfg(feature = "extensions")] composite_host: Option<
        &Arc<loom_ext_host::CompositeExtensionHost>,
    >,
    hooks: &RuntimeHooks,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    super::provider_ops::select_provider_with_auth(
        services,
        config,
        resolved,
        #[cfg(feature = "extensions")]
        composite_host,
        hooks,
    )
    .map(|(provider, _)| provider)
}

/// Like [`select_provider`], consulting an explicit candidate or committed
/// [`loom_ext::abi::ExtensionContributionSet`] instead of querying a live host.
#[cfg(feature = "extensions")]
pub(crate) fn select_provider_with_contributions(
    services: &SessionServices,
    config: &RuntimeConfig,
    resolved: &ResolvedModel,
    #[cfg(feature = "extensions")] contributions: Option<&loom_ext::abi::ExtensionContributionSet>,
    hooks: &RuntimeHooks,
) -> Result<Arc<dyn ModelProvider>, LoomError> {
    super::provider_ops::select_provider_with_contributions_and_auth(
        services,
        config,
        resolved,
        #[cfg(feature = "extensions")]
        contributions,
        hooks,
    )
    .map(|(provider, _)| provider)
}

#[derive(Default)]
pub(crate) struct AgentRebuildOverrides<'a> {
    pub(crate) candidate_snapshot: Option<Arc<loom_resources::ResourceSnapshot>>,
    #[cfg(feature = "extensions")]
    pub(crate) candidate_contributions: Option<&'a loom_ext::abi::ExtensionContributionSet>,
    #[cfg(feature = "extensions")]
    pub(crate) candidate_effective_grants:
        Option<&'a BTreeMap<String, loom_ext_host::GrantedCapabilities>>,
    pub(crate) candidate_catalog: Option<&'a loom_providers::ModelCatalog>,
    pub(crate) candidate_resolved: Option<&'a ResolvedModel>,
    pub(crate) candidate_provider: Option<&'a Arc<dyn ModelProvider>>,
    pub(crate) candidate_package_subagents: Option<&'a [loom_subagent::SubagentDefinition]>,
    pub(crate) candidate_all_subagents: Option<&'a [loom_subagent::SubagentDefinition]>,
}

pub(crate) struct PreparedAgentRebuild {
    candidate_snapshot: Option<Arc<loom_resources::ResourceSnapshot>>,
    effective_resources: Arc<loom_resources::ResourceSet>,
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    active_groups: Vec<String>,
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    active_tools: Vec<String>,
    tools: Vec<Arc<dyn Tool>>,
    tool_origins: HashMap<String, ToolOrigin>,
    tools_with_origins: Vec<(Arc<dyn Tool>, ToolOrigin)>,
    toolkit: loom_core::Toolkit,
    system_prompt: SystemPrompt,
    merged_hooks: loom_core::HookRegistry,
    hook_summary_reader: crate::context::projector::HookSummaryReader,
    mw_report_reader: crate::context::projector::MiddlewareReportReader,
    middlewares: Vec<Arc<dyn Middleware>>,
    #[cfg(feature = "extensions")]
    live_scoped_contributions: Option<loom_ext_host::ScopedContributions>,
    agent: Agent,
}

#[cfg(all(test, feature = "extensions"))]
impl PreparedAgentRebuild {
    pub(crate) fn middleware_count(&self) -> usize {
        self.middlewares.len()
    }
}

pub(crate) fn weak_middlewares_from(
    middlewares: &[Arc<dyn Middleware>],
) -> Vec<Weak<dyn Middleware>> {
    middlewares.iter().map(Arc::downgrade).collect()
}

/// Builds a resolver over weak references to both the slot and each middleware
/// so `CompactionMiddleware -> RuntimeCompactionHandler -> resolver` never
/// forms a strong reference cycle with `RuntimeSession.middlewares`.
pub(crate) fn compaction_middleware_resolver(
    slot: &Arc<Mutex<Vec<Weak<dyn Middleware>>>>,
) -> super::compaction::MiddlewareRegistryResolver {
    let weak_slot = Arc::downgrade(slot);
    Arc::new(move || {
        let mut registry = loom_core::MiddlewareRegistry::new();
        if let Some(slot) = weak_slot.upgrade() {
            let guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            for weak in guard.iter() {
                if let Some(middleware) = weak.upgrade() {
                    registry.add(middleware);
                }
            }
        }
        registry
    })
}

struct MiddlewareBuildInput<'a> {
    provider: &'a Arc<dyn ModelProvider>,
    resolved: &'a ResolvedModel,
    definitions: &'a [loom_core::ToolDefinition],
    system_prompt: &'a SystemPrompt,
    extension_middlewares: &'a [MiddlewareLayer],
    merged_hooks: &'a loom_core::HookRegistry,
    #[cfg(feature = "extensions")]
    extension_contributions: Option<&'a loom_ext::abi::ExtensionContributionSet>,
    #[cfg(feature = "extensions")]
    extension_grants: Option<&'a BTreeMap<String, loom_ext_host::GrantedCapabilities>>,
}

impl RuntimeSession {
    pub(crate) fn current_permission_policy(&self) -> RuntimePermissionPolicy {
        self.live_permissions.policy()
    }

    fn build_middlewares(
        &self,
        input: MiddlewareBuildInput<'_>,
    ) -> (Vec<Arc<dyn Middleware>>, loom_core::MiddlewareRegistry) {
        let MiddlewareBuildInput {
            provider,
            resolved,
            definitions,
            system_prompt,
            extension_middlewares,
            merged_hooks,
            #[cfg(feature = "extensions")]
            extension_contributions,
            #[cfg(feature = "extensions")]
            extension_grants,
        } = input;
        // Defer host `extra:*` middlewares behind extension middlewares so they
        // remain innermost within `MiddlewareSlot::Extension`, preserving
        // declared order for explicit `with_middleware` layers.
        let mut layers = Vec::with_capacity(self.hook_config.middlewares.len());
        let mut extra_layers = Vec::new();
        for layer in &self.hook_config.middlewares {
            if layer.slot == MiddlewareSlot::Extension && layer.name.starts_with("extra:") {
                extra_layers.push(layer.clone());
            } else {
                layers.push(layer.clone());
            }
        }
        if !self.config.is_middleware_disabled("retry") {
            let retry = RetryMiddleware::new(self.config.retry.resolved());
            layers.push(MiddlewareLayer::new(
                MiddlewareSlot::Retry,
                "retry",
                Arc::new(retry),
            ));
        }
        super::provider_ops::maybe_push_credential_refresh_layer(
            &mut layers,
            &self.config,
            self.provider_auth.as_ref(),
        );
        if !self.config.is_middleware_disabled("compaction") {
            #[cfg(feature = "extensions")]
            let ext_compaction = extension_contributions.and_then(|contributions| {
                super::compaction::select_extension_compaction_handler(
                    contributions,
                    extension_grants,
                    self.config.trust_project,
                )
            });
            #[cfg(not(feature = "extensions"))]
            let ext_compaction: Option<()> = None;
            let pressure_estimator: Arc<dyn loom_compaction::TokenEstimator> = Arc::new(
                ProjectorPressureEstimator::new(Arc::clone(&self.request_projector)),
            );
            if let Some(handler) = &self.hook_config.context.compaction_handler {
                let wrapped = Arc::new(super::skills::CacheClearingCompactionHandler::new(
                    Arc::clone(handler),
                    Arc::clone(&self.skill_load_cache),
                ));
                layers.push(MiddlewareLayer::new(
                    MiddlewareSlot::Compaction,
                    "compaction",
                    Arc::new(
                        CompactionMiddleware::new(wrapped)
                            .with_estimator(Arc::clone(&pressure_estimator))
                            .with_hooks(merged_hooks.clone()),
                    ),
                ));
            } else if let Some(_ext_handler) = ext_compaction {
                #[cfg(feature = "extensions")]
                {
                    let adapted: Arc<dyn loom_compaction::CompactionHandler> = Arc::new(
                        super::compaction::AbiCompactionHandlerAdapter::new(
                            _ext_handler,
                            Arc::clone(&self.store),
                            self.live_scope_provider("compaction"),
                        )
                        .with_skill_cache(Arc::clone(&self.skill_load_cache)),
                    );
                    let wrapped = Arc::new(super::skills::CacheClearingCompactionHandler::new(
                        adapted,
                        Arc::clone(&self.skill_load_cache),
                    ));
                    layers.push(MiddlewareLayer::new(
                        MiddlewareSlot::Compaction,
                        "compaction",
                        Arc::new(
                            CompactionMiddleware::new(wrapped)
                                .with_estimator(Arc::clone(&pressure_estimator))
                                .with_hooks(merged_hooks.clone()),
                        ),
                    ));
                }
                #[cfg(not(feature = "extensions"))]
                {
                    // Extension compaction handlers are unavailable without the `extensions` feature.
                }
            } else if self.hook_config.context.session_compaction {
                let prompt_cache_key =
                    crate::provider::effective_prompt_cache(&self.config, resolved)
                        .then(|| crate::context::deterministic_session_cache_key(&self.session_id));
                let cache_prefix = crate::SummarizerCachePrefix {
                    tools: definitions.to_vec(),
                    system: Some(system_prompt.render()),
                    prompt_cache_key,
                    provenance_formatter: self.provenance_formatter(),
                };
                let execution =
                    loom_core::ExecutionRef::new(self.session_id.clone(), "runtime", "session")
                        .with_branch(Some(self.branch_id.clone()));
                let summarizer = self.services.summarizer_with_cache_prefix_and_execution(
                    crate::services::SummarizerRequest {
                        provider: Arc::clone(provider),
                        resolved,
                        budget: self.hook_config.context.summarizer_budget.clone(),
                        cancel: None,
                        retry: Some(self.config.retry.resolved()),
                        cache_prefix: Some(cache_prefix),
                        execution: Some(execution),
                    },
                );
                let config = self.config.compaction_config(&resolved.info);
                let max_output_tokens = config.max_output_tokens;
                let resolver = compaction_middleware_resolver(&self.compaction_middlewares);
                let handler = Arc::new(
                    RuntimeCompactionHandler::new(
                        Arc::clone(&self.store),
                        self.session_id.clone(),
                        config,
                        summarizer,
                    )
                    .with_middlewares(resolver)
                    .with_hooks(merged_hooks.clone())
                    .with_skill_cache(Arc::clone(&self.skill_load_cache))
                    .with_request_projector(Arc::clone(&self.request_projector))
                    .with_thrash_state(Arc::clone(&self.compaction_thrash))
                    .with_max_output_tokens(max_output_tokens)
                    .with_before_hook(false),
                );
                let wrapped = Arc::new(super::skills::CacheClearingCompactionHandler::new(
                    handler,
                    Arc::clone(&self.skill_load_cache),
                ));
                layers.push(MiddlewareLayer::new(
                    MiddlewareSlot::Compaction,
                    "compaction",
                    Arc::new(
                        CompactionMiddleware::new(wrapped)
                            .with_estimator(pressure_estimator)
                            .with_hooks(merged_hooks.clone()),
                    ),
                ));
            }
        }
        if let Some(max_chars) = self.config.output_budget_chars
            && max_chars > 0
            && !self.config.is_middleware_disabled("output_budget")
        {
            let middleware = OutputBudgetMiddleware::new(
                OutputBudgetConfig::new(max_chars),
                Some(self.services.blob_store()),
            );
            layers.push(MiddlewareLayer::new(
                MiddlewareSlot::OutputBudget,
                "output_budget",
                Arc::new(middleware),
            ));
        }
        layers.extend(extension_middlewares.iter().cloned());
        layers.extend(extra_layers);
        let is_disabled = |name: &str| self.config.is_middleware_disabled(name);
        let flat = order_middlewares(layers.clone(), &is_disabled);
        let mut mw_registry = loom_core::MiddlewareRegistry::new();
        mw_registry.add_registered(
            Arc::new(SystemPromptCaptureMiddleware::new(
                self.prompt_capture.clone(),
            )),
            loom_core::MiddlewareRegistration::new("system_prompt_capture")
                .with_point(loom_core::MiddlewarePoint::SystemPrompt)
                .with_slot_order(i32::MIN),
        );
        for point in [
            loom_core::MiddlewarePoint::ModelCall,
            loom_core::MiddlewarePoint::ToolCall,
            loom_core::MiddlewarePoint::Compaction,
            loom_core::MiddlewarePoint::SystemPrompt,
        ] {
            for (rank, layer) in
                order_middlewares_for_point_with_rank(layers.clone(), point, &is_disabled)
            {
                let stream_mode = layer.middleware.stream_mode();
                let report_name = if layer.name.starts_with("extra:") {
                    layer.middleware.name().to_string()
                } else {
                    layer.name
                };
                mw_registry.add_registered(
                    layer.middleware,
                    loom_core::MiddlewareRegistration::new(report_name)
                        .with_point(point)
                        .with_slot_order(i32::from(rank))
                        .with_stream_mode(stream_mode),
                );
            }
        }
        (flat, mw_registry)
    }

    pub fn rebuild_agent(&mut self) -> Result<(), LoomError> {
        self.rebuild_agent_with_candidate_snapshot(None)
    }

    pub(crate) fn rebuild_agent_with_candidate_snapshot(
        &mut self,
        candidate_snapshot: Option<Arc<loom_resources::ResourceSnapshot>>,
    ) -> Result<(), LoomError> {
        self.permission_mode = self.live_permission_mode();
        let prepared = self.prepare_agent_rebuild(AgentRebuildOverrides {
            candidate_snapshot,
            ..Default::default()
        })?;
        self.commit_agent_rebuild(prepared);
        Ok(())
    }

    /// Builds a candidate agent and evaluates every [`RebuildHook::before_commit`]
    /// against candidate state without mutating `self`, the extension host, or
    /// the request projector.
    pub(crate) fn prepare_agent_rebuild(
        &self,
        overrides: AgentRebuildOverrides<'_>,
    ) -> Result<PreparedAgentRebuild, LoomError> {
        let candidate_snapshot = overrides.candidate_snapshot;
        let effective_catalog = overrides.candidate_catalog.unwrap_or(&self.catalog);
        let effective_resolved = overrides.candidate_resolved.unwrap_or(&self.resolved);
        let effective_provider = overrides.candidate_provider.unwrap_or(&self.provider);
        let _ = self
            .config
            .validated_context_budget(&effective_resolved.info)?;
        let effective_snapshot = candidate_snapshot
            .clone()
            .unwrap_or_else(|| self.resource_snapshot.current());
        let effective_resources = Arc::clone(&effective_snapshot.resources);
        let candidate_handle = match &candidate_snapshot {
            Some(snapshot) => loom_resources::ResourceSnapshotHandle::new(Arc::clone(snapshot)),
            None => self.resource_snapshot.clone(),
        };
        // Hosts may activate groups or individual tools directly on the shared
        // toolkit between rebuilds; carry those activations into the candidate
        // toolkit without mutating session state until rebuild hooks accept
        // the commit.
        let mut active_groups = self.activated_groups.clone();
        for group in self.toolkit.active_groups() {
            if !active_groups.contains(&group) {
                active_groups.push(group);
            }
        }
        let mut active_tools = self.activated_tools.clone();
        for tool in self.toolkit.extra_active_tools() {
            if !active_tools.contains(&tool) {
                active_tools.push(tool);
            }
        }
        #[cfg_attr(not(feature = "extensions"), allow(unused_mut))]
        let mut merged_hooks = self.hook_config.hooks.clone();
        #[allow(unused_mut)]
        let mut extension_middlewares: Vec<MiddlewareLayer> = Vec::new();

        let tool_policy = HostToolPolicy {
            inner: self.hook_config.tools.policy.as_ref(),
            config: &self.config,
        };
        #[cfg(feature = "mcp")]
        #[cfg_attr(not(feature = "extensions"), allow(unused_mut))]
        let mut external_tools = self
            .mcp
            .as_ref()
            .map(McpManager::tools_with_origins)
            .unwrap_or_default();
        #[cfg(not(feature = "mcp"))]
        #[cfg_attr(not(feature = "extensions"), allow(unused_mut))]
        let mut external_tools: Vec<(Arc<dyn Tool>, ToolOrigin)> = Vec::new();
        #[cfg(feature = "extensions")]
        let mut live_scoped_contributions: Option<loom_ext_host::ScopedContributions> = None;
        #[cfg(feature = "extensions")]
        let owned_live_grants;
        #[cfg(feature = "extensions")]
        let (effective_contributions, effective_grants): (
            Option<&loom_ext::abi::ExtensionContributionSet>,
            Option<&BTreeMap<String, loom_ext_host::GrantedCapabilities>>,
        ) = match overrides.candidate_contributions {
            Some(contributions) => (Some(contributions), overrides.candidate_effective_grants),
            None => match &self.composite_host {
                Some(composite) => {
                    live_scoped_contributions =
                        Some(composite.scoped_contributions_guarded(self.main_scope()));
                    owned_live_grants = composite.effective_grants();
                    (
                        live_scoped_contributions
                            .as_ref()
                            .map(loom_ext_host::ScopedContributions::contributions),
                        Some(&owned_live_grants),
                    )
                }
                None => (None, None),
            },
        };
        #[cfg(feature = "extensions")]
        if let Some(contributions) = effective_contributions {
            for tool in contributions.tools() {
                external_tools.push((Arc::clone(&tool.tool), tool.to_tool_origin()));
            }
            for hook in contributions.hooks() {
                merged_hooks
                    .add_with_registration(Arc::clone(&hook.hook), hook.registration.clone());
            }
            for middleware in contributions.middlewares() {
                extension_middlewares.push(MiddlewareLayer::new(
                    MiddlewareSlot::Extension,
                    middleware.id.clone(),
                    Arc::clone(&middleware.middleware),
                ));
            }
        }
        let mut base_tools = match &self.hook_config.tools.base_tools_provider {
            Some(provider) => provider(&super::ToolBuildContext {
                resources: effective_resources.as_ref(),
                resource_snapshot: &self.resource_snapshot,
                config: &self.config,
                resolved: effective_resolved,
                store: &self.store,
                skills_config: &self.hook_config.prompt.skills_config,
                skill_load_cache: &self.skill_load_cache,
                skill_body_reader: self.hook_config.prompt.skill_body_reader.as_ref(),
                #[cfg(feature = "extensions")]
                extension_controller: self.extension_controller.as_ref(),
                #[cfg(feature = "extensions")]
                composite_host: self.composite_host.as_ref(),
                #[cfg(feature = "extensions")]
                extension_contributions: effective_contributions,
                candidate_package_subagents: overrides.candidate_package_subagents,
            }),
            None => self.hook_config.tools.base_tools.clone(),
        };
        let external_provides_skill = external_tools.iter().any(|(tool, origin)| {
            tool.name() == "skill"
                && (*origin == ToolOrigin::Builtin || tool_policy.allow_external("skill", origin))
        });
        if !external_provides_skill {
            super::skills::maybe_auto_register_skill_tool(
                &mut base_tools,
                &self.resource_snapshot,
                effective_snapshot.has_model_invocable_skills,
                &self.hook_config.prompt.skills_config,
                &self.skill_load_cache,
                self.hook_config.prompt.skill_body_reader.as_ref(),
            );
        }
        if self.hook_config.tools.context_tools.enable_context_read
            && !base_tools.iter().any(|tool| tool.name() == "context_read")
        {
            let mut reader = ContextReadTool::new(
                Arc::clone(&self.store),
                Arc::clone(&self.session_id_shared),
                Some(self.services.blob_store()),
            )
            .with_default_limit(self.hook_config.tools.context_tools.default_read_limit);
            if let Some(policy) = &self.hook_config.tools.context_tools.handle_access_policy {
                reader = reader.with_access_policy(Arc::clone(policy));
            }
            base_tools.push(Arc::new(reader));
        }
        if self.hook_config.tools.context_tools.enable_context_search
            && !base_tools
                .iter()
                .any(|tool| tool.name() == "context_search")
        {
            let searcher = ContextSearchTool::new(
                Arc::clone(&self.store),
                Arc::clone(&self.session_id_shared),
            )
            .with_max_tokens(self.hook_config.tools.context_tools.max_search_tokens);
            base_tools.push(Arc::new(searcher));
        }
        let overlay = overlay_tools(base_tools, external_tools, &tool_policy);
        let tool_origins: HashMap<String, ToolOrigin> = overlay.origins.clone();
        let tools = overlay.tools;

        #[cfg_attr(not(feature = "mcp"), allow(unused_mut))]
        let mut groups: Vec<ToolGroup> = self
            .hook_config
            .tools
            .groups
            .iter()
            .cloned()
            .map(|mut group| {
                if let Some(active) = &self.config.tools.active_groups {
                    group.default_active = active.iter().any(|name| name == &group.name);
                }
                group
            })
            .collect();
        #[cfg(feature = "mcp")]
        if let Some(mcp) = &self.mcp {
            for mut group in mcp.groups().iter().cloned() {
                if let Some(active) = &self.config.tools.active_groups {
                    group.default_active = active.iter().any(|name| name == &group.name);
                }
                groups.push(group);
            }
        }
        #[cfg(feature = "extensions")]
        super::tool_control::append_extension_tool_groups(
            &mut groups,
            effective_contributions,
            self.config.tools.active_groups.as_deref(),
            self.extension_spec
                .as_ref()
                .is_some_and(|spec| spec.disable_extension_tool_groups),
        );
        let tools_with_origins: Vec<(Arc<dyn Tool>, ToolOrigin)> = tools
            .iter()
            .map(|tool| {
                let origin = tool_origins
                    .get(tool.name())
                    .cloned()
                    .unwrap_or(ToolOrigin::Builtin);
                (Arc::clone(tool), origin)
            })
            .collect();
        #[cfg(feature = "mcp")]
        let lazy_loader: Option<Arc<dyn crate::tools::LazyGroupLoader>> =
            self.mcp.as_ref().map(|mcp| {
                let disabled: std::collections::HashSet<String> =
                    self.config.disabled_tools.iter().cloned().collect();
                Arc::new(
                    mcp.lazy_loader()
                        .with_tool_policy(disabled, Arc::clone(&self.hook_config.tools.policy)),
                ) as Arc<dyn crate::tools::LazyGroupLoader>
            });
        #[cfg(not(feature = "mcp"))]
        let lazy_loader: Option<Arc<dyn crate::tools::LazyGroupLoader>> = None;
        let toolkit = crate::tools::toolkit_with_tool_search_and_loader_and_index(
            tools_with_origins.clone(),
            groups,
            !self.config.is_tool_disabled("tool_search"),
            lazy_loader,
            self.hook_config.tools.search_index.clone(),
        );
        // Preserve sticky activation order, dynamic tool groups/entries, and
        // monotonic catalog_generation from the previous toolkit while pruning
        // any dynamic tools that are now disabled or disallowed by policy.
        let prev_known_groups: std::collections::HashSet<String> = self
            .toolkit
            .groups()
            .into_iter()
            .map(|group| group.name)
            .collect();
        let prev_known_tools: std::collections::HashSet<String> = self
            .toolkit
            .all_tools()
            .into_iter()
            .map(|tool| tool.name().to_string())
            .collect();
        toolkit.migrate_state_from_filtered(&self.toolkit, |name, origin| {
            super::tool_control::allow_migrated_dynamic_tool(
                name,
                origin,
                &tool_policy,
                #[cfg(feature = "mcp")]
                self.mcp.as_ref(),
                #[cfg(feature = "extensions")]
                effective_contributions,
            )
        });
        let unseen_groups: Vec<String> = active_groups
            .iter()
            .filter(|group| !prev_known_groups.contains(*group))
            .cloned()
            .collect();
        let unseen_tools: Vec<String> = active_tools
            .iter()
            .filter(|tool| !prev_known_tools.contains(*tool))
            .cloned()
            .collect();
        toolkit.restore_activation(&unseen_groups, &unseen_tools);
        let definitions = toolkit.active_definitions();

        let loaded_context = load_context_files(
            &self.workspace,
            self.services.config_dir(),
            self.config.trust_project,
            &self.hook_config.prompt.context_files,
        );
        let context_sections = loaded_context.prompt_sections();
        let has_skill_tool = toolkit.origin_of("skill").is_some();
        let skills_metadata_body =
            if self.hook_config.prompt.skills_config.enabled && has_skill_tool {
                effective_snapshot.rendered_model_index.body.clone()
            } else {
                None
            };
        let mut parts: PromptParts = match &self.hook_config.prompt.prompt_assembler {
            Some(assembler) => {
                let context = PromptContext {
                    workspace: &self.workspace,
                    config: &self.config,
                    resources: effective_resources.as_ref(),
                    context: &context_sections,
                    tools: &definitions,
                    skills_config: &self.hook_config.prompt.skills_config,
                    skills_metadata_body: skills_metadata_body.as_deref(),
                };
                assembler(&context)
            }
            None => self.hook_config.prompt.prompt_parts.clone(),
        };
        if self.hook_config.prompt.prompt_assembler.is_none()
            && self.hook_config.prompt.skills_config.auto_inject_prompt
            && let Some(skills_body) = skills_metadata_body
        {
            super::skills::inject_skills_section(&mut parts, skills_body);
        }
        for section in context_sections {
            if !parts
                .context
                .iter()
                .any(|existing| existing.id == section.id)
            {
                parts.context.push(section);
            }
        }
        #[cfg(feature = "extensions")]
        super::tool_control::append_extension_prompt_sections(
            &mut parts,
            effective_contributions,
            self.extension_spec
                .as_ref()
                .is_some_and(|spec| spec.disable_extension_prompt_sections),
        );
        let system_prompt = build_prompt(&parts);

        let (middlewares, mut mw_registry) = self.build_middlewares(MiddlewareBuildInput {
            provider: effective_provider,
            resolved: effective_resolved,
            definitions: &definitions,
            system_prompt: &system_prompt,
            extension_middlewares: &extension_middlewares,
            merged_hooks: &merged_hooks,
            #[cfg(feature = "extensions")]
            extension_contributions: effective_contributions,
            #[cfg(feature = "extensions")]
            extension_grants: effective_grants,
        });
        let base_policy = self.current_permission_policy();
        let policy: Arc<dyn PermissionPolicy> = if self.services.observability_sink().is_some() {
            Arc::new(crate::observability::ObservabilityPermissionPolicy::new(
                base_policy,
                self.services.observability_sink_slot(),
            ))
        } else {
            Arc::new(base_policy)
        };
        let projector: Arc<dyn loom_core::RequestProjector> = self
            .hook_config
            .context
            .request_projector
            .clone()
            .unwrap_or_else(|| {
                Arc::clone(&self.request_projector) as Arc<dyn loom_core::RequestProjector>
            });
        let mut agent_hooks = merged_hooks.clone();
        #[cfg(feature = "extensions")]
        super::tool_control::wire_tool_control_hook(
            self.extension_controller.as_ref(),
            &self.session_id,
            &mut agent_hooks,
        );
        agent_hooks.add_with_registration(
            Arc::new(RuntimeFailureLoopGuardHook::new(
                Arc::clone(&self.loop_guard),
                Arc::clone(&self.loop_guard_state),
            )),
            loom_core::HookRegistration::new("runtime:loop_guard")
                .with_stage(loom_core::HookRegistration::STAGE_LATE),
        );
        agent_hooks.add(Arc::new(RuntimeErrorEvidenceHook::from_store(
            self.error_evidence.clone(),
        )));
        agent_hooks.add(Arc::new(CapabilityHealthHook::new(Arc::clone(
            &self.capability_health,
        ))));
        agent_hooks.add_with_registration(
            Arc::new(RuntimeRequestHook::new(
                Arc::clone(&self.request_projector),
                Arc::clone(&self.s3_budget),
                self.provenance_formatter.clone(),
                Arc::clone(&self.session_id_shared),
                crate::provider::effective_prompt_cache(&self.config, effective_resolved),
            )),
            loom_core::HookRegistration::new("runtime:request_gate")
                .with_stage(loom_core::HookRegistration::STAGE_FINAL),
        );
        mw_registry.add_post_validation(Arc::new(ModelRequestCaptureMiddleware::new(
            self.prompt_capture.clone(),
        )));
        mw_registry.add_post_validation(Arc::new(ProjectionCommitMiddleware::new(Arc::clone(
            &self.request_projector,
        ))));
        #[cfg(feature = "extensions")]
        let extension_provider_active = effective_contributions.is_some_and(|contributions| {
            contributions
                .providers()
                .any(|provider| provider.name == effective_resolved.provider)
        });
        #[cfg(not(feature = "extensions"))]
        let extension_provider_active = false;
        let rewrite_ctx = crate::model_rewrite::RuntimeModelRewriteContext {
            live: self.live_state.rewrite_state(),
            has_provider_override: self.provider_override.is_some() || extension_provider_active,
            model_config_validator: self.hook_config.lifecycle.model_config_validator.clone(),
            provider_policy: self.hook_config.lifecycle.provider_policy.clone(),
            gate_hooks: merged_hooks.clone(),
            s3_budget: Some(Arc::clone(&self.s3_budget)),
            provenance_formatter: Some(self.provenance_formatter.clone()),
        };
        if let Some(validator) = crate::model_rewrite::resolve_model_rewrite_validator(
            &self.hook_config.lifecycle.model_rewrite_policy,
            rewrite_ctx,
        ) {
            mw_registry = mw_registry.with_model_rewrite_validator(validator);
        }
        let mw_report_reader = Arc::new(mw_registry.weak_last_report_reader());
        let hook_summary_reader: crate::context::projector::HookSummaryReader =
            Arc::new(agent_hooks.weak_summary_reader());
        let mut builder = Agent::builder(
            Arc::clone(effective_provider),
            effective_resolved.model.clone(),
        )
        .toolkit(toolkit.clone())
        .hooks(agent_hooks)
        .params(effective_resolved.params.clone())
        .system_prompt(system_prompt.clone())
        .projector(projector)
        .permission_mode(self.permission_mode.clone())
        .permission_policy(policy)
        .model_switch(self.model_switch_slot.clone())
        .middlewares(mw_registry);
        if let Some(broker) = &self.permission_broker {
            builder = builder.permission_broker(Arc::clone(broker));
        }
        if let Some(max_turns) = self.config.max_turns {
            builder = builder.max_turns(max_turns);
        }
        let agent = builder.build();
        let live_rules = self.live_permissions.snapshot_state().rules;

        let candidate_view = RebuildView {
            workspace: &self.workspace,
            config: &self.config,
            resolved: effective_resolved,
            catalog: effective_catalog,
            provider: effective_provider,
            store: &self.store,
            permission_mode: &self.permission_mode,
            permission_rules: &live_rules,
            live_permissions: self.live_permissions.source(),
            resources: effective_resources.as_ref(),
            resource_snapshot: &candidate_handle,
            tools: &tools,
            toolkit: &toolkit,
            tool_origins: &tool_origins,
            tools_with_origins: &tools_with_origins,
            hooks: &merged_hooks,
            middlewares: &middlewares,
            system_prompt: &system_prompt,
            #[cfg(feature = "extensions")]
            extension_controller: self.extension_controller.as_ref(),
            #[cfg(feature = "extensions")]
            composite_host: self.composite_host.as_ref(),
            #[cfg(feature = "extensions")]
            extension_contributions: effective_contributions,
            package_subagents: overrides
                .candidate_all_subagents
                .unwrap_or(&self.package_subagents),
            candidate_package_subagents: overrides.candidate_package_subagents,
        };
        for hook in &self.hook_config.lifecycle.rebuild_hooks {
            hook.before_commit(&candidate_view)?;
        }

        Ok(PreparedAgentRebuild {
            candidate_snapshot,
            effective_resources,
            active_groups,
            active_tools,
            tools,
            tool_origins,
            tools_with_origins,
            toolkit,
            system_prompt,
            merged_hooks,
            hook_summary_reader,
            mw_report_reader,
            middlewares,
            #[cfg(feature = "extensions")]
            live_scoped_contributions,
            agent,
        })
    }

    /// Atomically commits a [`PreparedAgentRebuild`] onto `self`, updates the
    /// request projector and extension scope, and invokes every
    /// [`RebuildHook::after_commit`].
    pub(crate) fn commit_agent_rebuild(&mut self, prepared: PreparedAgentRebuild) {
        if let Some(next_snapshot) = prepared.candidate_snapshot {
            self.swap_resource_snapshot(next_snapshot);
        } else {
            self.resources = prepared.effective_resources;
        }
        self.services.set_header_hooks(&prepared.merged_hooks);
        self.request_projector
            .set_hook_summary_reader(Some(prepared.hook_summary_reader));
        self.request_projector
            .set_middleware_report_reader(Some(prepared.mw_report_reader));
        self.request_projector
            .set_max_context_images(self.config.media.resolved_max_context_images());
        self.request_projector
            .sync_toolkit_compactability(&prepared.toolkit);
        let gen_toolkit = prepared.toolkit.clone();
        self.request_projector
            .set_catalog_generation_reader(Some(Arc::new(move || {
                gen_toolkit.catalog_generation()
            })));
        let rev_toolkit = prepared.toolkit.clone();
        self.request_projector
            .set_revocation_generation_reader(Some(Arc::new(move || {
                rev_toolkit.revocation_generation()
            })));
        let compaction_cfg = self.config.compaction_config(&self.resolved.info);
        let budget = compaction_cfg.context_budget();
        let input_limit = budget.input_limit();
        let soft_limit = budget.soft_limit();
        self.request_projector
            .set_input_limit_tokens((input_limit > 0).then_some(input_limit));
        self.request_projector
            .set_soft_limit_tokens((soft_limit > 0).then_some(soft_limit));
        self.request_projector
            .set_compaction_middleware_disabled(self.config.is_middleware_disabled("compaction"));
        #[cfg_attr(not(feature = "mcp"), allow(unused_mut))]
        let mut next_activated_groups =
            super::activation::normalize_names(prepared.toolkit.active_groups());
        #[cfg_attr(not(feature = "mcp"), allow(unused_mut))]
        let mut next_activated_tools =
            super::activation::normalize_names(prepared.toolkit.extra_active_tools());
        // Preserve persisted MCP activations referencing servers that are
        // currently Idle/Pending so `prepare_turn_on_demand` connects them on
        // the next turn instead of dropping them on initial resume rebuild.
        #[cfg(feature = "mcp")]
        if let Some(mcp) = &self.mcp {
            for group in &prepared.active_groups {
                if mcp.matches_unconnected_activation(group)
                    && !next_activated_groups.contains(group)
                {
                    next_activated_groups.push(group.clone());
                }
            }
            for tool in &prepared.active_tools {
                if mcp.matches_unconnected_activation(tool) && !next_activated_tools.contains(tool)
                {
                    next_activated_tools.push(tool.clone());
                }
            }
            next_activated_groups.sort();
            next_activated_groups.dedup();
            next_activated_tools.sort();
            next_activated_tools.dedup();
        }
        self.activated_groups = next_activated_groups;
        self.activated_tools = next_activated_tools;
        self.tools = prepared.tools;
        self.tool_origins = prepared.tool_origins;
        self.error_evidence
            .set_tool_origins(self.tool_origins.clone());
        self.sync_capability_health();
        self.toolkit = prepared.toolkit;
        self.system_prompt = prepared.system_prompt;
        self.hooks = prepared.merged_hooks;
        *self
            .compaction_middlewares
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = weak_middlewares_from(&prepared.middlewares);
        self.middlewares = prepared.middlewares;
        #[cfg(feature = "extensions")]
        {
            self.live_scoped_contributions = prepared.live_scoped_contributions;
        }
        self.agent = prepared.agent;
        self.apply_transition(super::transition::SessionTransition::AgentRebuilt);
        self.sync_after_rebuild();
        #[cfg(feature = "extensions")]
        if self.live_scoped_contributions.is_none()
            && let Some(host) = &self.composite_host
        {
            self.live_scoped_contributions =
                Some(host.scoped_contributions_guarded(self.main_scope()));
        }
        #[cfg(feature = "extensions")]
        let committed_contributions = self
            .live_scoped_contributions
            .as_ref()
            .map(loom_ext_host::ScopedContributions::contributions);
        let committed_rules = self.permission_rules();
        let committed_view = RebuildView {
            workspace: &self.workspace,
            config: &self.config,
            resolved: &self.resolved,
            catalog: &self.catalog,
            provider: &self.provider,
            store: &self.store,
            permission_mode: &self.permission_mode,
            permission_rules: &committed_rules,
            live_permissions: self.live_permissions.source(),
            resources: &self.resources,
            resource_snapshot: &self.resource_snapshot,
            tools: &self.tools,
            toolkit: &self.toolkit,
            tool_origins: &self.tool_origins,
            tools_with_origins: &prepared.tools_with_origins,
            hooks: &self.hooks,
            middlewares: &self.middlewares,
            system_prompt: &self.system_prompt,
            #[cfg(feature = "extensions")]
            extension_controller: self.extension_controller.as_ref(),
            #[cfg(feature = "extensions")]
            composite_host: self.composite_host.as_ref(),
            #[cfg(feature = "extensions")]
            extension_contributions: committed_contributions,
            package_subagents: &self.package_subagents,
            candidate_package_subagents: None,
        };
        for hook in &self.hook_config.lifecycle.rebuild_hooks {
            hook.after_commit(&committed_view);
        }
    }
}
