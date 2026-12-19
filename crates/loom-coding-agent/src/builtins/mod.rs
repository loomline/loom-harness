//! Built-in coding-agent extensions registered through the same
//! [`loom_ext::Extension`] interface as Lua and installed-package extensions.
//!
//! Each session rebuild constructs a fresh immutable [`ExtensionSnapshot`]
//! from current session state (plan mode, resources, MCP tools, provider, and
//! store) so built-ins never carry stale per-session state across
//! `new_session`, model switches, or extension reloads. Built-ins load before
//! external extensions: a later tool, command, or provider registration with
//! the same name replaces the built-in one.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures::executor::block_on;
use loom_artifacts::BlobStore;
use loom_compaction::{CompactionHandler, CompactionMiddleware};
use loom_core::{Hook, LoomError, Middleware, ModelProvider, Tool, ToolGroup, ToolOrigin};
use loom_ext::{
    CommandContext, CommandHandler, Extension, ExtensionApi, ExtensionBuilder, ExtensionHost,
    ExtensionManifest, ExtensionSnapshot, HostCapabilities, RegisteredCommand,
};
use loom_protocol::results::ExtensionInfo;
use loom_resources::{ResourceSet, SkillTool};
use loom_session::{SessionStore, Summarizer};
use loom_subagent::RolloutBudget;
use tokio::sync::Mutex as AsyncMutex;

use crate::compaction::{CodingCompactionHandler, ProviderSummarizer};
use crate::config::{self, Config, ResolvedModel};
use crate::context_files::ContextPromptHook;
use crate::mcp::McpManager;
use crate::permission::PlanModeState;
use crate::prompt::PlanPromptHook;
use crate::session_build::UserInputSlot;
use crate::subagent::SubagentHost;
use crate::tools::{
    AskUserTool, DelegateTool, EnterPlanModeTool, ExitPlanModeTool, SendMessageTool,
    StopSubagentTool,
};

pub(crate) const BUILTIN_SOURCE: &str = "builtin";

const MCP_COMMAND_DESCRIPTION: &str =
    "Inspect and manage MCP servers: list, add, remove, disable, enable, reload";

/// Shared MCP state handed to the built-in MCP extension. The command handler
/// mutates the manager and sets `dirty` when the tool set changes; the session
/// rebuilds tools and the built-in snapshot after the command returns.
pub(crate) struct McpBuiltin {
    pub(crate) manager: Arc<AsyncMutex<McpManager>>,
    pub(crate) dirty: Arc<AtomicBool>,
    pub(crate) tools: Vec<Arc<dyn Tool>>,
    pub(crate) tool_origins: HashMap<String, ToolOrigin>,
    pub(crate) groups: Vec<ToolGroup>,
}

/// All current session inputs needed to reconstruct built-ins.
pub(crate) struct BuiltinInputs {
    pub(crate) workspace: PathBuf,
    pub(crate) config_dir: PathBuf,
    pub(crate) plan: PlanModeState,
    pub(crate) session_id: String,
    pub(crate) resources: Arc<ResourceSet>,
    pub(crate) user_input: UserInputSlot,
    pub(crate) subagent: SubagentHost,
    pub(crate) mcp: McpBuiltin,
    pub(crate) provider: Arc<dyn ModelProvider>,
    pub(crate) resolved: ResolvedModel,
    pub(crate) store: Arc<dyn SessionStore>,
    pub(crate) config: Config,
    pub(crate) budget: Option<Arc<RolloutBudget>>,
    pub(crate) blob_store: Arc<dyn BlobStore>,
    pub(crate) summarizer: Option<Arc<dyn Summarizer>>,
}

/// Immutable built-in registration snapshot plus host-specific contributions
/// that loom-ext does not model directly (deferred tool groups).
#[derive(Clone)]
pub(crate) struct BuiltinSet {
    snapshot: Arc<ExtensionSnapshot>,
    infos: Vec<ExtensionInfo>,
    extra_groups: Vec<ToolGroup>,
    mcp_tool_names: HashSet<String>,
    mcp_tool_origins: HashMap<String, ToolOrigin>,
    context_hook: Option<Arc<ContextPromptHook>>,
}

