//! Child context derivation from the immediate parent's effective state.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use loom_artifacts::{
    BlobStore, ContextHandleRef, OutputBudgetConfig, OutputBudgetMiddleware,
    extract_context_handle_refs,
};
use loom_compaction::{CompactionHandler, CompactionMiddleware};
use loom_core::{
    ContentBlock, HookRegistry, LoomError, MediaSource, Middleware, RetryMiddleware, Tool,
    ToolExposure, ToolOrigin, ToolScope, Toolkit,
};
use loom_ext::abi::AbiExecutionScope;
use loom_providers::ModelInfo;
use loom_runtime::tools::ToolSearchTool;
use loom_runtime::{ContextReadTool, ContextSearchTool};
use loom_session::{EntryKind, Summarizer};
use loom_subagent::{
    ChildContextManifest, ChildDerivationOptions, CoordinatorHandler, DELEGATE_TOOL_NAME,
    ParentContext, RESPOND_TO_COORDINATOR_TOOL_NAME, RespondToCoordinatorTool, ScopedBlobStore,
    ScopedHandlePolicy, SubagentDefinition, SubagentPermissionSnapshot,
    derive_child_context as host_derive_child,
};

use crate::artifacts::FileBlobStore;
use crate::budget::BudgetMiddleware;
use crate::compaction::{CodingCompactionHandler, ProviderSummarizer};
use crate::config;
use crate::media::MediaMiddleware;
use crate::tools::{
    DelegateTool, SEND_MESSAGE_TOOL_NAME, STOP_SUBAGENT_TOOL_NAME, SendMessageTool,
    StopSubagentTool,
};

use super::{SubagentContext, SubagentHost};
use crate::session_build::BUILTIN_ORIGINS_TRACKED;

/// Coding-agent-specific interactive or workflow tools excluded from subagents.
const CODING_SUBAGENT_EXCLUDED_TOOLS: [&str; 3] = ["ask_user", "enter_plan_mode", "exit_plan_mode"];

const HOST_DELEGATION_TOOL_NAMES: [&str; 3] = [
    DELEGATE_TOOL_NAME,
    SEND_MESSAGE_TOOL_NAME,
    STOP_SUBAGENT_TOOL_NAME,
];

fn collect_block_handles(blocks: &[ContentBlock], policy: &ScopedHandlePolicy) {
    for block in blocks {
        match block {
            ContentBlock::Text { text } => {
                policy.allow_handles(extract_context_handle_refs(text));
            }
            ContentBlock::Hint { hint } => {
                policy.allow_handles(extract_context_handle_refs(hint));
            }
            ContentBlock::ToolResult { content, .. } => {
                collect_block_handles(content, policy);
            }
            ContentBlock::Media {
                source: MediaSource::Artifact(reference),
                ..
            } => {
                policy.allow_handle(ContextHandleRef::Blob(reference.id.clone()));
            }
            _ => {}
        }
    }
}

/// Build the fail-closed handle policy and scoped blob store for one child run.
///
/// The policy starts exclusively from `manifest.context_refs`. When resuming an
/// existing child session (`seed_existing_session`), entries and artifact
/// handles already persisted inside that child's own session log are also
/// authorized so the child keeps access to its own prior turns and spilled
/// artifacts without widening access to parent blobs.
pub(crate) fn prepare_child_handle_scope(
    parent: &SubagentContext,
    child_session_id: &str,
    child_workspace: &Path,
    manifest: Option<&ChildContextManifest>,
    seed_existing_session: bool,
) -> (ScopedHandlePolicy, Arc<dyn BlobStore>) {
    let policy = ScopedHandlePolicy::from_manifest(manifest);
    if seed_existing_session && let Ok(session) = parent.store.load(child_session_id) {
        for entry in &session.entries {
            policy.allow_handle(ContextHandleRef::SessionEntry(entry.id.clone()));
            // Only extract blob handles from non-assistant messages (tool
            // receipts and user/media attachments) so model-authored assistant
            // text cannot smuggle an unauthorized parent SHA-256 across resume.
            if let EntryKind::Message { message } = &entry.kind
                && message.role != loom_core::Role::Assistant
            {
                collect_block_handles(&message.content, &policy);
            }
        }
    }
    let raw_blob_store: Arc<dyn BlobStore> = match &parent.services {
        Some(services) => services.blob_store_for_workspace(child_workspace),
        None => Arc::new(FileBlobStore::for_layout(&config::workspace_layout(
            child_workspace,
        ))),
    };
    let scoped: Arc<dyn BlobStore> = Arc::new(ScopedBlobStore::new(raw_blob_store, policy.clone()));
    (policy, scoped)
}

