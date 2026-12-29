//! Helper routines for child derivation: model/thinking resolution, MCP
//! metadata inspection and validation, workspace tool rebinding, runtime
//! middleware stack, and lifecycle event forwarding.

use std::path::Path;
use std::sync::Arc;

use loom_artifacts::{BlobStore, OutputBudgetConfig, OutputBudgetMiddleware};
use loom_compaction::{CompactionHandler, CompactionMiddleware};
use loom_core::{
    ErrorKind, LoomError, Middleware, ModelParams, ModelProvider, ThinkingConfig, Tool,
};
use loom_ext::abi::AbiExecutionScope;
use loom_mcp::{McpServerConfig, McpToolAdapter};
use loom_providers::{ModelCatalog, ModelInfo};
use loom_resources::SkillLoadCache;
use loom_runtime::CacheClearingCompactionHandler;
use loom_session::{CompactionConfig, Summarizer};
use loom_subagent::{DefinitionSource, LoadedDefinition, McpToolMetadata, SubagentDefinition};

use crate::budget::BudgetMiddleware;
use crate::compaction::{CodingCompactionHandler, ProviderSummarizer};
use crate::config;
use crate::media::MediaMiddleware;

use super::{SubagentContext, SubagentHost};

/// Inspect a `&dyn Tool` (including wrappers forwarding `Tool::as_any`) for
/// original [`McpToolAdapter`] server name, remote tool name, and annotation
/// trust state.
pub(crate) fn resolve_mcp_tool_metadata(tool: &dyn Tool) -> Option<McpToolMetadata> {
    let adapter = tool.as_any()?.downcast_ref::<McpToolAdapter>()?;
    let server_name = adapter.server_name()?;
    Some(McpToolMetadata::new(
        server_name,
        adapter.remote_name(),
        adapter.annotations_trusted(),
    ))
}

/// Validate per-agent `mcp_servers` entries before spawning a child.
///
/// Project-sourced definitions require `trust_project` and are checked with
/// [`loom_mcp::validate_project_override`] so credentials, credential headers,
/// `env_allowlist`, and `${VAR}` references fail closed. Reference entries
/// (`null` or `true`) must exist and be enabled in the parent's startup MCP
/// server snapshot.
pub(crate) fn validate_child_mcp_servers(
    loaded: Option<&LoadedDefinition>,
    definition: &SubagentDefinition,
    parent: &SubagentContext,
) -> Result<(), LoomError> {
    if definition.mcp_servers.is_empty() {
        return Ok(());
    }
    let project_sourced = matches!(
        loaded.map(|item| &item.source),
        Some(DefinitionSource::Workspace | DefinitionSource::PersonalCustomization)
    );
    if project_sourced && !parent.config.trust_project {
        return Err(LoomError::new(
            ErrorKind::Permission,
            format!(
                "subagent `{}` declares mcp_servers in an untrusted project source",
                definition.name
            ),
        ));
    }
    let origin_path = loaded
        .and_then(|item| item.origin_path.as_deref())
        .unwrap_or_else(|| Path::new("<subagent-definition>"));
    for (server_name, raw_value) in &definition.mcp_servers {
        if server_name.trim().is_empty() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "subagent `{}` mcp_servers contains an empty server name",
                    definition.name
                ),
            ));
        }
        if raw_value.is_null() || raw_value.as_bool() == Some(true) {
            let Some(snapshot) = &parent.mcp_servers_snapshot else {
                return Err(LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "subagent `{}` references MCP server `{server_name}` but parent has no MCP server snapshot",
                        definition.name
                    ),
                ));
            };
            match snapshot.get(server_name) {
                Some(cfg) if !cfg.disabled => continue,
                Some(_) => {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!(
                            "subagent `{}` references disabled MCP server `{server_name}`",
                            definition.name
                        ),
                    ));
                }
                None => {
                    return Err(LoomError::new(
                        ErrorKind::InvalidRequest,
                        format!(
                            "subagent `{}` references missing MCP server `{server_name}`",
                            definition.name
                        ),
                    ));
                }
            }
        }
        if !raw_value.is_object() {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "subagent `{}` mcp_servers.`{server_name}` must be a server config object or reference",
                    definition.name
                ),
            ));
        }
        let server_cfg: McpServerConfig =
            serde_json::from_value(raw_value.clone()).map_err(|err| {
                LoomError::new(
                    ErrorKind::InvalidRequest,
                    format!(
                        "subagent `{}` has invalid MCP server `{server_name}`: {err}",
                        definition.name
                    ),
                )
            })?;
        loom_mcp::validate_server_config(origin_path, server_name, &server_cfg)?;
        if project_sourced {
            let user_entry = parent
                .user_mcp_servers
                .as_ref()
                .and_then(|servers| servers.get(server_name));
            loom_mcp::validate_project_override(
                server_name,
                user_entry,
                &server_cfg,
                origin_path,
                false,
            )?;
        }
    }
    Ok(())
}

