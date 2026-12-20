use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use loom_artifacts::{BlobStore, OutputBudgetConfig, OutputBudgetMiddleware};
use loom_core::{
    Agent, AgentInput, HookRegistry, LoomError, Middleware, ModelProvider, PermissionBroker,
    PermissionMode, RetryMiddleware, SystemPrompt, Tool, ToolDefinition, ToolGroup, ToolOrigin,
    Toolkit, UserInputBroker,
};
use loom_policy::{PermissionRule, PolicyEngine};
use loom_resources::ResourceSet;
use loom_session::{EntryKind, SessionStore, record_prompt_snapshot};
use loom_subagent::RolloutBudget;

use crate::budget::BudgetMiddleware;
use crate::config::{self, Config, ResolvedModel};
use crate::extensions::ExtensionToolSet;
use crate::media::MediaMiddleware;
use crate::permission::{CodingPermissionPolicy, PlanModeState};
use crate::prompt::system_prompt_for_with_trust_and_config_dir;
use crate::prompt_capture::{
    ModelRequestCaptureMiddleware, PromptCapture, SystemPromptCaptureMiddleware,
};
use crate::tools;

pub const SESSIONS_SUBDIR: &str = ".loom/sessions";

/// Sentinel stored in `builtin_tool_names` when origin tracking is active but
/// no active tool is built-in (every stock name was overridden by an
/// extension or MCP layer). Never a real tool name.
pub(crate) const BUILTIN_ORIGINS_TRACKED: &str = "\0loom-builtin-origins-tracked";

pub fn sessions_dir(workspace: &Path) -> PathBuf {
    crate::config::workspace_layout(workspace)
        .state_dir()
        .join("sessions")
}

fn collect_extension_files(dir: &Path, files: &mut Vec<PathBuf>) {
    let Ok(meta) = std::fs::symlink_metadata(dir) else {
        return;
    };
    if meta.file_type().is_symlink() {
        return;
    }
    if meta.is_file() {
        files.push(dir.to_path_buf());
        return;
    }
    if !meta.is_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut children: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
    children.sort();
    for child in children {
        collect_extension_files(&child, files);
    }
}

/// Cheap content fingerprint of every file that can affect extension loading:
/// user and trusted workspace script directories plus the active package
/// directories. Used to decide whether a reload must be previewed before the
/// live extension host is mutated.
/// Fingerprint variant using base resources from an injected resource loader
/// so package discovery validates capabilities identically to session load.
pub(crate) fn extension_source_fingerprint_with_base(
    workspace: &Path,
    config: &Config,
    config_dir: &Path,
    base: &ResourceSet,
    include_bundled_goal: bool,
) -> u64 {
    let mut hasher = DefaultHasher::new();
    let layout = config::workspace_layout_with_config_dir(workspace, config_dir);
    let mut roots = Vec::new();
    if let Some(dir) = layout.user_extensions_dir() {
        roots.push(dir);
    }
    if config.trust_project {
        roots.push(layout.extensions_dir());
    }
    let layer = crate::packages::discover_package_layer_with_base_and_bundled(
        &layout,
        config,
        base,
        include_bundled_goal,
    );
    roots.extend(layer.dirs.iter().cloned());
    roots.hash(&mut hasher);
    for root in roots {
        let mut files = Vec::new();
        collect_extension_files(&root, &mut files);
        files.sort();
        for path in files {
            path.hash(&mut hasher);
            match std::fs::read(&path) {
                Ok(bytes) => {
                    0u8.hash(&mut hasher);
                    bytes.hash(&mut hasher);
                }
                Err(error) => {
                    error.kind().hash(&mut hasher);
                }
            }
        }
        // Separates file lists across roots so moving a file between roots
        // changes the fingerprint.
        1u8.hash(&mut hasher);
    }
    hasher.finish()
}

/// User-level resource/config directory: explicit `LOOM_CONFIG_DIR`, then
/// `$HOME/.config/loom`, falling back to a per-process directory under the OS
/// temp directory so workspace `.loom` can never be promoted to a trusted user
/// layer when both environment variables are unset.
pub fn config_dir(workspace: &Path) -> PathBuf {
    crate::config::config_dir(workspace)
}

#[derive(Clone)]
pub struct SteerHandle {
    pub(crate) agent: Agent,
    pub(crate) pending: Arc<Mutex<Vec<AgentInput>>>,
    pub(crate) pending_flag: Option<Arc<AtomicBool>>,
}