impl BuiltinSet {
    pub(crate) fn snapshot(&self) -> &Arc<ExtensionSnapshot> {
        &self.snapshot
    }

    pub(crate) fn infos(&self) -> &[ExtensionInfo] {
        &self.infos
    }

    pub(crate) fn generation(&self) -> u64 {
        self.snapshot.generation().get()
    }

    pub(crate) fn extra_groups(&self) -> &[ToolGroup] {
        &self.extra_groups
    }

    #[allow(dead_code)]
    pub(crate) fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.snapshot.tools()
    }

    /// Snapshot tools with host-stamped origins: built-in extensions report
    /// `Builtin`, MCP tools report the server that owns them.
    pub(crate) fn tools_with_origins(&self) -> Vec<(Arc<dyn Tool>, ToolOrigin)> {
        let mut tools = self.snapshot.tools_with_origins();
        for (tool, origin) in &mut tools {
            if let Some(mcp_origin) = self.mcp_tool_origins.get(tool.name()) {
                *origin = mcp_origin.clone();
            }
        }
        tools
    }

    pub(crate) fn mcp_tool_names(&self) -> &HashSet<String> {
        &self.mcp_tool_names
    }

    pub(crate) fn hooks(&self) -> Vec<Arc<dyn Hook>> {
        self.snapshot.hooks()
    }

    pub(crate) fn middlewares(&self) -> Vec<Arc<dyn Middleware>> {
        self.snapshot.middlewares()
    }

    /// Workspace-bound context hook template children rebind per child
    /// workspace instead of inheriting. Absent when `hook:context` is disabled.
    pub(crate) fn context_hook(&self) -> Option<Arc<ContextPromptHook>> {
        self.context_hook.clone()
    }
}

/// Tool names exposed to package capability checks, including the built-in
/// extension tools and the skill tool when skills are available.
pub(crate) fn capability_tool_names(resources: &ResourceSet) -> Vec<String> {
    let mut tools = [
        "read",
        "write",
        "edit",
        "bash",
        "glob",
        "grep",
        "enter_plan_mode",
        "exit_plan_mode",
        "ask_user",
        "delegate",
        "send_message",
        "stop_subagent",
        "tool_search",
    ]
    .into_iter()
    .map(String::from)
    .collect::<Vec<_>>();
    if !resources.skills.is_empty() {
        tools.push("skill".to_string());
    }
    tools
}

struct ContextFilesExtension {
    hook: Arc<ContextPromptHook>,
    enabled: bool,
}

#[async_trait]
impl Extension for ContextFilesExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        if self.enabled {
            api.register_hook(self.hook.clone())?;
        }
        Ok(())
    }
}

struct PlanExtension {
    plan: PlanModeState,
    enter: bool,
    exit: bool,
    hook: bool,
}

#[async_trait]
impl Extension for PlanExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        if self.enter {
            api.register_tool(Arc::new(EnterPlanModeTool::new(self.plan.clone())))?;
        }
        if self.exit {
            api.register_tool(Arc::new(ExitPlanModeTool::new(self.plan.clone())))?;
        }
        if self.hook {
            api.register_hook(Arc::new(PlanPromptHook::new(self.plan.clone())))?;
        }
        Ok(())
    }
}

struct AskUserExtension {
    slot: UserInputSlot,
    enabled: bool,
}

#[async_trait]
impl Extension for AskUserExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        if self.enabled {
            api.register_tool(Arc::new(AskUserTool::new(self.slot.clone())))?;
        }
        Ok(())
    }
}

struct DelegateExtension {
    host: SubagentHost,
    delegate: bool,
    send: bool,
    stop: bool,
}

#[async_trait]
impl Extension for DelegateExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        if self.delegate {
            api.register_tool(Arc::new(DelegateTool::new(self.host.clone())))?;
        }
        if self.send {
            api.register_tool(Arc::new(SendMessageTool::new(self.host.clone())))?;
        }
        if self.stop {
            api.register_tool(Arc::new(StopSubagentTool::new(self.host.clone())))?;
        }
        Ok(())
    }
}

struct SkillExtension {
    resources: Arc<ResourceSet>,
    enabled: bool,
}