pub(crate) struct ResolvedChildModel {
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) provider_name: String,
    pub(crate) model: String,
    pub(crate) params: ModelParams,
    pub(crate) model_info: ModelInfo,
}

/// Resolve the child's effective provider, model, params, and capabilities,
/// validating `definition.thought_level` against the resolved target model.
pub(crate) fn resolve_child_model_and_thinking(
    parent: &SubagentContext,
    definition: &SubagentDefinition,
    catalog: &ModelCatalog,
) -> Result<ResolvedChildModel, LoomError> {
    let (provider, provider_name, model, mut params, model_info): (_, _, _, _, ModelInfo) =
        match definition.model.as_deref() {
            Some(reference) => {
                let resolved = crate::config::resolve_subagent_model(
                    &parent.config,
                    catalog,
                    &parent.provider_name,
                    reference,
                )?;
                let same_target =
                    resolved.provider == parent.provider_name && resolved.model == parent.model;
                let provider = if resolved.provider == parent.provider_name {
                    parent.provider.clone()
                } else if let Some(resolver) = &parent.provider_resolver {
                    resolver(&resolved)?
                } else if let Some(services) = &parent.services {
                    let keys = services.api_key_store();
                    let request = crate::config::ProviderBuildRequest::from_keys(keys.as_ref())
                        .with_header_hook(Some(services.header_hook()))
                        .with_factory(services.provider_factory());
                    crate::config::build_provider(&parent.config, &resolved, request)?
                } else {
                    crate::config::build_provider(
                        &parent.config,
                        &resolved,
                        crate::config::ProviderBuildRequest::from_env(),
                    )?
                };
                let (params, model_info) = if same_target {
                    (
                        parent.params.clone(),
                        parent
                            .model_info
                            .clone()
                            .unwrap_or_else(|| resolved.info.clone()),
                    )
                } else {
                    (resolved.params.clone(), resolved.info.clone())
                };
                (
                    provider,
                    resolved.provider,
                    resolved.model,
                    params,
                    model_info,
                )
            }
            None => {
                let runtime = parent.config.runtime_config();
                let model_info = parent
                    .model_info
                    .clone()
                    .or_else(|| {
                        loom_runtime::lookup_model_for_provider(
                            &runtime,
                            catalog,
                            &parent.provider_name,
                            &parent.model,
                        )
                        .cloned()
                    })
                    .or_else(|| catalog.get(&parent.model).cloned())
                    .unwrap_or_else(|| {
                        config::fallback_model_info(&parent.model, &parent.provider_name)
                    });
                (
                    parent.provider.clone(),
                    parent.provider_name.clone(),
                    parent.model.clone(),
                    parent.params.clone(),
                    model_info,
                )
            }
        };

    if let Some(level) = definition.thought_level.as_deref() {
        let mut thinking = ThinkingConfig::from_level(level).map_err(|err| {
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "subagent `{}` has invalid thought_level `{level}`: {}",
                    definition.name, err.message
                ),
            )
        })?;
        let caps = model_info.effective_capabilities();
        if thinking.enabled && !caps.reasoning {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "subagent `{}` requests thought_level `{level}` but model `{model}` does not support reasoning",
                    definition.name
                ),
            ));
        }
        if thinking.enabled
            && let Some(budget) = thinking.budget_tokens
        {
            let catalog_limit = (caps.max_output_tokens > 0)
                .then(|| u32::try_from(caps.max_output_tokens).unwrap_or(u32::MAX));
            let limit = match (params.max_tokens, catalog_limit) {
                (Some(max_tokens), Some(catalog)) => Some(max_tokens.min(catalog)),
                (Some(max_tokens), None) => Some(max_tokens),
                (None, Some(catalog)) => Some(catalog),
                (None, None) => None,
            };
            if let Some(limit) = limit {
                let allowed = limit.saturating_sub(1).max(1);
                thinking.budget_tokens = Some(budget.min(allowed).max(1));
            }
        }
        params.thinking = Some(thinking);
    }

    Ok(ResolvedChildModel {
        provider,
        provider_name,
        model,
        params,
        model_info,
    })
}

