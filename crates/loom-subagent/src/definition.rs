use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use loom_core::PermissionMode;
use loom_core::error::{ErrorKind, LoomError};

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Minimum length for a validated [`SubagentDefinition`] name.
pub const MIN_SUBAGENT_NAME_LEN: usize = 3;
/// Maximum length for a validated [`SubagentDefinition`] name.
pub const MAX_SUBAGENT_NAME_LEN: usize = 50;

/// Declarative dependencies attached to a [`SubagentDefinition`].
///
/// Discovery validates and confines every entry according to its source:
/// - `skills` and `agents`: named references or confined relative / `//` paths.
/// - `rules`: plain-text rule fragments loaded from confined paths (`/` absolute
///   paths are only allowed for `Global` and `PersonalCustomization` sources).
/// - `plugins` and `hooks`: installed extension/package IDs only (never raw paths).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentDependencies {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugins: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hooks: Vec<String>,
}

impl SubagentDependencies {
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
            && self.plugins.is_empty()
            && self.rules.is_empty()
            && self.agents.is_empty()
            && self.hooks.is_empty()
    }
}

/// Static configuration for one kind of delegated child or profile agent.
///
/// The framework owns structural validation, discovery, precedence, and
/// resolution; hosts supply paths, field aliases, and runtime wiring.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentDefinition {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Appended to the child's base system prompt by the host (Markdown body).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Opaque to the framework; hosts parse `provider/model` or a model id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Optional thinking/reasoning level hint interpreted by the host/provider.
    #[serde(
        default,
        alias = "thoughtLevel",
        skip_serializing_if = "Option::is_none"
    )]
    pub thought_level: Option<String>,
    /// Allowlist of tool names; `None` inherits the host's default toolset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Denied tool names; deny takes precedence over `tools`.
    #[serde(
        default,
        alias = "disallowedTools",
        skip_serializing_if = "Vec::is_empty"
    )]
    pub disallowed_tools: Vec<String>,
    /// Restrict the toolset to tools declaring `read_only_hint = true`.
    #[serde(default, alias = "readOnly", skip_serializing_if = "is_false")]
    pub read_only: bool,
    /// Narrowing-only permission mode; hosts intersect it with the parent.
    #[serde(
        default,
        alias = "permissionMode",
        skip_serializing_if = "Option::is_none"
    )]
    pub permission_mode: Option<PermissionMode>,
    #[serde(default, alias = "maxTurns", skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    /// Per-run timeout in milliseconds; restarts for each run or resume.
    /// `Some(0)` explicitly disables timeout.
    #[serde(default, alias = "timeoutMs", skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Preferred background execution mode when a delegation call omits it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<bool>,
    /// Whether host context files should be injected into the child prompt.
    #[serde(
        default,
        alias = "injectContextFiles",
        skip_serializing_if = "Option::is_none"
    )]
    pub inject_context_files: Option<bool>,
    /// Opaque per-agent MCP server configs or references (validated by the host).
    #[serde(
        default,
        alias = "mcpServers",
        skip_serializing_if = "BTreeMap::is_empty"
    )]
    pub mcp_servers: BTreeMap<String, Value>,
    /// Maximum return/notification character budget; must be >= 1 when set.
    #[serde(
        default,
        alias = "returnBudget",
        skip_serializing_if = "Option::is_none"
    )]
    pub return_budget: Option<usize>,
    /// Whether this definition is enabled for resolution and listing.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
    /// Semantic theme token used by frontends to visually distinguish agents.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    /// Omit default host prompt components and auto-injected helper tools.
    /// Never disables harness safety floors.
    #[serde(
        default,
        alias = "excludeDefaultComponents",
        skip_serializing_if = "is_false"
    )]
    pub exclude_default_components: bool,
    /// Whether this definition may be selected as a root session profile.
    #[serde(default, alias = "mainAgent", skip_serializing_if = "is_false")]
    pub main_agent: bool,
    /// Whether this definition may be invoked via delegation.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub subagent: bool,
    /// Declared skill, plugin, rule, agent, and hook dependencies.
    #[serde(default, skip_serializing_if = "SubagentDependencies::is_empty")]
    pub dependencies: SubagentDependencies,
}

