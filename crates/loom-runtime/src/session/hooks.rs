//! Host seams supplied to a [`RuntimeSession`](super::RuntimeSession).
//!
//! Hosts own text, tools, prompt assembly, permission and compaction policy;
//! the runtime owns persistence, ordering, and the agent loop.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use async_trait::async_trait;
use futures::future::BoxFuture;
use loom_compaction::CompactionHandler;
use loom_core::{
    ErrorKind, Hook, HookRegistry, LoomError, Middleware, PermissionBroker, PermissionDecision,
    PermissionMode, PermissionRequest, PromptSection, Tool, ToolDefinition, ToolGroup,
};
use loom_ext::{ExecutionScope, ExtensionRuntimeHost};
use loom_resources::ResourceSet;

use crate::catalog::EnvKeys;
use crate::config::RuntimeConfig;
use crate::context_files::ContextFilePolicy;
use crate::middleware::MiddlewareLayer;
use crate::permission::PermissionOverlay;
use crate::prompt::PromptParts;
use crate::tools::ToolOverlayPolicy;

use super::extension::{HostExtensionProvider, SessionExtensionProvider};

/// Host-visible inputs to prompt assembly, evaluated on initial build and on
/// every agent rebuild (model switch, plan change, extension reload).
pub struct PromptContext<'a> {
    pub workspace: &'a Path,
    pub config: &'a RuntimeConfig,
    pub resources: &'a ResourceSet,
    pub context: &'a [PromptSection],
    pub tools: &'a [ToolDefinition],
    pub plan_active: bool,
}

/// Callback producing host prompt parts from the current session state.
pub type PromptAssembler = Arc<dyn Fn(&PromptContext<'_>) -> PromptParts + Send + Sync>;

/// Host-owned plan mode state consulted by the permission policy and prompt
/// assembler.
pub trait PlanState: Send + Sync {
    fn is_active(&self) -> bool {
        false
    }

    fn set_active(&self, _active: bool) -> Result<(), LoomError> {
        Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "plan mode is read-only for this host",
        ))
    }

    /// Host-owned plan contents shown by protocol session info; hosts without
    /// plan contents return `None`.
    fn contents(&self) -> Option<String> {
        None
    }

    /// Effective permission decision while plan mode is active. Unmatched
    /// mutating calls are denied; read-only calls and explicit rules keep
    /// their base decision.
    fn overlay(
        &self,
        request: &PermissionRequest,
        base: PermissionDecision,
        base_has_matching_rule: bool,
    ) -> PermissionDecision {
        if !self.is_active() || base_has_matching_rule {
            return base;
        }
        if request.is_read_only || request.annotations.read_only_hint {
            return PermissionDecision::allow();
        }
        PermissionDecision::deny("plan mode is read-only")
    }
}

/// In-memory [`PlanState`] shared with host commands and tools.
#[derive(Debug, Default)]
pub struct SimplePlanState {
    active: AtomicBool,
}

impl SimplePlanState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn shared() -> Arc<Self> {
        Arc::new(Self::new())
    }
}

impl PlanState for SimplePlanState {
    fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    fn set_active(&self, active: bool) -> Result<(), LoomError> {
        self.active.store(active, Ordering::SeqCst);
        Ok(())
    }
}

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
#[derive(Clone)]
pub struct RuntimeHooks {
    pub base_tools: Vec<Arc<dyn Tool>>,
    pub tool_groups: Vec<ToolGroup>,
    pub tool_policy: Arc<dyn ToolOverlayPolicy>,
    pub prompt_parts: PromptParts,
    pub prompt_assembler: Option<PromptAssembler>,
    pub context_files: ContextFilePolicy,
    pub hooks: HookRegistry,
    pub middlewares: Vec<MiddlewareLayer>,
    pub extra_middlewares: Vec<Arc<dyn Middleware>>,
    pub permission_overlay: Option<Arc<dyn PermissionOverlay>>,
    pub permission_broker: Option<Arc<dyn PermissionBroker>>,
    pub default_permission_mode: Option<String>,
    pub plan_state: Option<Arc<dyn PlanState>>,
    pub extension_provider: Option<Arc<dyn SessionExtensionProvider>>,
    /// Optional extension host backing `extension_provider`; surfaces host
    /// metadata, generations, and reloads to app-server adapters.
    pub extension_host: Option<Arc<dyn loom_ext::ExtensionRuntimeHost>>,
    /// Host-provided extension feature names advertised as `feature:<name>`.
    pub extension_features: Vec<String>,
    pub command_handlers: BTreeMap<String, Arc<dyn CommandHandler>>,
    /// Explicit compaction handler for the middleware; wins over the generic
    /// session-backed summarizer handler.
    pub compaction_handler: Option<Arc<dyn CompactionHandler>>,
    /// Install the generic session-backed compaction middleware using
    /// `ProviderSummarizer` and the configured compaction thresholds.
    pub session_compaction: bool,
    /// Host env key names used for provider/model resolution on switches.
    pub env_keys: Option<EnvKeys>,
}