#[async_trait]
impl Extension for SkillExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        if self.enabled && !self.resources.skills.is_empty() {
            api.register_tool(Arc::new(SkillTool::new(self.resources.clone())))?;
        }
        Ok(())
    }
}

/// Marker extension: `tool_search` is injected into the toolkit when groups
/// exist and no extension already provides a tool named `tool_search`.
struct ToolSearchExtension;

#[async_trait]
impl Extension for ToolSearchExtension {
    async fn setup(&mut self, _api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        Ok(())
    }
}

struct McpCommandHandler {
    manager: Arc<AsyncMutex<McpManager>>,
    dirty: Arc<AtomicBool>,
}

#[async_trait]
impl CommandHandler for McpCommandHandler {
    async fn execute(&self, args: &str, _ctx: &CommandContext) -> Result<String, LoomError> {
        let outcome = {
            let mut manager = self.manager.lock().await;
            manager.handle_command(args).await?
        };
        if outcome.changed {
            self.dirty.store(true, Ordering::SeqCst);
        }
        Ok(outcome.output)
    }
}

struct McpExtension {
    tools: Vec<Arc<dyn Tool>>,
    manager: Arc<AsyncMutex<McpManager>>,
    dirty: Arc<AtomicBool>,
    register_command: bool,
}

#[async_trait]
impl Extension for McpExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        for tool in &self.tools {
            api.register_tool(Arc::clone(tool))?;
        }
        if self.register_command {
            api.register_command(RegisteredCommand::new(
                "mcp",
                MCP_COMMAND_DESCRIPTION,
                Arc::new(McpCommandHandler {
                    manager: Arc::clone(&self.manager),
                    dirty: Arc::clone(&self.dirty),
                }),
            ))?;
        }
        Ok(())
    }
}

struct CompactionExtension {
    middleware: Arc<dyn Middleware>,
    enabled: bool,
}

#[async_trait]
impl Extension for CompactionExtension {
    async fn setup(&mut self, api: &mut ExtensionApi<'_>) -> Result<(), LoomError> {
        if self.enabled {
            api.register_middleware(Arc::clone(&self.middleware))?;
        }
        Ok(())
    }
}

fn builtin_manifest(name: &str, capabilities: &[&str]) -> ExtensionManifest {
    ExtensionManifest {
        name: name.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        api_version: Some(loom_ext::EXTENSION_API_VERSION.to_string()),
        entry: loom_ext::DEFAULT_ENTRY.to_string(),
        runtime: None,
        requires: capabilities
            .iter()
            .map(|token| (*token).to_string())
            .collect(),
        sha256: None,
        description: Some(format!("loom coding-agent built-in `{name}` extension")),
        skills: Vec::new(),
        prompts: Vec::new(),
        themes: Vec::new(),
        subagents: Vec::new(),
        resource_filters: Vec::new(),
        metadata: Default::default(),
        host_compat: None,
        config_schema: None,
        depends_on: Vec::new(),
        order: None,
    }
}

fn builtin_info(name: &str, capabilities: &[&str]) -> ExtensionInfo {
    ExtensionInfo {
        name: format!("{BUILTIN_SOURCE}:{name}"),
        version: env!("CARGO_PKG_VERSION").to_string(),
        source: Some(BUILTIN_SOURCE.to_string()),
        api_version: Some(loom_ext::EXTENSION_API_VERSION.to_string()),
        capabilities: capabilities
            .iter()
            .map(|token| (*token).to_string())
            .collect(),
        errors: Vec::new(),
    }
}

async fn add_builtin(
    builder: &mut ExtensionBuilder<'_>,
    name: &str,
    capabilities: &[&str],
    extension: impl Extension + 'static,
) -> ExtensionInfo {
    let id = format!("{BUILTIN_SOURCE}:{name}");
    builder
        .add_extension(id.clone(), builtin_manifest(name, capabilities), extension)
        .await
        .unwrap_or_else(|error| panic!("failed to register built-in extension `{id}`: {error}"));
    builtin_info(name, capabilities)
}