impl SubagentDefinition {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            prompt: None,
            model: None,
            thought_level: None,
            tools: None,
            disallowed_tools: Vec::new(),
            read_only: false,
            permission_mode: None,
            max_turns: None,
            timeout_ms: None,
            background: None,
            inject_context_files: None,
            mcp_servers: BTreeMap::new(),
            return_budget: None,
            enabled: true,
            color: None,
            exclude_default_components: false,
            main_agent: false,
            subagent: true,
            dependencies: SubagentDependencies::default(),
        }
    }

    pub fn validate(&self) -> Result<(), LoomError> {
        validate_definition(self)
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn with_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.prompt = Some(prompt.into());
        self
    }

    pub fn with_model(mut self, model: impl Into<String>) -> Self {
        self.model = Some(model.into());
        self
    }

    pub fn with_thought_level(mut self, thought_level: impl Into<String>) -> Self {
        self.thought_level = Some(thought_level.into());
        self
    }

    pub fn with_tools(mut self, tools: Vec<String>) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn with_disallowed_tools(mut self, tools: Vec<String>) -> Self {
        self.disallowed_tools = tools;
        self
    }

    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    pub fn with_permission_mode(mut self, mode: PermissionMode) -> Self {
        self.permission_mode = Some(mode);
        self
    }

    pub fn with_max_turns(mut self, max_turns: usize) -> Self {
        self.max_turns = Some(max_turns);
        self
    }

    pub fn with_timeout_ms(mut self, timeout_ms: u64) -> Self {
        self.timeout_ms = Some(timeout_ms);
        self
    }

    pub fn with_background(mut self, background: bool) -> Self {
        self.background = Some(background);
        self
    }

    pub fn with_inject_context_files(mut self, inject: bool) -> Self {
        self.inject_context_files = Some(inject);
        self
    }

    pub fn with_mcp_servers(mut self, servers: BTreeMap<String, Value>) -> Self {
        self.mcp_servers = servers;
        self
    }

    pub fn with_return_budget(mut self, budget: usize) -> Self {
        self.return_budget = Some(budget);
        self
    }

    pub fn with_enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    pub fn with_color(mut self, color: impl Into<String>) -> Self {
        self.color = Some(color.into());
        self
    }

    pub fn with_exclude_default_components(mut self, exclude: bool) -> Self {
        self.exclude_default_components = exclude;
        self
    }

    pub fn with_main_agent(mut self, main_agent: bool) -> Self {
        self.main_agent = main_agent;
        self
    }

    pub fn with_subagent(mut self, subagent: bool) -> Self {
        self.subagent = subagent;
        self
    }

    pub fn with_dependencies(mut self, dependencies: SubagentDependencies) -> Self {
        self.dependencies = dependencies;
        self
    }
}

/// Origin layer from which a [`LoadedDefinition`] was discovered or registered.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefinitionSource {
    BuiltIn,
    Plugin { package_id: String },
    Global,
    Workspace,
    PersonalCustomization,
    SessionTemporary,
}

impl DefinitionSource {
    /// Precedence rank used when comparing definition layers.
    pub fn precedence(&self) -> u8 {
        match self {
            Self::BuiltIn => 0,
            Self::Plugin { .. } => 1,
            Self::Global => 2,
            Self::Workspace => 3,
            Self::PersonalCustomization => 4,
            Self::SessionTemporary => 5,
        }
    }
}

/// Plain-text rule fragment loaded from a confined `dependencies.rules` path.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedRule {
    pub path: PathBuf,
    pub content: String,
}

/// A validated definition paired with provenance, override tracking, token
/// estimate, and resolved rule contents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoadedDefinition {
    pub definition: SubagentDefinition,
    pub source: DefinitionSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_path: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overridden_fields: Vec<String>,
    #[serde(default)]
    pub token_estimate: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub resolved_rules: Vec<ResolvedRule>,
    #[serde(default)]
    pub disabled_by_user: bool,
}