/// Apply an optional `ChildContextManifest::context_budget` token ceiling to
/// a child's [`CompactionConfig`]. Only tightens `context_window` (and clamps
/// `keep_recent_tokens` proportionally so single-turn compaction can split
/// within the narrowed window); never widens beyond the model window.
pub(crate) fn apply_context_budget_ceiling(
    cfg: &mut CompactionConfig,
    context_budget: Option<usize>,
) {
    let Some(budget) = context_budget.filter(|&b| b > 0) else {
        return;
    };
    cfg.context_window = if cfg.context_window == 0 {
        budget
    } else {
        cfg.context_window.min(budget)
    };
    if cfg.keep_recent_tokens > 0 {
        let input_budget = cfg.input_budget();
        cfg.keep_recent_tokens = cfg.keep_recent_tokens.min((input_budget / 2).max(1));
    }
}

/// Runtime middleware chain for one child run, rebuilt from the child's own
/// session id/store, resolved model capabilities, workspace, optional manifest
/// `context_budget`, child `SkillLoadCache`, and scoped blob store.
pub(crate) fn child_runtime_middlewares(
    context: &SubagentContext,
    scoped_blob_store: Arc<dyn BlobStore>,
    context_budget: Option<usize>,
    skill_load_cache: Option<Arc<dyn SkillLoadCache>>,
    child_hooks: loom_core::HookRegistry,
) -> (
    Vec<Arc<dyn Middleware>>,
    super::child_lifecycle::ChildModelHandles,
) {
    let catalog = match &context.services {
        Some(services) => services.build_model_catalog(&context.config),
        None => crate::config::build_catalog(&context.config),
    };
    let runtime = context.config.runtime_config();
    let model_info = context
        .model_info
        .clone()
        .or_else(|| {
            loom_runtime::lookup_model_for_provider(
                &runtime,
                &catalog,
                &context.provider_name,
                &context.model,
            )
            .cloned()
        })
        .or_else(|| catalog.get(&context.model).cloned())
        .unwrap_or_else(|| config::fallback_model_info(&context.model, &context.provider_name));
    let media_caps = Arc::new(std::sync::RwLock::new(
        model_info.effective_capabilities().clone(),
    ));
    let mut initial_compaction =
        config::compaction_config_for_model_info(&model_info, &context.config);
    apply_context_budget_ceiling(&mut initial_compaction, context_budget);
    let compaction_cfg = Arc::new(std::sync::RwLock::new(initial_compaction));
    let retry_config = context.config.retry.resolved();
    let cache_prefix = loom_runtime::SummarizerCachePrefix {
        tools: context.toolkit.active_definitions(),
        system: None,
        prompt_cache_key: Some(loom_runtime::deterministic_session_cache_key(
            &context.session_id,
        )),
    };
    let summarizer: Arc<dyn Summarizer> = match &context.services {
        Some(services) => {
            let resolved = crate::config::ResolvedModel {
                model: context.model.clone(),
                provider: context.provider_name.clone(),
                base_url: None,
                params: context.params.clone(),
                info: model_info.clone(),
            };
            services.summarizer_with_cache_prefix(
                context.provider.clone(),
                &resolved,
                context.budget.clone(),
                None,
                Some(retry_config),
                Some(cache_prefix),
            )
        }
        None => Arc::new(
            ProviderSummarizer::new(
                context.provider.clone(),
                context.model.clone(),
                context.params.clone(),
            )
            .with_budget(context.budget.clone())
            .with_retry(retry_config)
            .with_cache_prefix(cache_prefix),
        ),
    };
    let shared_summarizer = Arc::new(std::sync::RwLock::new(summarizer));
    let handles = SubagentHost::context_model_handles(
        context,
        Arc::clone(&media_caps),
        Arc::clone(&compaction_cfg),
        Arc::clone(&shared_summarizer),
        context_budget,
    );
    let blob_store = scoped_blob_store;
    // Mirrors `session_build::runtime_middlewares` order with child-bound
    // components: media resolution and capability gating, retry, compaction
    // against the child session, shared budget, output-budget artifacts in the
    // child workspace, then inherited extension middlewares.
    let disabled = context.config.disabled_builtins();
    let mut child_compaction_middlewares = loom_core::MiddlewareRegistry::new();
    for middleware in &context.middlewares {
        child_compaction_middlewares.add(Arc::clone(middleware));
    }
    let mut middlewares: Vec<Arc<dyn Middleware>> = Vec::new();
    if !disabled.is_middleware("media") {
        middlewares.push(Arc::new(MediaMiddleware::with_shared_capabilities(
            blob_store.clone(),
            media_caps,
        )));
    }
    if !disabled.is_middleware("retry") {
        middlewares.push(Arc::new(RetryMiddleware::new(
            context.config.retry.resolved(),
        )));
    }
    if !disabled.is_middleware("compaction") {
        let initial_summarizer = shared_summarizer
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let initial_compaction_cfg = compaction_cfg
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let base_handler: Arc<dyn CompactionHandler> = Arc::new(
            CodingCompactionHandler::new(
                context.store.clone(),
                context.session_id.clone(),
                initial_compaction_cfg,
                initial_summarizer,
            )
            .with_shared_config(compaction_cfg)
            .with_shared_summarizer(shared_summarizer)
            .with_middlewares(child_compaction_middlewares)
            .with_hooks(child_hooks.clone()),
        );
        let handler: Arc<dyn CompactionHandler> = match skill_load_cache {
            Some(cache) => Arc::new(CacheClearingCompactionHandler::new(base_handler, cache)),
            None => base_handler,
        };
        middlewares.push(Arc::new(
            CompactionMiddleware::new(handler).with_hooks(child_hooks),
        ));
    }
    if let Some(budget) = &context.budget
        && !disabled.is_middleware("budget")
    {
        middlewares.push(Arc::new(BudgetMiddleware::new(Arc::clone(budget))));
    }
    if let Some(max_output_chars) = context.config.resolved_output_budget_chars()
        && max_output_chars > 0
        && !disabled.is_middleware("output_budget")
    {
        middlewares.push(Arc::new(OutputBudgetMiddleware::new(
            OutputBudgetConfig::new(max_output_chars),
            Some(blob_store),
        )));
    }
    middlewares.extend(context.middlewares.iter().cloned());
    (middlewares, handles)
}