impl Default for RuntimeHooks {
    fn default() -> Self {
        Self {
            base_tools: Vec::new(),
            tool_groups: Vec::new(),
            tool_policy: Arc::new(crate::tools::AllowAllToolPolicy),
            prompt_parts: PromptParts::new(),
            prompt_assembler: None,
            context_files: ContextFilePolicy::default(),
            hooks: HookRegistry::new(),
            middlewares: Vec::new(),
            extra_middlewares: Vec::new(),
            permission_overlay: None,
            permission_broker: None,
            default_permission_mode: Some(PermissionMode::DEFAULT.to_string()),
            plan_state: None,
            extension_provider: None,
            extension_host: None,
            extension_features: Vec::new(),
            command_handlers: BTreeMap::new(),
            compaction_handler: None,
            session_compaction: false,
            env_keys: None,
        }
    }
}

impl RuntimeHooks {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_base_tools(mut self, tools: impl IntoIterator<Item = Arc<dyn Tool>>) -> Self {
        self.base_tools = tools.into_iter().collect();
        self
    }

    pub fn with_tool(mut self, tool: Arc<dyn Tool>) -> Self {
        self.base_tools.push(tool);
        self
    }

    pub fn with_tool_groups(mut self, groups: impl IntoIterator<Item = ToolGroup>) -> Self {
        self.tool_groups = groups.into_iter().collect();
        self
    }

    pub fn with_tool_policy(mut self, policy: Arc<dyn ToolOverlayPolicy>) -> Self {
        self.tool_policy = policy;
        self
    }

    pub fn with_prompt_parts(mut self, parts: PromptParts) -> Self {
        self.prompt_parts = parts;
        self
    }

    pub fn with_prompt_assembler<F>(mut self, assembler: F) -> Self
    where
        F: Fn(&PromptContext<'_>) -> PromptParts + Send + Sync + 'static,
    {
        self.prompt_assembler = Some(Arc::new(assembler));
        self
    }

    pub fn with_context_files(mut self, policy: ContextFilePolicy) -> Self {
        self.context_files = policy;
        self
    }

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

    pub fn with_extra_middleware(mut self, middleware: Arc<dyn Middleware>) -> Self {
        self.extra_middlewares.push(middleware);
        self
    }

    pub fn with_permission_overlay(mut self, overlay: Arc<dyn PermissionOverlay>) -> Self {
        self.permission_overlay = Some(overlay);
        self
    }

    pub fn with_permission_broker(mut self, broker: Arc<dyn PermissionBroker>) -> Self {
        self.permission_broker = Some(broker);
        self
    }

    pub fn with_default_permission_mode(mut self, mode: impl Into<String>) -> Self {
        self.default_permission_mode = Some(mode.into());
        self
    }

    pub fn with_plan_state(mut self, plan_state: Arc<dyn PlanState>) -> Self {
        self.plan_state = Some(plan_state);
        self
    }

    pub fn with_extension_provider(mut self, provider: Arc<dyn SessionExtensionProvider>) -> Self {
        self.extension_provider = Some(provider);
        self
    }

    pub fn with_extension_host(
        mut self,
        host: Arc<dyn ExtensionRuntimeHost>,
        scope: ExecutionScope,
    ) -> Self {
        self.extension_host = Some(Arc::clone(&host));
        self.extension_provider = Some(Arc::new(HostExtensionProvider::new(host, scope)));
        self
    }

    /// Advertise host-provided extension feature names as `feature:<name>` in
    /// host capabilities.
    pub fn with_extension_features<I, S>(mut self, features: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.extension_features = features.into_iter().map(Into::into).collect();
        self
    }

    /// Add one host-provided extension feature name.
    pub fn with_extension_feature(mut self, feature: impl Into<String>) -> Self {
        self.extension_features.push(feature.into());
        self
    }

    pub fn with_command_handler(
        mut self,
        name: impl Into<String>,
        handler: Arc<dyn CommandHandler>,
    ) -> Self {
        self.command_handlers.insert(name.into(), handler);
        self
    }

    pub fn with_compaction_handler(mut self, handler: Arc<dyn CompactionHandler>) -> Self {
        self.compaction_handler = Some(handler);
        self
    }

    pub fn with_session_compaction(mut self, enabled: bool) -> Self {
        self.session_compaction = enabled;
        self
    }

    pub fn with_env_keys(mut self, keys: EnvKeys) -> Self {
        self.env_keys = Some(keys);
        self
    }
}