impl LoadedDefinition {
    pub fn from_definition(definition: SubagentDefinition, source: DefinitionSource) -> Self {
        let token_estimate = definition
            .prompt
            .as_deref()
            .map_or(0, crate::definition_parse::estimate_prompt_tokens);
        Self {
            definition,
            source,
            origin_path: None,
            overridden_fields: Vec::new(),
            token_estimate,
            resolved_rules: Vec::new(),
            disabled_by_user: false,
        }
    }

    pub fn with_origin_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.origin_path = Some(path.into());
        self
    }

    pub fn is_runnable_subagent(&self) -> bool {
        self.definition.enabled && !self.disabled_by_user && self.definition.subagent
    }

    pub fn is_runnable_main_agent(&self) -> bool {
        self.definition.enabled && !self.disabled_by_user && self.definition.main_agent
    }
}

/// Validate a subagent definition name: lowercase `[a-z0-9-]{3,50}`.
pub fn validate_definition_name(name: &str) -> Result<(), LoomError> {
    if name.len() < MIN_SUBAGENT_NAME_LEN || name.len() > MAX_SUBAGENT_NAME_LEN {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent definition name `{name}` must be {MIN_SUBAGENT_NAME_LEN}..={MAX_SUBAGENT_NAME_LEN} characters matching [a-z0-9-]"
            ),
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent definition name `{name}` must contain only lowercase ASCII letters, digits, and hyphens ([a-z0-9-])"
            ),
        ));
    }
    Ok(())
}

/// Structural validation shared by direct use, parsing, and registry insertion.
/// Semantic checks that need host state (model resolution, permission widening
/// against a parent snapshot, MCP override validation) belong to the host.
pub fn validate_definition(definition: &SubagentDefinition) -> Result<(), LoomError> {
    validate_definition_name(&definition.name)?;
    if definition.max_turns == Some(0) {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent definition `{}` max_turns must be at least 1",
                definition.name
            ),
        ));
    }
    if definition.return_budget == Some(0) {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent definition `{}` return_budget must be at least 1",
                definition.name
            ),
        ));
    }
    if let Some(mode) = &definition.permission_mode
        && !PermissionMode::BUILTIN_MODES.contains(&mode.as_str())
    {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent definition `{}` has unsupported permission_mode `{mode}`; builtin modes: {}",
                definition.name,
                PermissionMode::BUILTIN_MODES.join(", ")
            ),
        ));
    }
    if definition.mcp_servers.keys().any(|k| k.trim().is_empty()) {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent definition `{}` mcp_servers contains an empty server name",
                definition.name
            ),
        ));
    }
    Ok(())
}

/// Named subagent definitions storing provenance and override state.
#[derive(Debug, Clone, Default)]
pub struct SubagentRegistry {
    entries: BTreeMap<String, LoadedDefinition>,
}

