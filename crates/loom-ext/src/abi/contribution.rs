//! Extension contribution descriptors and open host-defined slots.
//!
//! All runtimes emit the same [`ExtensionContribution`] structure regardless of
//! whether they are native Rust, scripting VMs, or out-of-process RPC plugins.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    CancellationToken, CompactionTrigger, Hook, HookPoint, HookRegistration, LoomError, Message,
    Middleware, MiddlewarePoint, ModelProvider, PromptSection, Tool, ToolGroup, ToolOrigin,
};
use loom_ui_contract::KeybindingHint;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::abi::custom_points::CustomPointContribution;
use crate::abi::origin::ExtensionOrigin;
use crate::abi::scope::AbiExecutionScope;
use crate::abi::service::{InputAdmissionPredicate, ServiceHandler};

/// Validates that a tool's `is_read_only()` agrees with its declarative
/// `annotations().read_only_hint`.
pub fn validate_tool_read_only_consistency(tool: &dyn Tool) -> Result<(), LoomError> {
    let is_read_only = tool.is_read_only();
    let hint = tool.annotations().read_only_hint;
    if is_read_only != hint {
        return Err(LoomError::config(format!(
            "tool `{}` has inconsistent read-only metadata: is_read_only()={is_read_only}, annotations().read_only_hint={hint}",
            tool.name()
        )));
    }
    Ok(())
}

/// Tool paired with the explicit origin of the extension that contributed it.
#[derive(Clone)]
pub struct ToolContribution {
    pub origin: ExtensionOrigin,
    pub tool: Arc<dyn Tool>,
}

impl ToolContribution {
    pub fn new(origin: ExtensionOrigin, tool: Arc<dyn Tool>) -> Self {
        Self { origin, tool }
    }

    pub fn to_tool_origin(&self) -> ToolOrigin {
        self.origin.to_tool_origin()
    }
}

/// Hook paired with registration metadata and explicitly declared hook points.
#[derive(Clone)]
pub struct HookContribution {
    pub hook: Arc<dyn Hook>,
    pub registration: HookRegistration,
    pub points: BTreeSet<HookPoint>,
}

impl HookContribution {
    pub fn new(
        hook: Arc<dyn Hook>,
        registration: HookRegistration,
        points: impl IntoIterator<Item = HookPoint>,
    ) -> Self {
        Self {
            hook,
            registration,
            points: points.into_iter().collect(),
        }
    }

    /// Contributes a hook scoped to a single [`HookPoint`] on both typed and
    /// notification channels (`HookDispatchTarget::Any`), matching the
    /// semantics of [`Self::for_points`] for 1 or more points. Use
    /// [`Self::for_notify_point`] or [`HookRegistration::with_point`] when
    /// pinning to exclusively one channel (for example with `once = true`).
    pub fn for_point(point: HookPoint, hook: Arc<dyn Hook>) -> Self {
        let registration = HookRegistration {
            point: Some(point),
            ..Default::default()
        };
        Self {
            hook,
            registration,
            points: BTreeSet::from([point]),
        }
    }

    pub fn for_points(points: impl IntoIterator<Item = HookPoint>, hook: Arc<dyn Hook>) -> Self {
        let points: BTreeSet<HookPoint> = points.into_iter().collect();
        let mut registration = HookRegistration::default();
        if points.len() == 1
            && let Some(&only) = points.iter().next()
        {
            registration.point = Some(only);
        }
        Self {
            hook,
            registration,
            points,
        }
    }

    /// Contributes a notification-only (`on_event`) hook pinned to `point`,
    /// including overlapping catalog points such as `HookPoint::PromptAssemble`
    /// (`SystemPromptAssembled`) and `HookPoint::TurnEnd`.
    pub fn for_notify_point(point: HookPoint, hook: Arc<dyn Hook>) -> Self {
        Self {
            hook,
            registration: HookRegistration::default().with_notify_point(point),
            points: BTreeSet::from([point]),
        }
    }

    /// Contributes a notification-only (`on_event`) hook filtered to `points`.
    pub fn for_notify_points(
        points: impl IntoIterator<Item = HookPoint>,
        hook: Arc<dyn Hook>,
    ) -> Self {
        let points: BTreeSet<HookPoint> = points.into_iter().collect();
        let mut registration = HookRegistration::default().with_notify_only();
        if points.len() == 1
            && let Some(&only) = points.iter().next()
        {
            registration.point = Some(only);
        }
        Self {
            hook,
            registration,
            points,
        }
    }