impl SteerHandle {
    /// Queue steering input for the running turn.
    pub fn steer(&self, input: impl Into<AgentInput>) {
        let input = input.into();
        self.agent.steer(input.clone());
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(input);
        if let Some(flag) = &self.pending_flag {
            flag.store(true, Ordering::SeqCst);
        }
    }
}

pub(crate) type UserInputSlot = Arc<Mutex<Option<Arc<dyn UserInputBroker>>>>;

pub(crate) fn builtin_groups(settings: &config::ToolsSettings) -> Vec<ToolGroup> {
    let active = |name: &str| match &settings.active_groups {
        Some(groups) => groups.iter().any(|group| group == name),
        None => true,
    };
    vec![
        ToolGroup::new(
            "files",
            "Read, write, and edit files in the workspace.",
            ["read", "write", "edit"],
            active("files"),
        ),
        ToolGroup::new(
            "search",
            "Find files and search file contents.",
            ["glob", "grep"],
            active("search"),
        ),
        ToolGroup::new(
            "shell",
            "Run shell commands in the workspace.",
            ["bash"],
            active("shell"),
        ),
        ToolGroup::new(
            "planning",
            "Enter or exit read-only planning mode.",
            ["enter_plan_mode", "exit_plan_mode"],
            active("planning"),
        ),
    ]
}

pub(crate) fn resolve_session_settings(
    config: &Config,
    workspace: &Path,
    services: &crate::session::SessionServices,
) -> Result<(Vec<PermissionRule>, PathBuf, UserInputSlot), LoomError> {
    let _ = workspace;
    let permission_rules = config::permission_rules(config)?;
    config::validate_tool_groups(config)?;
    config::resource_filters(config)?;
    crate::builtin_policy::validate_builtin_policy(config)?;
    let user_config_path = services.user_config_path();
    Ok((
        permission_rules,
        user_config_path,
        Arc::new(Mutex::new(None)),
    ))
}

/// Final session tools with the provenance each registration carries and the
/// names still owned by the built-in layer.
pub(crate) struct AssembledTools {
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    pub(crate) tool_origins: HashMap<String, ToolOrigin>,
    pub(crate) builtin_tool_names: HashSet<String>,
}

/// Assemble final session tools and the set of names still owned by the
/// built-in layer. Extension and MCP registrations are never reported as
/// built-in, including when they replace a stock tool name. Origins follow the
/// winning registration for every tool name.
pub(crate) fn assemble_tools(
    workspace: &Path,
    extension_tools: ExtensionToolSet,
    config: &Config,
) -> AssembledTools {
    let disabled = config.disabled_builtins();
    let base = tools::base_builtin_tools_with_image_limit(
        workspace.to_path_buf(),
        config.media.resolved_read_max_image_bytes(),
    );
    let mut tools = Vec::new();
    let mut tool_origins: HashMap<String, ToolOrigin> = HashMap::new();
    for tool in base {
        if disabled.is_tool(tool.name()) {
            continue;
        }
        tool_origins.insert(tool.name().to_string(), ToolOrigin::Builtin);
        tools.push(tool);
    }
    // Built-in extension and external tools arrive in merged order; overlay
    // them onto the base list so a later same-named registration replaces a
    // replaceable base tool in place and new tools append deterministically.
    let ExtensionToolSet {
        tools: extension_tools,
        non_builtin_names,
    } = extension_tools;
    for (tool, origin) in extension_tools {
        let name = tool.name().to_string();
        if origin != ToolOrigin::Builtin
            && !crate::builtin_policy::allows_external_registration(
                crate::builtin_policy::BuiltinKind::Tool,
                &name,
            )
        {
            continue;
        }
        if let Some(slot) = tools.iter_mut().find(|existing| existing.name() == name) {
            *slot = tool;
        } else {
            tools.push(tool);
        }
        tool_origins.insert(name, origin);
    }
    // Disabled built-ins are removed only when the winning registration is
    // still builtin-owned; a later extension/package/MCP replacement survives.
    tools.retain(|tool| {
        !(tool_origins.get(tool.name()) == Some(&ToolOrigin::Builtin)
            && disabled.is_tool(tool.name()))
    });
    let mut builtin_tool_names: HashSet<String> = tools
        .iter()
        .map(|tool| tool.name().to_string())
        .filter(|name| !non_builtin_names.contains(name))
        .collect();
    if builtin_tool_names.is_empty() {
        // Empty means every active tool is extension/MCP-owned; mark the set
        // so context derivation can distinguish it from legacy untracked
        // contexts where an absent set means all tools are built-in.
        builtin_tool_names.insert(BUILTIN_ORIGINS_TRACKED.to_string());
    }
    if config.tools.default_timeout_ms.is_some() || !config.tools.timeouts.is_empty() {
        tools = tools
            .into_iter()
            .map(|tool| {
                let timeout = config.tools.resolve_timeout(tool.name());
                Arc::new(tools::TimeoutTool::new(tool, timeout)) as Arc<dyn Tool>
            })
            .collect();
    }
    AssembledTools {
        tools,
        tool_origins,
        builtin_tool_names,
    }
}