/// Build one immutable built-in snapshot from current session state.
pub(crate) fn build_builtins(input: BuiltinInputs) -> BuiltinSet {
    let mcp_tool_names = input
        .mcp
        .tools
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    let compaction_config = config::compaction_config(&input.resolved, &input.config);
    let summarizer: Arc<dyn Summarizer> = input.summarizer.clone().unwrap_or_else(|| {
        Arc::new(
            ProviderSummarizer::new(
                input.provider.clone(),
                input.resolved.model.clone(),
                input.resolved.params.clone(),
            )
            .with_budget(input.budget.clone()),
        )
    });
    let blob_store = input.blob_store.clone();
    let handler: Arc<dyn CompactionHandler> = Arc::new(CodingCompactionHandler::new(
        input.store.clone(),
        input.session_id.clone(),
        compaction_config,
        summarizer,
        blob_store,
    ));
    let compaction_middleware: Arc<dyn Middleware> = Arc::new(CompactionMiddleware::new(handler));
    let disabled = input.config.disabled_builtins();
    let context_hook = Arc::new(
        ContextPromptHook::new(input.workspace.clone(), input.config_dir.clone())
            .with_trust_project(input.config.trust_project),
    );
    let context_hook_enabled = !disabled.is_hook("context");

    let host = ExtensionHost::new(HostCapabilities::standard());
    let (snapshot, infos) = block_on(async {
        let mut builder = host.begin_generation();
        let mut infos = Vec::new();
        infos.push(
            add_builtin(
                &mut builder,
                "context",
                &[loom_ext::HOOK_REGISTER],
                ContextFilesExtension {
                    hook: context_hook.clone(),
                    enabled: context_hook_enabled,
                },
            )
            .await,
        );
        infos.push(
            add_builtin(
                &mut builder,
                "plan",
                &[loom_ext::TOOL_REGISTER, loom_ext::HOOK_REGISTER],
                PlanExtension {
                    plan: input.plan.clone(),
                    enter: !disabled.is_tool("enter_plan_mode"),
                    exit: !disabled.is_tool("exit_plan_mode"),
                    hook: !disabled.is_hook("plan"),
                },
            )
            .await,
        );
        infos.push(
            add_builtin(
                &mut builder,
                "ask_user",
                &[loom_ext::TOOL_REGISTER],
                AskUserExtension {
                    slot: input.user_input.clone(),
                    enabled: !disabled.is_tool("ask_user"),
                },
            )
            .await,
        );
        infos.push(
            add_builtin(
                &mut builder,
                "delegate",
                &[loom_ext::TOOL_REGISTER],
                DelegateExtension {
                    host: input.subagent.clone(),
                    delegate: !disabled.is_tool("delegate"),
                    send: !disabled.is_tool("send_message"),
                    stop: !disabled.is_tool("stop_subagent"),
                },
            )
            .await,
        );
        infos.push(
            add_builtin(
                &mut builder,
                "skill",
                &[loom_ext::TOOL_REGISTER],
                SkillExtension {
                    resources: input.resources.clone(),
                    enabled: !disabled.is_tool("skill"),
                },
            )
            .await,
        );
        infos.push(
            add_builtin(
                &mut builder,
                "tool_search",
                &[loom_ext::TOOL_REGISTER],
                ToolSearchExtension,
            )
            .await,
        );
        infos.push(
            add_builtin(
                &mut builder,
                "mcp",
                &[loom_ext::TOOL_REGISTER, loom_ext::COMMAND_REGISTER],
                McpExtension {
                    tools: input.mcp.tools.clone(),
                    manager: input.mcp.manager.clone(),
                    dirty: input.mcp.dirty.clone(),
                    register_command: !disabled.is_command("mcp"),
                },
            )
            .await,
        );
        infos.push(
            add_builtin(
                &mut builder,
                "compaction",
                &[loom_ext::MIDDLEWARE_REGISTER],
                CompactionExtension {
                    middleware: compaction_middleware,
                    enabled: !disabled.is_middleware("compaction"),
                },
            )
            .await,
        );
        (builder.finish(), infos)
    });
    BuiltinSet {
        snapshot: Arc::new(snapshot),
        infos,
        extra_groups: input.mcp.groups,
        mcp_tool_names,
        mcp_tool_origins: input.mcp.tool_origins,
        context_hook: context_hook_enabled.then_some(context_hook),
    }
}