    pub fn with_registration(mut self, registration: HookRegistration) -> Self {
        self.registration = registration;
        self
    }

    pub fn with_matcher(mut self, matcher: loom_core::HookMatcher) -> Self {
        self.registration = self.registration.with_matcher(matcher);
        self
    }

    pub fn with_point(mut self, point: HookPoint) -> Self {
        self.points.insert(point);
        self
    }

    pub fn has_point(&self, point: HookPoint) -> bool {
        self.points.contains(&point)
    }
}

/// All closed middleware around-points.
pub const ALL_MIDDLEWARE_POINTS: &[MiddlewarePoint] = &[
    MiddlewarePoint::ModelCall,
    MiddlewarePoint::ToolCall,
    MiddlewarePoint::Compaction,
    MiddlewarePoint::SystemPrompt,
];

/// Middleware carrying an explicit stable identifier and declared
/// [`MiddlewarePoint`] set for capability checks and runtime filtering.
#[derive(Clone)]
pub struct NamedMiddleware {
    pub id: String,
    pub middleware: Arc<dyn Middleware>,
    pub points: BTreeSet<MiddlewarePoint>,
}

impl NamedMiddleware {
    /// Declares all four middleware around-points by default so callers cannot
    /// silently bypass data-plane capability enforcement. Use
    /// [`Self::for_points`] or [`Self::with_points`] to narrow the grant.
    pub fn new(id: impl Into<String>, middleware: Arc<dyn Middleware>) -> Self {
        Self {
            id: id.into(),
            middleware,
            points: ALL_MIDDLEWARE_POINTS.iter().copied().collect(),
        }
    }

    pub fn for_points(
        id: impl Into<String>,
        points: impl IntoIterator<Item = MiddlewarePoint>,
        middleware: Arc<dyn Middleware>,
    ) -> Self {
        Self {
            id: id.into(),
            middleware,
            points: points.into_iter().collect(),
        }
    }

    pub fn with_points(mut self, points: impl IntoIterator<Item = MiddlewarePoint>) -> Self {
        self.points = points.into_iter().collect();
        self
    }

    pub fn with_point(mut self, point: MiddlewarePoint) -> Self {
        self.points.clear();
        self.points.insert(point);
        self
    }

    pub fn has_point(&self, point: MiddlewarePoint) -> bool {
        self.points.contains(&point)
    }
}

/// How a frontend should handle a command's returned output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutputMode {
    #[default]
    Display,
    SubmitToModel,
    Silent,
}

/// Maximum number of completion candidates returned by one command completion query.
pub const MAX_COMMAND_COMPLETION_ITEMS: usize = 50;

/// Maximum UTF-8 byte length for each text field on a [`CommandCompletionItem`].
pub const MAX_COMMAND_COMPLETION_TEXT_BYTES: usize = 256;

/// One completion candidate returned by [`AbiCommand::complete`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandCompletionItem {
    pub id: String,
    pub label: String,
    pub insert_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disambiguator: Option<String>,
}

/// Truncate `text` on a UTF-8 char boundary to at most
/// [`MAX_COMMAND_COMPLETION_TEXT_BYTES`] bytes.
pub fn clamp_command_completion_text(text: &str) -> String {
    if text.len() <= MAX_COMMAND_COMPLETION_TEXT_BYTES {
        return text.to_string();
    }
    let mut end = MAX_COMMAND_COMPLETION_TEXT_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

/// Bound completion item count and text field sizes. Returns `(items, truncated)`.
pub fn sanitize_command_completion_items(
    items: Vec<CommandCompletionItem>,
    limit: usize,
) -> (Vec<CommandCompletionItem>, bool) {
    let cap = limit.min(MAX_COMMAND_COMPLETION_ITEMS);
    let mut truncated = items.len() > cap;
    let out = items
        .into_iter()
        .take(cap)
        .map(|item| {
            let id = clamp_command_completion_text(&item.id);
            let label = clamp_command_completion_text(&item.label);
            let insert_text = clamp_command_completion_text(&item.insert_text);
            let description = item
                .description
                .as_deref()
                .map(clamp_command_completion_text);
            let disambiguator = item
                .disambiguator
                .as_deref()
                .map(clamp_command_completion_text);
            if id.len() < item.id.len()
                || label.len() < item.label.len()
                || insert_text.len() < item.insert_text.len()
                || item
                    .description
                    .as_ref()
                    .zip(description.as_ref())
                    .is_some_and(|(orig, clamped)| clamped.len() < orig.len())
                || item
                    .disambiguator
                    .as_ref()
                    .zip(disambiguator.as_ref())
                    .is_some_and(|(orig, clamped)| clamped.len() < orig.len())
            {
                truncated = true;
            }
            CommandCompletionItem {
                id,
                label,
                insert_text,
                description,
                disambiguator,
            }
        })
        .collect();
    (out, truncated)
}

/// Rich descriptor metadata for a contributed slash command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RichCommandSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    #[serde(default)]
    pub output_mode: CommandOutputMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub overrides_local: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub has_completions: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keybinding_hint: Option<KeybindingHint>,
}