use loom_core::RetryMiddleware;

pub(crate) struct ChildRequestWiring {
    pub(crate) projector: Arc<loom_runtime::RuntimeRequestProjector>,
    pub(crate) request_hook: Arc<loom_runtime::RuntimeRequestHook>,
    pub(crate) s3_budget: Arc<std::sync::Mutex<loom_runtime::S3BudgetConfig>>,
    pub(crate) provenance_formatter:
        Arc<std::sync::Mutex<Option<Arc<dyn loom_runtime::ProvenanceFormatter>>>>,
}

/// Wire request projection, S3 budget gating, provenance escaping, and
/// deterministic `prompt_cache_key` tagging for a child run to match main
/// `RuntimeSession` behavior.
pub(crate) fn child_request_wiring(
    context: &SubagentContext,
    child_session_id: &str,
    child_provider_name: &str,
    child_model: &str,
    child_params: &ModelParams,
    compaction_config: &CompactionConfig,
) -> ChildRequestWiring {
    let session_id_shared = Arc::new(std::sync::Mutex::new(child_session_id.to_string()));
    let s3_budget = Arc::new(std::sync::Mutex::new(
        loom_runtime::S3BudgetConfig::default(),
    ));
    let formatter: Arc<dyn loom_runtime::ProvenanceFormatter> =
        Arc::new(loom_runtime::DefaultProvenanceFormatter);
    let provenance_formatter = Arc::new(std::sync::Mutex::new(Some(Arc::clone(&formatter))));
    let projector = Arc::new(
        loom_runtime::RuntimeRequestProjector::new(
            Arc::clone(&context.store),
            Arc::clone(&session_id_shared),
            context.config.media.resolved_max_context_images(),
        )
        .with_media_hysteresis_slack(context.config.media.resolved_media_hysteresis_slack())
        .with_provenance_formatter(Some(formatter)),
    );
    projector.sync_toolkit_compactability(&context.toolkit);
    let gen_toolkit = context.toolkit.clone();
    projector
        .set_catalog_generation_reader(Some(Arc::new(move || gen_toolkit.catalog_generation())));
    let mut budget = compaction_config.context_budget();
    if let Some(max_tokens) = child_params.max_tokens {
        budget = budget.with_max_output_tokens(Some(max_tokens as usize));
    }
    let input_limit = budget.input_limit();
    let soft_limit = budget.soft_limit();
    projector.set_input_limit_tokens((input_limit > 0).then_some(input_limit));
    projector.set_soft_limit_tokens((soft_limit > 0).then_some(soft_limit));
    projector.set_compaction_middleware_disabled(
        context
            .config
            .disabled_builtins()
            .is_middleware("compaction"),
    );
    projector.set_staged_commit(true);
    let model_info = context
        .model_info
        .clone()
        .unwrap_or_else(|| config::fallback_model_info(child_model, child_provider_name));
    let resolved = config::ResolvedModel {
        model: child_model.to_string(),
        provider: child_provider_name.to_string(),
        base_url: None,
        params: child_params.clone(),
        info: model_info,
    };
    let prompt_cache_enabled =
        loom_runtime::effective_prompt_cache(&context.config.runtime_config(), &resolved);
    let request_hook = Arc::new(loom_runtime::RuntimeRequestHook::new(
        Arc::clone(&projector),
        Arc::clone(&s3_budget),
        Arc::clone(&provenance_formatter),
        session_id_shared,
        prompt_cache_enabled,
    ));
    ChildRequestWiring {
        projector,
        request_hook,
        s3_budget,
        provenance_formatter,
    }
}