impl SubagentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validate and register a definition with [`DefinitionSource::BuiltIn`],
    /// replacing any existing entry with the same name.
    pub fn insert(&mut self, definition: SubagentDefinition) -> Result<(), LoomError> {
        self.insert_loaded(LoadedDefinition::from_definition(
            definition,
            DefinitionSource::BuiltIn,
        ))
    }

    /// Alias for [`Self::insert`] matching layer-registration call sites.
    pub fn register(&mut self, definition: SubagentDefinition) -> Result<(), LoomError> {
        self.insert(definition)
    }

    /// Validate and register a [`LoadedDefinition`], replacing any existing
    /// entry with the same name.
    pub fn insert_loaded(&mut self, loaded: LoadedDefinition) -> Result<(), LoomError> {
        loaded.definition.validate()?;
        self.entries.insert(loaded.definition.name.clone(), loaded);
        Ok(())
    }

    /// Register an immutable, session-temporary definition.
    ///
    /// Rejects shadowing existing definitions (including prior session-temporary
    /// definitions), `mcp_servers`, `dependencies`, and
    /// `exclude_default_components = true`.
    pub fn register_session_temporary(
        &mut self,
        definition: SubagentDefinition,
    ) -> Result<LoadedDefinition, LoomError> {
        definition.validate()?;
        if self.entries.contains_key(&definition.name) {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!(
                    "session-temporary subagent `{}` cannot shadow an existing definition",
                    definition.name
                ),
            ));
        }
        if !definition.mcp_servers.is_empty() {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "session-temporary subagent `{}` cannot declare mcp_servers",
                    definition.name
                ),
            ));
        }
        if !definition.dependencies.is_empty() {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "session-temporary subagent `{}` cannot declare dependencies",
                    definition.name
                ),
            ));
        }
        if definition.exclude_default_components {
            return Err(LoomError::new(
                ErrorKind::Permission,
                format!(
                    "session-temporary subagent `{}` cannot set exclude_default_components = true",
                    definition.name
                ),
            ));
        }
        let loaded =
            LoadedDefinition::from_definition(definition, DefinitionSource::SessionTemporary);
        self.entries
            .insert(loaded.definition.name.clone(), loaded.clone());
        Ok(loaded)
    }

    pub fn get(&self, name: &str) -> Option<&SubagentDefinition> {
        self.entries.get(name).map(|entry| &entry.definition)
    }

    pub fn get_loaded(&self, name: &str) -> Option<&LoadedDefinition> {
        self.entries.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &SubagentDefinition> {
        self.entries.values().map(|entry| &entry.definition)
    }

    pub fn iter_loaded(&self) -> impl Iterator<Item = &LoadedDefinition> {
        self.entries.values()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Resolve a clone of the named definition regardless of role flags,
    /// listing available names when missing.
    pub fn resolve(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        self.get(name)
            .cloned()
            .ok_or_else(|| self.unknown_error(name))
    }

    /// Resolve a definition runnable via delegation (`enabled && subagent`).
    pub fn resolve_subagent(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        let loaded = self
            .get_loaded(name)
            .ok_or_else(|| self.unknown_error(name))?;
        if loaded.disabled_by_user || !loaded.definition.enabled {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("subagent definition `{name}` is disabled"),
            ));
        }
        if !loaded.definition.subagent {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("definition `{name}` is not enabled for subagent delegation"),
            ));
        }
        Ok(loaded.definition.clone())
    }

    /// Resolve a definition selectable as a root session profile
    /// (`enabled && main_agent`).
    pub fn resolve_main_agent(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        let loaded = self
            .get_loaded(name)
            .ok_or_else(|| self.unknown_error(name))?;
        if loaded.disabled_by_user || !loaded.definition.enabled {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("main agent definition `{name}` is disabled"),
            ));
        }
        if !loaded.definition.main_agent {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                format!("definition `{name}` is not enabled as a main agent"),
            ));
        }
        Ok(loaded.definition.clone())
    }

    fn unknown_error(&self, name: &str) -> LoomError {
        let available = if self.entries.is_empty() {
            "none".to_string()
        } else {
            self.entries.keys().cloned().collect::<Vec<_>>().join(", ")
        };
        LoomError::new(
            ErrorKind::InvalidRequest,
            format!("unknown subagent definition `{name}`; available: {available}"),
        )
    }
}

/// Merge subagent definitions into a validated [`SubagentRegistry`] with
/// deterministic `builtin < plugin/extension < global` precedence.
///
/// Later layers replace same-named definitions from earlier layers, and later
/// items within a layer replace earlier items with the same name.
pub fn merge_subagent_definitions<B, E, C>(
    builtins: B,
    extensions: E,
    config: C,
) -> Result<SubagentRegistry, LoomError>
where
    B: IntoIterator<Item = SubagentDefinition>,
    E: IntoIterator<Item = SubagentDefinition>,
    C: IntoIterator<Item = SubagentDefinition>,
{
    let mut registry = SubagentRegistry::new();
    for definition in builtins {
        registry.insert_loaded(LoadedDefinition::from_definition(
            definition,
            DefinitionSource::BuiltIn,
        ))?;
    }
    for definition in extensions {
        registry.insert_loaded(LoadedDefinition::from_definition(
            definition,
            DefinitionSource::Plugin {
                package_id: "extension".to_string(),
            },
        ))?;
    }
    for definition in config {
        registry.insert_loaded(LoadedDefinition::from_definition(
            definition,
            DefinitionSource::Global,
        ))?;
    }
    Ok(registry)
}
