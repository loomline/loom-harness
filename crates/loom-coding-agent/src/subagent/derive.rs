//! Child context derivation from the immediate parent's effective state.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use loom_artifacts::{BlobStore, OutputBudgetConfig, OutputBudgetMiddleware};
use loom_compaction::{CompactionHandler, CompactionMiddleware};
#[cfg(feature = "scripting")]
use loom_core::ToolScope;
use loom_core::{
    HookRegistry, LoomError, Middleware, RetryMiddleware, Tool, ToolExposure, ToolOrigin, Toolkit,
};
#[cfg(feature = "scripting")]
use loom_ext::{AgentKind, BackgroundWorkSummary, ExecutionScope};
use loom_layout::WorkspaceLayout;
use loom_providers::ModelInfo;
use loom_session::Summarizer;
use loom_subagent::{
    DELEGATE_TOOL_NAME, SubagentDefinition, apply_tool_filter, ensure_toolset_non_empty,
};

use crate::artifacts::FileBlobStore;
use crate::budget::BudgetMiddleware;
use crate::compaction::{CodingCompactionHandler, ProviderSummarizer};
use crate::config;
use crate::media::MediaMiddleware;
use crate::tools::{
    DelegateTool, RESPOND_TO_COORDINATOR_TOOL_NAME, RespondToCoordinatorTool,
    SEND_MESSAGE_TOOL_NAME, STOP_SUBAGENT_TOOL_NAME, SendMessageTool, StopSubagentTool,
};

use super::{SubagentContext, SubagentHost};
use crate::session_build::BUILTIN_ORIGINS_TRACKED;

const SUBAGENT_EXCLUDED_TOOLS: [&str; 3] = ["ask_user", "enter_plan_mode", "exit_plan_mode"];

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
    let max_depth = host.runtime().limits().max_depth;
    let child_workspace = worktree_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| parent.workspace.clone());
    let max_image_bytes = parent.config.media.resolved_read_max_image_bytes();
    let parent_tools = parent.toolkit.active_tools_with_origins();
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
                    crate::config::build_provider_with_api_key_store_and_header_hook(
                        &parent.config,
                        &resolved,
                        keys.as_ref(),
                        Some(services.header_hook()),
                    )?
                } else {
                    crate::config::build_provider_with_config(&parent.config, &resolved)?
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

    #[cfg(feature = "scripting")]
    let child_scope = ExecutionScope {
        session_id: child_session_id.to_string(),
        agent_id: child_session_id.to_string(),
        parent_session_id: Some(parent.session_id.clone()),
        agent_kind: AgentKind::Subagent,
        model: Some(model.clone()),
        trigger: Some("subagent".to_string()),
        background_work: BackgroundWorkSummary::default(),
        host: BTreeMap::from([
            (
                "permission_mode".to_string(),
                serde_json::Value::String(permission_snapshot.mode().as_str().to_string()),
            ),
            (
                "plan_mode".to_string(),
                serde_json::Value::Bool(parent.permission_snapshot.is_plan_mode()),
            ),
        ]),
    };
    #[cfg(feature = "scripting")]
    let child_scoped = parent.extension_set.as_ref().map(|set| {
        let scoped = set.scoped(child_scope.clone());
        match host.nested_sink_for_child(child_session_id) {
            Some(executor) => scoped.with_nested_tool_executor(executor),
            None => scoped,
        }
    });
    #[cfg(feature = "scripting")]
    let parent_extension_tool_names: HashSet<String> = parent
        .extension_set
        .as_ref()
        .map(|set| {
            set.tools()
                .into_iter()
                .map(|tool| tool.name().to_string())
                .collect()
        })
        .unwrap_or_default();
    #[cfg(feature = "scripting")]
    let child_extension_tools: HashMap<String, (Arc<dyn Tool>, ToolOrigin)> = child_scoped
        .as_ref()
        .map(|set| {
            set.tools_with_origins()
                .into_iter()
                .map(|(tool, origin)| (tool.name().to_string(), (tool, origin)))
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
        #[cfg(feature = "scripting")]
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
        if worktree_path.is_some()
            && is_parent_builtin(name)
            && let Some(rebound) =
                workspace_tool(name, &child_workspace, max_image_bytes, &parent.config)
        {
            assembled_pairs.push((rebound, origin.clone()));
        } else {
            assembled_pairs.push((tool.clone(), origin.clone()));
        }
    }
    let mut origin_by_name: HashMap<String, ToolOrigin> = assembled_pairs
        .iter()
        .map(|(tool, origin)| (tool.name().to_string(), origin.clone()))
        .collect();
    let assembled_tools: Vec<Arc<dyn Tool>> =
        assembled_pairs.into_iter().map(|(tool, _)| tool).collect();
    let mut framework_excluded: Vec<&str> = SUBAGENT_EXCLUDED_TOOLS.to_vec();
    if depth >= max_depth {
        framework_excluded.extend([SEND_MESSAGE_TOOL_NAME, STOP_SUBAGENT_TOOL_NAME]);
    }
    let child_tools = apply_tool_filter(
        assembled_tools,
        definition,
        depth,
        max_depth,
        &framework_excluded,
    );
    ensure_toolset_non_empty(definition, &child_tools)?;
    let mut child_pairs: Vec<(Arc<dyn Tool>, ToolOrigin)> = child_tools
        .into_iter()
        .map(|tool| {
            let origin = origin_by_name
                .remove(tool.name())
                .unwrap_or(ToolOrigin::Builtin);
            (tool, origin)
        })
        .collect();
    // Injected after the definition filter so allowlists cannot remove the
    // child's only way to report progress to its coordinator.
    let respond: Arc<dyn Tool> = wrap_child_tool(
        Arc::new(RespondToCoordinatorTool::new(
            host.clone(),
            child_session_id.to_string(),
        )),
        &parent.config,
    );
    child_pairs.push((respond, ToolOrigin::Builtin));

    let child_tool_names: HashSet<String> = child_pairs
        .iter()
        .map(|(tool, _)| tool.name().to_string())
        .collect();
    // The child toolkit exposes the same active set the parent saw; Deferred
    // metadata survives origin-preserving derivation, so re-activate those
    // entries explicitly because the child adds no groups.
    let child_toolkit = Toolkit::new_with_origins(child_pairs, Vec::new());
    for (tool, _) in child_toolkit.all_tools_with_origins() {
        if tool.exposure() == ToolExposure::Deferred {
            let _ = child_toolkit.activate_tool(tool.name());
        }
    }
    let builtin_tool_names: HashSet<String> = child_tool_names
        .iter()
        .filter(|name| name.as_str() == RESPOND_TO_COORDINATOR_TOOL_NAME || is_parent_builtin(name))
        .cloned()
        .collect();

    let mut hooks = HookRegistry::new();
    let context_hook = parent
        .context_hook
        .as_ref()
        .map(|template| Arc::new(template.for_workspace(&child_workspace)));
    // `hooks` carries only stateless shared hooks; the workspace-bound context
    // hook lives in `context_hook` and is rebuilt for each descendant so
    // ancestor workspaces are never re-applied.
    for hook in parent.hooks.hooks() {
        hooks.add(hook.clone());
    }
    #[cfg(feature = "scripting")]
    let (extension_hooks, middlewares) = match &child_scoped {
        Some(scoped) => {
            let mut extension_hooks = HookRegistry::new();
            for hook in scoped.hooks() {
                extension_hooks.add(hook);
            }
            (extension_hooks, scoped.middlewares())
        }
        None => (parent.extension_hooks.clone(), parent.middlewares.clone()),
    };
    #[cfg(not(feature = "scripting"))]
    let middlewares = parent.middlewares.clone();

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
        hooks,
        // Only stateless extension middlewares are inherited; child run
        // middlewares are rebuilt from this context's own bindings.
        middlewares,
        context_hook,
        provider_resolver: parent.provider_resolver.clone(),
        notifications: parent.notifications.clone(),
        budget: parent.budget.clone(),
        extension_definitions: parent.extension_definitions.clone(),
        #[cfg(feature = "scripting")]
        extension_hooks,
        #[cfg(feature = "scripting")]
        extension_set: parent.extension_set.clone(),
    })
}