pub(crate) fn wrap_child_tool(
    tool: Arc<dyn Tool>,
    config: &crate::config::Config,
) -> Arc<dyn Tool> {
    if config.tools.default_timeout_ms.is_some() || !config.tools.timeouts.is_empty() {
        let timeout = config.tools.resolve_timeout(tool.name());
        return Arc::new(crate::tools::TimeoutTool::new(tool, timeout));
    }
    tool
}

pub(crate) fn workspace_tool(
    name: &str,
    workspace: &Path,
    image_config: crate::tools::ImageProcessingConfig,
    config: &crate::config::Config,
) -> Option<Arc<dyn Tool>> {
    let tool: Arc<dyn Tool> = match name {
        "read" => Arc::new(crate::tools::ReadTool::with_image_config(
            workspace.to_path_buf(),
            image_config,
        )),
        "write" => Arc::new(crate::tools::WriteTool::new(workspace.to_path_buf())),
        "edit" => Arc::new(crate::tools::EditTool::new(workspace.to_path_buf())),
        "bash" => Arc::new(crate::tools::BashTool::new(workspace.to_path_buf())),
        "glob" => Arc::new(crate::tools::GlobTool::new(workspace.to_path_buf())),
        "grep" => Arc::new(crate::tools::GrepTool::new(workspace.to_path_buf())),
        _ => return None,
    };
    Some(wrap_child_tool(tool, config))
}