/// Derive a child's effective context from the immediate parent's context.
/// Filtering, permission narrowing, workspace selection, and model resolution
/// all start from the parent's already-narrowed values rather than the root.
pub(crate) fn derive_child_context(
    host: &SubagentHost,
    parent: &SubagentContext,
    child_session_id: &str,
    definition: &SubagentDefinition,
    depth: usize,
    worktree_path: Option<&Path>,
) -> Result<SubagentContext, LoomError> {
    let child_workspace = worktree_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| parent.workspace.clone());
    let (handle_policy, scoped_blob_store) =
        prepare_child_handle_scope(parent, child_session_id, &child_workspace, None, false);
    derive_child_context_with_scope(
        host,
        parent,
        child_session_id,
        definition,
        depth,
        worktree_path,
        &handle_policy,
        &scoped_blob_store,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn derive_child_context_with_scope(
    host: &SubagentHost,
    parent: &SubagentContext,
    child_session_id: &str,
    definition: &SubagentDefinition,
    depth: usize,
    worktree_path: Option<&Path>,
    handle_policy: &ScopedHandlePolicy,
    scoped_blob_store: &Arc<dyn BlobStore>,
) -> Result<SubagentContext, LoomError> {
    let max_depth = host.runtime().limits().max_depth;
    let child_workspace = worktree_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| parent.workspace.clone());
    let image_config = crate::tools::image_config_from_media(&parent.config.media);
    let mut parent_tools = parent.toolkit.active_tools_with_origins();
    let mut seen_parent_tools: HashSet<String> = parent_tools
        .iter()
        .map(|(tool, _)| tool.name().to_string())
        .collect();
    for (tool, origin) in parent.toolkit.nested_tools_with_origins() {
        if tool.exposure() == ToolExposure::Deferred
            && seen_parent_tools.insert(tool.name().to_string())
        {
            parent_tools.push((tool, origin));
        }
    }
    let legacy_empty_parent = parent_tools.is_empty();
    // Legacy hand-built test contexts do not populate origin tracking; treat
    // an absent set as all-built-in so existing host tests keep working. The
    // sentinel distinguishes a tracked session where every stock name was
    // overridden (no built-ins) from that legacy case.
    let origins_tracked = !parent.builtin_tool_names.is_empty();
    let no_builtins = parent.builtin_tool_names.contains(BUILTIN_ORIGINS_TRACKED);
    let is_parent_builtin =
        |name: &str| !origins_tracked || (!no_builtins && parent.builtin_tool_names.contains(name));
    let delegate_tool: Arc<dyn Tool> = wrap_child_tool(
        Arc::new(
            DelegateTool::at_depth(host.clone(), depth)
                .with_parent_session(child_session_id.to_string()),
        ),
        &parent.config,
    );
    let send_message_tool: Arc<dyn Tool> = wrap_child_tool(
        Arc::new(
            SendMessageTool::new(host.clone()).with_caller_session(child_session_id.to_string()),
        ),
        &parent.config,
    );
    let stop_subagent_tool: Arc<dyn Tool> = wrap_child_tool(
        Arc::new(
            StopSubagentTool::new(host.clone()).with_caller_session(child_session_id.to_string()),
        ),
        &parent.config,
    );

    let permission_snapshot = parent
        .permission_snapshot
        .narrowed_by_mode(definition.permission_mode.as_ref());

    let catalog = match &parent.services {
        Some(services) => services.build_model_catalog(&parent.config),
        None => crate::config::build_catalog(&parent.config),
    };
    let (provider, provider_name, model, params, model_info): (_, _, _, _, ModelInfo) =
        match definition.model.as_deref() {
            Some(reference) => {
                let resolved = crate::config::resolve_subagent_model(
                    &parent.config,
                    &catalog,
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
                let model_info = parent
                    .model_info
                    .clone()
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

    let parent_scope = AbiExecutionScope::root(&parent.session_id)
        .with_workspace(parent.workspace.clone())
        .with_model(parent.model.clone());
    let child_scope = AbiExecutionScope::child(&parent_scope, child_session_id)
        .with_agent_id(child_session_id)
        .with_workspace(child_workspace.clone())
        .with_model(model.clone())
        .with_trigger("subagent")
        .with_host_metadata(
            "permission_mode",
            serde_json::Value::String(permission_snapshot.mode().as_str().to_string()),
        )
        .with_host_metadata(
            "plan_mode",
            serde_json::Value::Bool(parent.permission_snapshot.is_plan_mode()),
        );
    let root_session_id = host
        .snapshot()
        .map(|root| root.session_id)
        .unwrap_or_else(|| parent.session_id.clone());
    let child_scope = child_scope.with_host_metadata(
        "root_session_id",
        serde_json::Value::String(root_session_id),
    );
    let child_scoped = parent
        .extension_set
        .as_ref()
        .map(|extension_host| extension_host.scoped_contributions(child_scope.clone()));
    let child_hook_scoped = parent
        .extension_set
        .as_ref()
        .map(|extension_host| extension_host.scoped_contributions(child_scope.clone()));
    let parent_extension_tool_names: HashSet<String> = parent
        .extension_set
        .as_ref()
        .map(|extension_host| {
            extension_host
                .contributions()
                .tools()
                .map(|tool| tool.tool.name().to_string())
                .collect()
        })
        .unwrap_or_default();
    let child_extension_tools: HashMap<String, (Arc<dyn Tool>, ToolOrigin)> = child_scoped
        .as_ref()
        .map(|set| {
            set.tools()
                .map(|tool| {
                    (
                        tool.tool.name().to_string(),
                        (Arc::clone(&tool.tool), tool.to_tool_origin()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let mut assembled_pairs: Vec<(Arc<dyn Tool>, ToolOrigin)> =
        Vec::with_capacity(parent_tools.len() + 4);
    if legacy_empty_parent {
        assembled_pairs.push((delegate_tool.clone(), ToolOrigin::Builtin));
        assembled_pairs.push((send_message_tool.clone(), ToolOrigin::Builtin));
        assembled_pairs.push((stop_subagent_tool.clone(), ToolOrigin::Builtin));
    }
    let mut placed_coordination = HashSet::new();
    for (tool, origin) in &parent_tools {
        let name = tool.name();
        if name == RESPOND_TO_COORDINATOR_TOOL_NAME {
            // Always reinjected below with the child's own session id.
            continue;
        }
        if parent.extension_set.is_some() && parent_extension_tool_names.contains(name) {
            if tool.scope() == ToolScope::Main {
                continue;
            }
            if let Some((scoped_tool, scoped_origin)) = child_extension_tools.get(name) {
                assembled_pairs.push((scoped_tool.clone(), scoped_origin.clone()));
            }
            continue;
        }
        if name == DELEGATE_TOOL_NAME
            || name == SEND_MESSAGE_TOOL_NAME
            || name == STOP_SUBAGENT_TOOL_NAME
        {
            if !placed_coordination.insert(name.to_string()) {
                continue;
            }
            if !is_parent_builtin(name) {
                assembled_pairs.push((tool.clone(), origin.clone()));
            } else if name == DELEGATE_TOOL_NAME {
                assembled_pairs.push((delegate_tool.clone(), ToolOrigin::Builtin));
            } else if name == SEND_MESSAGE_TOOL_NAME {
                assembled_pairs.push((send_message_tool.clone(), ToolOrigin::Builtin));
            } else {
                assembled_pairs.push((stop_subagent_tool.clone(), ToolOrigin::Builtin));
            }
            continue;
        }
        if name == "context_read" && is_parent_builtin(name) {
            let reader: Arc<dyn Tool> = wrap_child_tool(
                Arc::new(
                    ContextReadTool::new(
                        parent.store.clone(),
                        Arc::new(Mutex::new(child_session_id.to_string())),
                        Some(scoped_blob_store.clone()),
                    )
                    .with_access_policy(handle_policy.as_access_policy()),
                ),
                &parent.config,
            );
            assembled_pairs.push((reader, origin.clone()));
            continue;
        }
        if name == "context_search" && is_parent_builtin(name) {
            let searcher: Arc<dyn Tool> = wrap_child_tool(
                Arc::new(ContextSearchTool::new(
                    parent.store.clone(),
                    Arc::new(Mutex::new(child_session_id.to_string())),
                )),
                &parent.config,
            );
            assembled_pairs.push((searcher, origin.clone()));
            continue;
        }
        if worktree_path.is_some()
            && is_parent_builtin(name)
            && let Some(rebound) =
                workspace_tool(name, &child_workspace, image_config, &parent.config)
        {
            assembled_pairs.push((rebound, origin.clone()));
        } else {
            assembled_pairs.push((tool.clone(), origin.clone()));
        }
    }
    // Preserve deferred exposure discipline: unselected deferred tools stay
    // inactive in the child toolkit until discovered via `tool_search` or
    // explicitly selected in `definition.tools` inside `host_derive_child`.
    let parent_toolkit = Toolkit::new_with_origins(assembled_pairs, Vec::new());
    let handler_host = host.clone();
    let handler_child_id = child_session_id.to_string();
    let coordinator_handler: CoordinatorHandler =
        Arc::new(move |text: String| handler_host.report_to_parent(&handler_child_id, &text));
    let respond: Arc<dyn Tool> = wrap_child_tool(
        Arc::new(RespondToCoordinatorTool::new(
            child_session_id,
            coordinator_handler,
        )),
        &parent.config,
    );
    let derivation_options = ChildDerivationOptions::default()
        .with_depth(depth)
        .with_max_depth(max_depth)
        .with_framework_excluded(&CODING_SUBAGENT_EXCLUDED_TOOLS)
        .with_delegation_tool_names(&HOST_DELEGATION_TOOL_NAMES);
    // The generic snapshot mirrors coding-agent's mode and live plan flag for
    // structural derivation only; the returned policy is discarded because
    // CodingPermissionSnapshot owns the live plan state and plan-file overlay.
    let parent_permission = SubagentPermissionSnapshot::new(
        parent.permission_snapshot.mode().clone(),
        Vec::new(),
        parent.permission_snapshot.is_plan_mode(),
    )
    .with_plan_ask_predicate(
        |request| request.tool_name == "exit_plan_mode",
        "approve plan before leaving plan mode",
    )
    .with_workspace_root(parent.workspace.clone())
    .with_protected_paths(parent.permission_snapshot.protected_paths().iter().cloned());
    let parent_context = ParentContext {
        session_id: parent.session_id.clone(),
        permission_snapshot: parent_permission,
        toolkit: parent_toolkit,
        hooks: parent.hooks.clone(),
        middlewares: parent.middlewares.clone(),
    };
    let derived = host_derive_child(
        &parent_context,
        child_session_id,
        definition,
        &derivation_options,
        respond,
    )?;
    let child_toolkit = if derived.toolkit.origin_of("tool_search") == Some(ToolOrigin::Builtin) {
        let search_tool: Arc<dyn Tool> = wrap_child_tool(
            Arc::new(ToolSearchTool::new(derived.toolkit.clone())),
            &parent.config,
        );
        derived.toolkit.with_replaced_tool(search_tool)
    } else {
        derived.toolkit
    };
    let builtin_tool_names: HashSet<String> = child_toolkit
        .all_tools_with_origins()
        .into_iter()
        .map(|(tool, _)| tool.name().to_string())
        .filter(|name| name == RESPOND_TO_COORDINATOR_TOOL_NAME || is_parent_builtin(name))
        .collect();

    let context_hook = parent
        .context_hook
        .as_ref()
        .map(|template| Arc::new(template.for_workspace(&child_workspace)));
    let (extension_hooks, middlewares) = match &child_hook_scoped {
        Some(scoped) => {
            let mut extension_hooks = HookRegistry::new();
            for hook in scoped.hooks() {
                extension_hooks.add(Arc::clone(hook));
            }
            let middlewares = scoped
                .middlewares()
                .map(|m| Arc::clone(&m.middleware))
                .collect();
            (extension_hooks, middlewares)
        }
        None => (parent.extension_hooks.clone(), derived.middlewares),
    };

    Ok(SubagentContext {
        workspace: child_workspace,
        store: parent.store.clone(),
        services: parent.services.clone(),
        provider,
        provider_name,
        model,
        params,
        model_info: Some(model_info),
        config: parent.config.clone(),
        session_id: child_session_id.to_string(),
        permission_snapshot,
        resources: parent.resources.clone(),
        toolkit: child_toolkit,
        builtin_tool_names,
        // `hooks` carries only stateless shared hooks; the workspace-bound
        // context hook lives in `context_hook` and is rebuilt for each
        // descendant so ancestor workspaces are never re-applied.
        hooks: derived.hooks,
        // Only stateless extension middlewares are inherited; child run
        // middlewares are rebuilt from this context's own bindings.
        middlewares,
        context_hook,
        provider_resolver: parent.provider_resolver.clone(),
        notifications: parent.notifications.clone(),
        budget: parent.budget.clone(),
        extension_definitions: parent.extension_definitions.clone(),
        extension_hooks,
        extension_set: parent.extension_set.clone(),
    })
}

/// Runtime middleware chain for one child run, rebuilt from the child's own
/// session id/store, resolved model capabilities, workspace, and scoped blob
/// store.
pub(crate) fn child_runtime_middlewares(
    context: &SubagentContext,
    scoped_blob_store: Arc<dyn BlobStore>,
) -> Vec<Arc<dyn Middleware>> {
    let catalog = match &context.services {
        Some(services) => services.build_model_catalog(&context.config),
        None => crate::config::build_catalog(&context.config),
    };
    let model_info = context
        .model_info
        .clone()
        .or_else(|| catalog.get(&context.model).cloned())
        .unwrap_or_else(|| config::fallback_model_info(&context.model, &context.provider_name));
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
        middlewares.push(Arc::new(MediaMiddleware::new(
            blob_store.clone(),
            model_info.effective_capabilities().clone(),
        )));
    }
    if !disabled.is_middleware("retry") {
        middlewares.push(Arc::new(RetryMiddleware::new(
            context.config.retry.resolved(),
        )));
    }
    if !disabled.is_middleware("compaction") {
        let summarizer: Arc<dyn Summarizer> = match &context.services {
            Some(services) => {
                let resolved = crate::config::ResolvedModel {
                    model: context.model.clone(),
                    provider: context.provider_name.clone(),
                    base_url: None,
                    params: context.params.clone(),
                    info: model_info.clone(),
                };
                services.summarizer(
                    context.provider.clone(),
                    &resolved,
                    context.budget.clone(),
                    None,
                )
            }
            None => Arc::new(
                ProviderSummarizer::new(
                    context.provider.clone(),
                    context.model.clone(),
                    context.params.clone(),
                )
                .with_budget(context.budget.clone()),
            ),
        };
        let handler: Arc<dyn CompactionHandler> = Arc::new(
            CodingCompactionHandler::new(
                context.store.clone(),
                context.session_id.clone(),
                config::compaction_config_for_model_info(&model_info, &context.config),
                summarizer,
            )
            .with_middlewares(child_compaction_middlewares),
        );
        middlewares.push(Arc::new(CompactionMiddleware::new(handler)));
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
    middlewares
}

fn wrap_child_tool(tool: Arc<dyn Tool>, config: &crate::config::Config) -> Arc<dyn Tool> {
    if config.tools.default_timeout_ms.is_some() || !config.tools.timeouts.is_empty() {
        let timeout = config.tools.resolve_timeout(tool.name());
        return Arc::new(crate::tools::TimeoutTool::new(tool, timeout));
    }
    tool
}

fn workspace_tool(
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
    use std::path::PathBuf;

    use async_trait::async_trait;
    use loom_core::{
        CancellationToken, ModelParams, ModelProvider, PermissionMode, ToolContext, ToolResult,
    };
    use loom_resources::ResourceSet;
    use loom_session::FileSessionStore;
    use loom_testing::ScriptedProvider;
    use serde_json::{Value, json};

    use crate::extensions::ExtensionToolSet;
    use crate::permission::{CodingPermissionSnapshot, PlanModeState};
    use crate::session_build::{AssembledTools, assemble_tools};

    struct ExtensionTool {
        name: &'static str,
        workspace: PathBuf,
    }

    #[async_trait]
    impl Tool for ExtensionTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "extension stub"
        }

        fn parameters(&self) -> Value {
            json!({"type": "object"})
        }

        async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::text(format!(
                "extension:{}:{}",
                self.name,
                self.workspace.display()
            ))
        }
    }

    fn tool_ctx(name: &str) -> ToolContext {
        ToolContext {
            call_id: "call-1".into(),
            tool_name: name.into(),
            cancel: CancellationToken::new(),
            updates: None,
            nested_depth: 0,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn child_worktree_keeps_extension_tools_when_every_builtin_is_overridden() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("parent");
        let worktree = dir.path().join("child");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        let names = ["read", "write", "edit", "bash", "glob", "grep"];
        let extension_tools: Vec<(Arc<dyn Tool>, ToolOrigin)> = names
            .iter()
            .map(|name| {
                (
                    Arc::new(ExtensionTool {
                        name,
                        workspace: workspace.clone(),
                    }) as Arc<dyn Tool>,
                    ToolOrigin::extension("test-extension"),
                )
            })
            .collect();
        let non_builtin_names = names.iter().map(|name| (*name).to_string()).collect();
        let config = crate::config::Config::default();
        let AssembledTools {
            tools,
            builtin_tool_names,
            ..
        } = assemble_tools(
            &workspace,
            ExtensionToolSet {
                tools: extension_tools,
                non_builtin_names,
            },
            &config,
        );
        assert!(builtin_tool_names.contains(BUILTIN_ORIGINS_TRACKED));
        let store: Arc<dyn loom_session::SessionStore> =
            Arc::new(FileSessionStore::new(workspace.join(".loom/sessions")));
        let root = store.create().unwrap();
        let provider: Arc<dyn ModelProvider> = Arc::new(ScriptedProvider::new(vec![]));
        let mut parent_config = crate::config::Config {
            model: Some("test-model".to_string()),
            provider: Some("openai".to_string()),
            ..crate::config::Config::default()
        };
        parent_config.models.insert(
            "test-model".to_string(),
            crate::config::ModelOverride {
                provider: Some("openai".to_string()),
                context_window: None,
                max_output_tokens: None,
                ..Default::default()
            },
        );
        let parent = SubagentContext {
            workspace: workspace.clone(),
            store: store.clone(),
            services: None,
            provider,
            provider_name: "openai".to_string(),
            model: "test-model".to_string(),
            params: ModelParams::default(),
            config: parent_config,
            session_id: root.id.clone(),
            permission_snapshot: CodingPermissionSnapshot::new(
                PermissionMode::new("bypass"),
                Vec::new(),
                PlanModeState::new(&workspace, &root.id),
            ),
            resources: Arc::new(ResourceSet::default()),
            toolkit: Toolkit::new(tools, Vec::new()),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            context_hook: None,
            provider_resolver: None,
            notifications: None,
            budget: None,
            extension_definitions: Vec::new(),
            model_info: None,
            builtin_tool_names,
            extension_hooks: loom_core::HookRegistry::new(),
            extension_set: None,
        };
        let host = SubagentHost::new(parent.clone()).unwrap();
        let child = derive_child_context(
            &host,
            &parent,
            "child-1",
            &SubagentDefinition::default(),
            1,
            Some(&worktree),
        )
        .unwrap();
        let write = child
            .toolkit
            .active_tools()
            .into_iter()
            .find(|tool| tool.name() == "write")
            .expect("child keeps write tool");
        let result = write.execute(json!({}), tool_ctx("write")).await;
        let text = format!("{:?}", result.content);
        assert!(
            text.contains(&format!("extension:write:{}", workspace.display())),
            "extension override must stay bound to parent workspace: {text}"
        );
        assert!(!text.contains(&worktree.display().to_string()), "{text}");
        assert!(
            !child.builtin_tool_names.contains("write"),
            "extension override must not be reclassified as built-in"
        );
    }

    struct DeriveCustomWireAdapter {
        provider: Arc<dyn ModelProvider>,
    }

    impl loom_providers::WireAdapter for DeriveCustomWireAdapter {
        fn api(&self) -> loom_providers::WireApi {
            loom_providers::WireApi::Custom("derive-wire".to_string())
        }

        fn default_models(&self) -> Vec<ModelInfo> {
            vec![
                ModelInfo::new(
                    "derive-model",
                    "derive-gw",
                    loom_providers::ModelCapabilities {
                        context_window: 16_000,
                        max_output_tokens: 2_048,
                        input_modalities: vec![loom_providers::Modality::Text],
                        output_modalities: vec![loom_providers::Modality::Text],
                        tool_call: true,
                        reasoning: false,
                        prompt_caching: false,
                        structured_output: Default::default(),
                        pricing: None,
                    },
                )
                .with_api(self.api()),
            ]
        }

        fn build(
            &self,
            _spec: &loom_providers::ProviderSpec,
        ) -> Result<Arc<dyn ModelProvider>, LoomError> {
            Ok(Arc::clone(&self.provider))
        }
    }

    #[test]
    fn child_derivation_uses_custom_provider_factory_from_services() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = dir.path().join("ws");
        std::fs::create_dir_all(&workspace).unwrap();

        let mut factory = loom_providers::ProviderFactory::builtin();
        factory.register(Arc::new(DeriveCustomWireAdapter {
            provider: Arc::new(ScriptedProvider::new(vec![])),
        }));
        let mut config = crate::config::Config {
            model: Some("gpt-4o".to_string()),
            provider: Some("openai".to_string()),
            ..crate::config::Config::default()
        };
        config.providers.insert(
            "derive-gw".to_string(),
            crate::config::ProviderSettings {
                api: Some("derive-wire".to_string()),
                ..Default::default()
            },
        );
        let services = crate::session::SessionServices::new(
            &workspace,
            crate::session::SessionOptions::new()
                .with_provider_factory(Arc::new(factory))
                .with_session_store(Arc::new(loom_testing::MemorySessionStore::new()))
                .with_blob_store(Arc::new(loom_testing::MemoryBlobStore::new()))
                .with_api_key_store(Arc::new(loom_providers::MemoryApiKeyStore::new())),
        );
        let store = services.session_store();
        let root = store.create().unwrap();
        let parent = SubagentContext {
            workspace: workspace.clone(),
            store,
            services: Some(services),
            provider: Arc::new(ScriptedProvider::new(vec![])),
            provider_name: "openai".to_string(),
            model: "gpt-4o".to_string(),
            params: ModelParams::default(),
            config,
            session_id: root.id.clone(),
            permission_snapshot: CodingPermissionSnapshot::new(
                PermissionMode::new("bypass"),
                Vec::new(),
                PlanModeState::new(&workspace, &root.id),
            ),
            resources: Arc::new(ResourceSet::default()),
            toolkit: Toolkit::new(
                vec![Arc::new(ExtensionTool {
                    name: "write",
                    workspace: workspace.clone(),
                }) as Arc<dyn Tool>],
                Vec::new(),
            ),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            context_hook: None,
            provider_resolver: None,
            notifications: None,
            budget: None,
            extension_definitions: Vec::new(),
            model_info: None,
            builtin_tool_names: HashSet::new(),
            extension_hooks: HookRegistry::new(),
            extension_set: None,
        };
        let host = SubagentHost::new(parent.clone()).unwrap();
        let definition = SubagentDefinition {
            model: Some("derive-gw/derive-model".to_string()),
            ..SubagentDefinition::default()
        };
        let child =
            derive_child_context(&host, &parent, "child-derive", &definition, 1, None).unwrap();
        assert_eq!(child.provider_name, "derive-gw");
        assert_eq!(child.model, "derive-model");
        assert_eq!(child.provider.name(), "scripted");
    }
}