pub(crate) fn tool_names_from_definitions(definitions: &[ToolDefinition]) -> Vec<String> {
    definitions
        .iter()
        .map(|definition| definition.name.clone())
        .collect()
}

pub(crate) struct AgentBuild<'a> {
    pub(crate) workspace: &'a Path,
    pub(crate) provider: &'a Arc<dyn ModelProvider>,
    pub(crate) resolved: &'a ResolvedModel,
    pub(crate) tools: &'a [Arc<dyn Tool>],
    /// Host-stamped provenance for each tool by name; unlisted names default to
    /// `Builtin`.
    pub(crate) tool_origins: &'a HashMap<String, ToolOrigin>,
    /// Extra deferred tool groups (for example one `mcp:<server>` group per
    /// connected MCP server) appended after the builtin groups.
    pub(crate) extra_groups: &'a [ToolGroup],
    pub(crate) resources: &'a Arc<ResourceSet>,
    pub(crate) hooks: HookRegistry,
    /// Built-in middlewares registered by the built-in extension layer
    /// (currently compaction), applied after media/retry and before the
    /// output-budget middleware.
    pub(crate) builtin_middlewares: &'a [Arc<dyn Middleware>],
    /// External extension middlewares in registration order, appended
    /// innermost after the built-in media/retry/compaction/budget chain.
    pub(crate) extension_middlewares: &'a [Arc<dyn Middleware>],
    pub(crate) config: &'a Config,
    pub(crate) permission_mode: &'a PermissionMode,
    pub(crate) permission_rules: &'a [PermissionRule],
    pub(crate) permission_broker: Option<&'a Arc<dyn PermissionBroker>>,
    pub(crate) plan: &'a PlanModeState,
    pub(crate) prompt_capture: &'a PromptCapture,
    /// Tool group names dynamically activated for this session (for example
    /// via `tool_search`) that must be re-applied on every rebuild.
    pub(crate) activated_groups: &'a [String],
    pub(crate) budget: Option<&'a Arc<RolloutBudget>>,
    pub(crate) blob_store: &'a Arc<dyn BlobStore>,
    pub(crate) config_dir: &'a Path,
}

pub(crate) fn rebuild_agent(
    build: AgentBuild<'_>,
) -> (Agent, Toolkit, SystemPrompt, Vec<Arc<dyn Middleware>>) {
    let disabled = build.config.disabled_builtins();
    let mut groups = builtin_groups(&build.config.tools);
    for group in &mut groups {
        group.tools.retain(|name| {
            // A disabled builtin drops out of its group only when no
            // extension/package replaced it; replacements keep the grouped
            // tool active and model-callable.
            let replaced = build
                .tool_origins
                .get(name.as_str())
                .is_some_and(|origin| origin != &ToolOrigin::Builtin);
            replaced || !disabled.is_tool(name.as_str())
        });
    }
    groups.retain(|group| !group.tools.is_empty());
    groups.extend(build.extra_groups.iter().cloned());
    let tools_with_origins = build
        .tools
        .iter()
        .map(|tool| {
            let origin = build
                .tool_origins
                .get(tool.name())
                .cloned()
                .unwrap_or(ToolOrigin::Builtin);
            (tool.clone(), origin)
        })
        .collect();
    let toolkit = tools::toolkit_with_tool_search_with_origins_policy(
        tools_with_origins,
        groups,
        !disabled.is_tool("tool_search"),
    );
    for group in build.activated_groups {
        let _ = toolkit.activate_group(group);
    }
    let definitions = toolkit.active_definitions();
    crate::context_files::record_workspace_trust(build.workspace, build.config.trust_project);
    let system_prompt = system_prompt_for_with_trust_and_config_dir(
        build.workspace,
        &definitions,
        build.resources,
        build.plan,
        build.config.trust_project,
        build.config_dir,
    );
    let middlewares = runtime_middlewares(&build, build.blob_store);
    let agent = build_agent(&build, toolkit.clone(), system_prompt.clone(), &middlewares);
    (agent, toolkit, system_prompt, middlewares)
}