/// Runtime middleware chain for one child run, rebuilt from the child's own
/// session id/store, resolved model capabilities, workspace, and blob store.
pub(crate) fn child_runtime_middlewares(context: &SubagentContext) -> Vec<Arc<dyn Middleware>> {
    let catalog = match &context.services {
        Some(services) => services.build_model_catalog(&context.config),
        None => crate::config::build_catalog(&context.config),
    };
    let model_info = context
        .model_info
        .clone()
        .or_else(|| catalog.get(&context.model).cloned())
        .unwrap_or_else(|| config::fallback_model_info(&context.model, &context.provider_name));
    let blob_store: Arc<dyn BlobStore> = match &context.services {
        Some(services) => services.blob_store_for_workspace(&context.workspace),
        None => Arc::new(FileBlobStore::for_layout(&WorkspaceLayout::new(
            &context.workspace,
        ))),
    };
    // Mirrors `session_build::runtime_middlewares` order with child-bound
    // components: media resolution and capability gating, retry, compaction
    // against the child session, shared budget, output-budget artifacts in the
    // child workspace, then inherited extension middlewares.
    let mut middlewares: Vec<Arc<dyn Middleware>> = vec![
        Arc::new(MediaMiddleware::new(
            blob_store.clone(),
            model_info.effective_capabilities().clone(),
        )),
        Arc::new(RetryMiddleware::new(context.config.retry.resolved())),
    ];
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
    let handler: Arc<dyn CompactionHandler> = Arc::new(CodingCompactionHandler::new(
        context.store.clone(),
        context.session_id.clone(),
        config::compaction_config_for_model_info(&model_info, &context.config),
        summarizer,
        blob_store.clone(),
    ));
    middlewares.push(Arc::new(CompactionMiddleware::new(handler)));
    if let Some(budget) = &context.budget {
        middlewares.push(Arc::new(BudgetMiddleware::new(Arc::clone(budget))));
    }
    if let Some(max_output_chars) = context.config.output_budget_chars
        && max_output_chars > 0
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
    max_image_bytes: usize,
    config: &crate::config::Config,
) -> Option<Arc<dyn Tool>> {
    let tool: Arc<dyn Tool> = match name {
        "read" => Arc::new(crate::tools::ReadTool::with_max_image_bytes(
            workspace.to_path_buf(),
            max_image_bytes,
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
            #[cfg(feature = "scripting")]
            extension_hooks: loom_core::HookRegistry::new(),
            #[cfg(feature = "scripting")]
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
}