pub(crate) fn child_lifecycle_target(
    host: &SubagentHost,
    parent_context: &SubagentContext,
    child_session_id: &str,
    child_workspace: &Path,
    child_model: &str,
) -> Option<(
    Arc<loom_ext_host::CompositeExtensionHost>,
    AbiExecutionScope,
)> {
    let extension_host = host.extension_host()?;
    let root_session_id = host
        .snapshot()
        .map(|root| root.session_id)
        .unwrap_or_else(|| parent_context.session_id.clone());
    let scope = AbiExecutionScope::child(
        &AbiExecutionScope::root(&parent_context.session_id)
            .with_workspace(parent_context.workspace.clone())
            .with_model(parent_context.model.clone()),
        child_session_id,
    )
    .with_agent_id(child_session_id)
    .with_workspace(child_workspace.to_path_buf())
    .with_model(child_model.to_string())
    .with_trigger("subagent")
    .with_host_metadata(
        "root_session_id",
        serde_json::Value::String(root_session_id),
    );
    Some((extension_host, scope))
}

pub(crate) fn child_agent_event_to_lifecycle(
    event: &loom_core::AgentEvent,
    child_model: &str,
) -> Option<loom_ext::abi::LifecycleEvent> {
    use loom_core::{AgentEvent, Role};
    use loom_ext::abi::LifecycleEvent;
    match event {
        AgentEvent::MessageStart { message } if message.role == Role::Assistant => {
            Some(LifecycleEvent::ModelCallStart {
                model: child_model.to_string(),
            })
        }
        AgentEvent::MessageEnd { message } if message.role == Role::Assistant => {
            Some(LifecycleEvent::ModelCallEnd {
                message: message.clone(),
            })
        }
        AgentEvent::ToolExecutionStart {
            tool_call_id,
            tool_name,
            arguments,
        } => Some(LifecycleEvent::ToolCallStart {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            arguments: arguments.clone(),
        }),
        AgentEvent::ToolExecutionEnd {
            tool_call_id,
            tool_name,
            is_error,
            ..
        } => Some(LifecycleEvent::ToolCallEnd {
            tool_call_id: tool_call_id.clone(),
            tool_name: tool_name.clone(),
            is_error: *is_error,
        }),
        _ => None,
    }
}