impl RichCommandSpec {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: None,
            argument_hint: None,
            output_mode: CommandOutputMode::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            has_completions: false,
            keybinding_hint: None,
        }
    }
}

/// Context passed into an [`AbiCommand::execute`] invocation.
#[derive(Debug, Clone)]
pub struct CommandContext {
    pub scope: AbiExecutionScope,
    pub cancel: CancellationToken,
}

/// Result produced by an [`AbiCommand::execute`] invocation.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandOutcome {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_mode: Option<CommandOutputMode>,
}

/// Async slash command contributed by an extension.
#[async_trait]
pub trait AbiCommand: Send + Sync {
    fn spec(&self) -> RichCommandSpec;

    async fn execute(&self, args: &str, ctx: CommandContext) -> Result<CommandOutcome, LoomError>;

    /// Whether this command supplies dynamic argument completions via [`Self::complete`].
    fn supports_completion(&self) -> bool {
        false
    }

    /// Return bounded argument completion candidates for `prefix`.
    async fn complete(
        &self,
        _prefix: &str,
        _ctx: CommandContext,
    ) -> Result<Vec<CommandCompletionItem>, LoomError> {
        Ok(Vec::new())
    }
}

/// Model provider contribution plus optional catalog model descriptors.
#[derive(Clone)]
pub struct ProviderContribution {
    pub name: String,
    pub provider: Arc<dyn ModelProvider>,
    pub catalog_models: Vec<Value>,
}

impl ProviderContribution {
    pub fn new(name: impl Into<String>, provider: Arc<dyn ModelProvider>) -> Self {
        Self {
            name: name.into(),
            provider,
            catalog_models: Vec::new(),
        }
    }

    pub fn with_catalog_models(mut self, catalog_models: Vec<Value>) -> Self {
        self.catalog_models = catalog_models;
        self
    }
}

/// Category of a lightweight resource descriptor (without coupling to resource I/O).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    Skill,
    Prompt,
    Theme,
    Custom(String),
}

/// Plain descriptor for a skill, prompt, theme, or host-defined resource.
///
/// For [`ResourceKind::Skill`], `metadata` carries the aligned skill metadata
/// fields (`description`, `license`, `compatibility`, `metadata`,
/// `allowed-tools`, `disable-model-invocation`, `disable-slash-command`, and
/// `virtual_resources`) as a pure JSON object validated by the host's skill
/// builder without coupling `loom-ext` to resource I/O crates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourceContribution {
    pub kind: ResourceKind,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default = "empty_metadata")]
    pub metadata: Value,
}

fn empty_metadata() -> Value {
    Value::Null
}

/// Namespaced RPC method exposed by an extension (`ext/<extension_id>/<method>`).
#[derive(Clone)]
pub struct RpcMethodContribution {
    pub extension_id: String,
    pub method: String,
    pub required_capability: Option<String>,
    pub handler: Arc<dyn ServiceHandler>,
}

impl RpcMethodContribution {
    pub fn new(
        extension_id: impl Into<String>,
        method: impl Into<String>,
        required_capability: Option<String>,
        handler: Arc<dyn ServiceHandler>,
    ) -> Self {
        Self {
            extension_id: extension_id.into(),
            method: method.into(),
            required_capability,
            handler,
        }
    }

    pub fn qualified_name(&self) -> String {
        format!("ext/{}/{}", self.extension_id, self.method)
    }
}

/// Guarded session mutation evaluated before switching, forking, or navigating.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SessionMutation {
    Switch { target_entry_id: String },
    Fork { from_entry_id: String },
    Tree { target_entry_id: String },
}

/// Decision returned by an [`AbiSessionMutationHandler`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionMutationDecision {
    Continue,
    Veto(String),
}

