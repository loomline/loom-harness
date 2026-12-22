use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use loom_core::PermissionMode;
use loom_core::error::{ErrorKind, LoomError};

/// Static configuration for one kind of delegated child agent.
///
/// The framework owns structural validation and resolution; hosts decide where
/// definitions come from (config files, extensions, built-ins) and how to apply
/// the optional prompt, model, tools, and permission restriction when they
/// assemble the child.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SubagentDefinition {
    pub name: String,
    #[serde(default)]
    pub description: String,
    /// Appended to the child's base system prompt by the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// Opaque to the framework; hosts parse `provider/model` or a model id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Allowlist of tool names; `None` inherits the host's default toolset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Denied tool names; deny takes precedence over `tools`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disallowed_tools: Vec<String>,
    /// Narrowing-only permission mode; hosts intersect it with the parent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_turns: Option<usize>,
    /// Per-run timeout in milliseconds; restarts for each run or resume.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
}

impl Default for SubagentDefinition {
    fn default() -> Self {
        Self::named("default")
    }
}

impl SubagentDefinition {
    pub fn named(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            description: String::new(),
            prompt: None,
            model: None,
            tools: None,
            disallowed_tools: Vec::new(),
            permission_mode: None,
            max_turns: None,
            timeout_ms: None,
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

    pub fn with_tools(mut self, tools: Vec<String>) -> Self {
        self.tools = Some(tools);
        self
    }

    pub fn with_disallowed_tools(mut self, tools: Vec<String>) -> Self {
        self.disallowed_tools = tools;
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
}

/// Structural validation shared by direct use and registry registration.
/// Semantic checks that need host state (model resolution, permission
/// widening against a parent snapshot) belong to the host.
pub fn validate_definition(definition: &SubagentDefinition) -> Result<(), LoomError> {
    if definition.name.trim().is_empty() {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            "subagent definition name must not be empty",
        ));
    }
    if definition.name.trim() != definition.name {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent definition name `{}` must not have leading or trailing whitespace",
                definition.name
            ),
        ));
    }
    if definition.max_turns == Some(0) {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent definition `{}` max_turns must be at least 1",
                definition.name
            ),
        ));
    }
    if definition.timeout_ms == Some(0) {
        return Err(LoomError::new(
            ErrorKind::InvalidRequest,
            format!(
                "subagent definition `{}` timeout_ms must be at least 1",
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
    Ok(())
}

/// Named subagent definitions with deterministic precedence: hosts register
/// built-ins first, then extension definitions, then application config so a
/// later registration replaces an earlier one with the same name.
#[derive(Debug, Clone, Default)]
pub struct SubagentRegistry {
    definitions: BTreeMap<String, SubagentDefinition>,
}

impl SubagentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Validate and register a definition, replacing any existing definition
    /// with the same name.
    pub fn insert(&mut self, definition: SubagentDefinition) -> Result<(), LoomError> {
        definition.validate()?;
        self.definitions.insert(definition.name.clone(), definition);
        Ok(())
    }

    /// Alias for [`Self::insert`] matching layer-registration call sites.
    pub fn register(&mut self, definition: SubagentDefinition) -> Result<(), LoomError> {
        self.insert(definition)
    }

    pub fn get(&self, name: &str) -> Option<&SubagentDefinition> {
        self.definitions.get(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &SubagentDefinition> {
        self.definitions.values()
    }

    pub fn len(&self) -> usize {
        self.definitions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.definitions.is_empty()
    }

    /// Look up the built-in-style `"default"` definition.
    pub fn default_definition(&self) -> Option<&SubagentDefinition> {
        self.get("default")
    }

    /// Resolve a clone of the named definition, listing available names when
    /// the name is unknown so host errors are actionable.
    pub fn resolve(&self, name: &str) -> Result<SubagentDefinition, LoomError> {
        self.get(name).cloned().ok_or_else(|| {
            let available = if self.definitions.is_empty() {
                "none".to_string()
            } else {
                self.definitions
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            LoomError::new(
                ErrorKind::InvalidRequest,
                format!("unknown subagent definition `{name}`; available: {available}"),
            )
        })
    }
}

/// Merge subagent definitions into a validated [`SubagentRegistry`] with
/// deterministic `builtin < package/extension < config` precedence.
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
        registry.insert(definition)?;
    }
    for definition in extensions {
        registry.insert(definition)?;
    }
    for definition in config {
        registry.insert(definition)?;
    }
    Ok(registry)
}