pub(crate) async fn forward_child_lifecycle(
    host: &loom_ext_host::CompositeExtensionHost,
    event: &loom_core::AgentEvent,
    child_model: &str,
    scope: &AbiExecutionScope,
) {
    if let Some(lifecycle) = child_agent_event_to_lifecycle(event, child_model) {
        let _ = host.dispatch_lifecycle(lifecycle, scope.clone()).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::{
        Agent, AgentInput, CancellationToken, Hook, HookPoint, HookRegistration, HookRegistry,
        Message, ModelEvent, PermissionMode, Toolkit,
    };
    use loom_session::{EntryKind, SessionStore};
    use loom_testing::{MemoryBlobStore, MemorySessionStore, ScriptedProvider};

    struct AuditClaimHook;

    #[async_trait::async_trait]
    impl Hook for AuditClaimHook {
        async fn compact_summary(
            &self,
            _messages: &[Message],
        ) -> Result<Option<String>, LoomError> {
            Ok(Some("shared-child-summary".to_string()))
        }
    }

    #[tokio::test]
    async fn child_runtime_middlewares_shares_hook_registry_audit_with_child_agent() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn SessionStore> = Arc::new(MemorySessionStore::new());
        let created = store.create().unwrap();
        let child_id = created.id.clone();
        for msg in [
            Message::user("old child turn prompt ".repeat(20)),
            Message::assistant_text("old child turn reply ".repeat(20)),
            Message::user("recent child turn prompt"),
            Message::assistant_text("recent child turn reply"),
        ] {
            store
                .append(&child_id, EntryKind::Message { message: msg })
                .unwrap();
        }
        let provider: Arc<dyn ModelProvider> =
            Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
                Message::assistant_text("child done"),
            )]]));
        let mut config = crate::config::Config {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            compaction: Some(crate::config::CompactionSettings {
                reserve_ratio: Some(0.0),
                keep_turns: Some(1),
                keep_recent_tokens: None,
            }),
            ..crate::config::Config::default()
        };
        config.models.insert(
            "test-model".to_string(),
            crate::config::ModelOverride {
                provider: Some("openai".to_string()),
                context_window: Some(64),
                max_output_tokens: Some(32),
                ..Default::default()
            },
        );
        let context = SubagentContext {
            workspace: dir.path().to_path_buf(),
            services: None,
            store: Arc::clone(&store),
            provider: Arc::clone(&provider),
            provider_name: "openai".to_string(),
            model: "test-model".to_string(),
            params: ModelParams::default(),
            config,
            session_id: child_id.clone(),
            permission_snapshot: crate::permission::CodingPermissionSnapshot::new(
                PermissionMode::BYPASS.into(),
                Vec::new(),
                crate::permission::PlanModeState::new(dir.path(), &child_id),
            ),
            resources_snapshot: loom_resources::ResourceSnapshotHandle::from_resource_set(
                Arc::new(loom_resources::ResourceSet::default()),
            ),
            skills_config: loom_runtime::SkillsRuntimeConfig::default(),
            skill_allowlist: None,
            skill_tool_excluded: false,
            toolkit: Toolkit::new(Vec::new(), Vec::new()),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            context_hook: None,
            provider_resolver: None,
            notifications: None,
            budget: None,
            extension_definitions: Vec::new(),
            model_info: None,
            builtin_tool_names: std::collections::HashSet::new(),
            extension_hooks: HookRegistry::new(),
            extension_set: None,
            mcp_servers_snapshot: None,
            user_mcp_servers: None,
            parent_prompt_sections: None,
            resolved_rules: Vec::new(),
        };

        let child_hooks = HookRegistry::new();
        let _sub = child_hooks.register(
            Arc::new(AuditClaimHook),
            HookRegistration::new("shared-child-hook"),
        );
        let (middlewares, _handles) = child_runtime_middlewares(
            &context,
            Arc::new(MemoryBlobStore::new()),
            None,
            None,
            child_hooks.clone(),
        );
        let mut builder = Agent::builder(provider, "test-model".to_string())
            .hooks(child_hooks.clone())
            .permission_mode(PermissionMode::BYPASS.into());
        for mw in middlewares {
            builder = builder.middleware(mw);
        }
        let agent = builder.build();
        let initial = store.load(&child_id).unwrap().project().unwrap();
        let (mut stream, _steer) = agent
            .start(
                initial,
                AgentInput::text("trigger child compact"),
                CancellationToken::new(),
            )
            .unwrap();
        while futures::StreamExt::next(&mut stream).await.is_some() {}

        let summary = child_hooks.dispatch_summary();
        assert!(
            summary
                .dispatches_by_point
                .get(HookPoint::TurnStart.as_str())
                .copied()
                .unwrap_or(0)
                >= 1,
            "shared child HookRegistry must observe Agent turn.start: {summary:?}"
        );
        assert!(
            summary
                .dispatches_by_point
                .get(HookPoint::CompactBefore.as_str())
                .copied()
                .unwrap_or(0)
                >= 1,
            "shared child HookRegistry must observe CompactionMiddleware compact.before: {summary:?}"
        );
        assert!(
            summary
                .dispatches_by_point
                .get(HookPoint::CompactSummary.as_str())
                .copied()
                .unwrap_or(0)
                >= 1,
            "shared child HookRegistry must observe CodingCompactionHandler compact.summary: {summary:?}"
        );
        assert!(
            summary
                .dispatches_by_point
                .get(HookPoint::CompactAfter.as_str())
                .copied()
                .unwrap_or(0)
                >= 1,
            "shared child HookRegistry must observe CompactionMiddleware compact.after: {summary:?}"
        );
    }
}