/// Handler allowed to veto a session mutation before it commits.
#[async_trait]
pub trait AbiSessionMutationHandler: Send + Sync {
    async fn before_mutation(
        &self,
        mutation: &SessionMutation,
        scope: &AbiExecutionScope,
    ) -> Result<SessionMutationDecision, LoomError>;
}

/// Pure JSON-based resource discovery hook keeping `loom-ext` free of resource crates.
#[async_trait]
pub trait AbiResourceDiscoveryHook: Send + Sync {
    async fn discover(&self, context: Value, scope: &AbiExecutionScope)
    -> Result<Value, LoomError>;
}

/// Pure zero-I/O request passed to an extension-contributed [`AbiCompactionHandler`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiCompactionRequest {
    pub trigger: CompactionTrigger,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(default)]
    pub messages: Vec<Message>,
}

/// Pure zero-I/O result returned by an extension-contributed [`AbiCompactionHandler`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiCompactionResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<Message>>,
}

/// Pure zero-I/O compaction handler contributed by an extension.
#[async_trait]
pub trait AbiCompactionHandler: Send + Sync {
    async fn compact(
        &self,
        request: AbiCompactionRequest,
        scope: &AbiExecutionScope,
        cancel: &CancellationToken,
    ) -> Result<AbiCompactionResult, LoomError>;
}