/// Runtime middleware shared by parent and child agents. Prompt-capture
/// middlewares are parent-only and stay outside this list.
pub(crate) fn runtime_middlewares(
    build: &AgentBuild<'_>,
    blob_store: &Arc<dyn BlobStore>,
) -> Vec<Arc<dyn Middleware>> {
    let mut middlewares: Vec<Arc<dyn Middleware>> = Vec::new();
    // Middleware order is outermost-first: media resolution/capability gating
    // runs before retry so those errors are never retried, retry wraps
    // compaction so a compacted-and-retried call stays inside the retry budget,
    // and compaction sits closest to the provider.
    let disabled = build.config.disabled_builtins();
    if !disabled.is_middleware("media") {
        middlewares.push(Arc::new(MediaMiddleware::new(
            blob_store.clone(),
            build.resolved.info.effective_capabilities().clone(),
        )));
    }
    if !disabled.is_middleware("retry") {
        middlewares.push(Arc::new(RetryMiddleware::new(
            build.config.retry.resolved(),
        )));
    }
    if !disabled.is_middleware("compaction") {
        for middleware in build.builtin_middlewares {
            middlewares.push(Arc::clone(middleware));
        }
    }
    // Budget sits inside retry and after compaction: compaction replaces the
    // request messages before the request-only reminder is appended, and
    // budget errors are marked non-retryable.
    if let Some(budget) = build.budget
        && !disabled.is_middleware("budget")
    {
        middlewares.push(Arc::new(BudgetMiddleware::new(Arc::clone(budget))));
    }
    if let Some(max_output_chars) = build.config.output_budget_chars
        && max_output_chars > 0
        && !disabled.is_middleware("output_budget")
    {
        middlewares.push(Arc::new(OutputBudgetMiddleware::new(
            OutputBudgetConfig::new(max_output_chars),
            Some(blob_store.clone()),
        )));
    }
    for middleware in build.extension_middlewares {
        middlewares.push(Arc::clone(middleware));
    }
    middlewares
}

fn build_agent(
    build: &AgentBuild<'_>,
    toolkit: Toolkit,
    system_prompt: SystemPrompt,
    middlewares: &[Arc<dyn Middleware>],
) -> Agent {
    let policy = Arc::new(CodingPermissionPolicy::new(
        PolicyEngine::with_rules(
            build.permission_mode.clone(),
            build.permission_rules.to_vec(),
        ),
        build.plan.clone(),
    ));
    let mut builder = Agent::builder(build.provider.clone(), build.resolved.model.clone())
        .toolkit(toolkit)
        .hooks(build.hooks.clone())
        .params(build.resolved.params.clone())
        .system_prompt(system_prompt)
        .permission_mode(build.permission_mode.clone())
        .permission_policy(policy)
        .middleware(Arc::new(SystemPromptCaptureMiddleware::new(
            build.prompt_capture.clone(),
        )));
    for middleware in middlewares {
        builder = builder.middleware(Arc::clone(middleware));
    }
    if let Some(broker) = build.permission_broker {
        builder = builder.permission_broker(Arc::clone(broker));
    }
    builder = builder.middleware(Arc::new(ModelRequestCaptureMiddleware::new(
        build.prompt_capture.clone(),
    )));
    if let Some(max_turns) = build.config.max_turns {
        builder = builder.max_turns(max_turns);
    }
    builder.build()
}

pub(crate) fn append_initial_entries(
    store: &dyn SessionStore,
    session_id: &str,
    resolved: &ResolvedModel,
    prompt: &SystemPrompt,
    tools: &[String],
) -> Result<(), LoomError> {
    store.append(
        session_id,
        EntryKind::ModelChange {
            model: resolved.model.clone(),
            provider: Some(resolved.provider.clone()),
        },
    )?;
    record_prompt_snapshot(store, session_id, &prompt.render(), &prompt.sections, tools)?;
    Ok(())
}