/// Evaluates all session mutation handlers in registration order.
///
/// Fail-closed: stops at the first veto or handler error and attributes it to
/// the registering extension id.
pub async fn check_session_mutation(
    set: &ExtensionContributionSet,
    mutation: &SessionMutation,
    scope: &AbiExecutionScope,
) -> Result<(), LoomError> {
    for (extension_id, handler) in set.session_mutations() {
        match handler.before_mutation(mutation, scope).await {
            Ok(SessionMutationDecision::Continue) => {}
            Ok(SessionMutationDecision::Veto(reason)) => {
                return Err(LoomError::new(
                    loom_core::ErrorKind::InvalidRequest,
                    format!("session mutation vetoed by extension `{extension_id}`: {reason}"),
                ));
            }
            Err(error) => {
                return Err(LoomError::new(
                    loom_core::ErrorKind::InvalidRequest,
                    format!(
                        "extension `{extension_id}` session mutation handler failed: {}",
                        error.message
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Declarative tool group contributed by an extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolGroupContribution {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub tools: Vec<String>,
    #[serde(default)]
    pub default_active: bool,
}

impl ToolGroupContribution {
    pub fn to_tool_group(&self) -> ToolGroup {
        ToolGroup::new(
            self.name.clone(),
            self.description.clone().unwrap_or_default(),
            self.tools.iter().cloned(),
            self.default_active,
        )
    }
}

/// Declarative system prompt section contributed by an extension.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSectionContribution {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub content: String,
    #[serde(default)]
    pub priority: i32,
    #[serde(default)]
    pub cacheable: bool,
}

impl PromptSectionContribution {
    pub fn to_prompt_section(&self) -> PromptSection {
        PromptSection::new(
            self.id.clone(),
            self.title.clone().unwrap_or_else(|| self.id.clone()),
            self.content.clone(),
        )
    }
}

/// Declarative MCP server configuration contributed by an extension.
///
/// Stored as a generic JSON object so `loom-ext` stays independent of
/// `loom-mcp`. Hosts parse and validate `config` before connecting.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McpServerContribution {
    pub name: String,
    pub config: Value,
}

impl McpServerContribution {
    pub fn new(name: impl Into<String>, config: Value) -> Self {
        Self {
            name: name.into(),
            config,
        }
    }

    /// Validates that `name` is non-blank and `config` is a JSON object.
    pub fn validate(&self) -> Result<(), LoomError> {
        if self.name.trim().is_empty() {
            return Err(LoomError::config(
                "MCP server contribution `name` must not be empty",
            ));
        }
        if !self.config.is_object() {
            return Err(LoomError::config(format!(
                "MCP server contribution `{}` `config` must be a JSON object",
                self.name
            )));
        }
        Ok(())
    }
}

/// Contributions registered by a single extension instance.
#[derive(Clone)]
pub struct ExtensionContribution {
    pub extension_id: String,
    pub origin: ExtensionOrigin,
    pub tools: Vec<ToolContribution>,
    pub tool_groups: Vec<ToolGroupContribution>,
    pub prompt_sections: Vec<PromptSectionContribution>,
    pub mcp_servers: Vec<McpServerContribution>,
    pub input_admission_predicates: Vec<Arc<dyn InputAdmissionPredicate>>,
    pub hooks: Vec<HookContribution>,
    pub middlewares: Vec<NamedMiddleware>,
    pub commands: Vec<Arc<dyn AbiCommand>>,
    pub providers: Vec<ProviderContribution>,
    pub resources: Vec<ResourceContribution>,
    pub subagents: Vec<Value>,
    pub rpc_methods: Vec<RpcMethodContribution>,
    pub session_mutations: Vec<(String, Arc<dyn AbiSessionMutationHandler>)>,
    pub resource_discovery_hooks: Vec<Arc<dyn AbiResourceDiscoveryHook>>,
    pub compaction_handler: Option<Arc<dyn AbiCompactionHandler>>,
    pub custom_points: Vec<CustomPointContribution>,
    pub custom_slots: BTreeMap<String, Vec<Value>>,
}

impl ExtensionContribution {
    pub fn new(extension_id: impl Into<String>, origin: ExtensionOrigin) -> Self {
        Self {
            extension_id: extension_id.into(),
            origin,
            tools: Vec::new(),
            tool_groups: Vec::new(),
            prompt_sections: Vec::new(),
            mcp_servers: Vec::new(),
            input_admission_predicates: Vec::new(),
            hooks: Vec::new(),
            middlewares: Vec::new(),
            commands: Vec::new(),
            providers: Vec::new(),
            resources: Vec::new(),
            subagents: Vec::new(),
            rpc_methods: Vec::new(),
            session_mutations: Vec::new(),
            resource_discovery_hooks: Vec::new(),
            compaction_handler: None,
            custom_points: Vec::new(),
            custom_slots: BTreeMap::new(),
        }
    }

    /// Appends one JSON payload into an open host-defined contribution slot.
    pub fn push_custom_slot(&mut self, slot: impl Into<String>, value: Value) {
        self.custom_slots
            .entry(slot.into())
            .or_default()
            .push(value);
    }

    /// Validates contribution invariants before committing a generation.
    pub fn validate(&self) -> Result<(), LoomError> {
        for contribution in &self.tools {
            validate_tool_read_only_consistency(contribution.tool.as_ref())?;
        }
        for group in &self.tool_groups {
            if group.name.trim().is_empty() {
                return Err(LoomError::config(format!(
                    "extension `{}` registered a tool group with an empty name",
                    self.extension_id
                )));
            }
        }
        for section in &self.prompt_sections {
            if section.id.trim().is_empty() {
                return Err(LoomError::config(format!(
                    "extension `{}` registered a prompt section with an empty id",
                    self.extension_id
                )));
            }
        }
        for server in &self.mcp_servers {
            server.validate().map_err(|err| {
                LoomError::config(format!(
                    "extension `{}`: {}",
                    self.extension_id, err.message
                ))
            })?;
        }
        for middleware in &self.middlewares {
            if middleware.id.trim().is_empty() {
                return Err(LoomError::config(format!(
                    "extension `{}` registered a middleware with an empty id",
                    self.extension_id
                )));
            }
        }
        for command in &self.commands {
            if command.spec().name.trim().is_empty() {
                return Err(LoomError::config(format!(
                    "extension `{}` registered a command with an empty name",
                    self.extension_id
                )));
            }
        }
        for resource in &self.resources {
            if resource.name.trim().is_empty() {
                return Err(LoomError::config(format!(
                    "extension `{}` registered a resource with an empty name",
                    self.extension_id
                )));
            }
        }
        for rpc in &self.rpc_methods {
            if rpc.method.trim().is_empty() {
                return Err(LoomError::config(format!(
                    "extension `{}` registered an RPC method with an empty name",
                    self.extension_id
                )));
            }
        }
        for custom in &self.custom_points {
            if custom.point.trim().is_empty() {
                return Err(LoomError::config(format!(
                    "extension `{}` registered a custom point handler with an empty point name",
                    self.extension_id
                )));
            }
        }
        Ok(())
    }
}

/// Ordered collection of contributions produced by an adapter or generation.
#[derive(Clone, Default)]
pub struct ExtensionContributionSet {
    pub entries: Vec<ExtensionContribution>,
}

impl ExtensionContributionSet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, contribution: ExtensionContribution) {
        self.entries.push(contribution);
    }

    pub fn merge(&mut self, other: Self) {
        self.entries.extend(other.entries);
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn validate(&self) -> Result<(), LoomError> {
        for entry in &self.entries {
            entry.validate()?;
        }
        Ok(())
    }

    pub fn tools(&self) -> impl Iterator<Item = &ToolContribution> {
        self.entries.iter().flat_map(|entry| entry.tools.iter())
    }

    pub fn tool_groups(&self) -> impl Iterator<Item = &ToolGroupContribution> {
        self.entries
            .iter()
            .flat_map(|entry| entry.tool_groups.iter())
    }

    pub fn prompt_sections(&self) -> impl Iterator<Item = &PromptSectionContribution> {
        self.entries
            .iter()
            .flat_map(|entry| entry.prompt_sections.iter())
    }

    pub fn mcp_servers(
        &self,
    ) -> impl Iterator<Item = (&str, &ExtensionOrigin, &McpServerContribution)> {
        self.entries.iter().flat_map(|entry| {
            entry
                .mcp_servers
                .iter()
                .map(move |server| (entry.extension_id.as_str(), &entry.origin, server))
        })
    }

    pub fn input_admission_predicates(
        &self,
    ) -> impl Iterator<Item = &Arc<dyn InputAdmissionPredicate>> {
        self.entries
            .iter()
            .flat_map(|entry| entry.input_admission_predicates.iter())
    }

    pub fn hooks(&self) -> impl Iterator<Item = &HookContribution> {
        self.entries.iter().flat_map(|entry| entry.hooks.iter())
    }

    pub fn middlewares(&self) -> impl Iterator<Item = &NamedMiddleware> {
        self.entries
            .iter()
            .flat_map(|entry| entry.middlewares.iter())
    }

    pub fn commands(&self) -> impl Iterator<Item = &Arc<dyn AbiCommand>> {
        self.entries.iter().flat_map(|entry| entry.commands.iter())
    }

    pub fn providers(&self) -> impl Iterator<Item = &ProviderContribution> {
        self.entries.iter().flat_map(|entry| entry.providers.iter())
    }

    pub fn resources(&self) -> impl Iterator<Item = &ResourceContribution> {
        self.entries.iter().flat_map(|entry| entry.resources.iter())
    }

    pub fn subagents(&self) -> impl Iterator<Item = &Value> {
        self.entries.iter().flat_map(|entry| entry.subagents.iter())
    }

    pub fn rpc_methods(&self) -> impl Iterator<Item = &RpcMethodContribution> {
        self.entries
            .iter()
            .flat_map(|entry| entry.rpc_methods.iter())
    }

    pub fn session_mutations(
        &self,
    ) -> impl Iterator<Item = &(String, Arc<dyn AbiSessionMutationHandler>)> {
        self.entries
            .iter()
            .flat_map(|entry| entry.session_mutations.iter())
    }

    pub fn resource_discovery_hooks(
        &self,
    ) -> impl Iterator<Item = &Arc<dyn AbiResourceDiscoveryHook>> {
        self.entries
            .iter()
            .flat_map(|entry| entry.resource_discovery_hooks.iter())
    }

    /// Returns the active extension-contributed compaction handler, if any.
    ///
    /// Precedence is deterministic: the last registered extension contributing
    /// a compaction handler wins (overlay semantics). Hosts can always override
    /// or disable compaction independently of this contribution.
    pub fn compaction_handler(&self) -> Option<(&str, &Arc<dyn AbiCompactionHandler>)> {
        self.entries.iter().rev().find_map(|entry| {
            entry
                .compaction_handler
                .as_ref()
                .map(|handler| (entry.extension_id.as_str(), handler))
        })
    }

    pub fn custom_points(&self) -> impl Iterator<Item = (&str, &CustomPointContribution)> {
        self.entries.iter().flat_map(|entry| {
            entry
                .custom_points
                .iter()
                .map(move |cp| (entry.extension_id.as_str(), cp))
        })
    }

    pub fn custom_slot(&self, slot: &str) -> Vec<&Value> {
        self.entries
            .iter()
            .filter_map(|entry| entry.custom_slots.get(slot))
            .flatten()
            .collect()
    }

    /// Projects non-executable static metadata and descriptors from this
    /// contribution set without exposing live tools, hooks, middlewares,
    /// commands, providers, RPC handlers, or session mutation handlers.
    pub fn metadata_view(&self) -> crate::abi::metadata::ExtensionMetadataView {
        crate::abi::metadata::ExtensionMetadataView::from_contributions(self)
    }
}
