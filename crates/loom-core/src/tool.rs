use std::fmt;
use std::str::FromStr;
use std::time::Duration;

use async_trait::async_trait;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::cancellation::CancellationToken;
use crate::error::{ErrorKind, LoomError};
pub use crate::message::ToolResult;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    Sequential,
    #[default]
    Parallel,
}

/// Visibility scope for a tool. `Main` tools are visible only to the root
/// session; hosts may narrow further. Scope is host policy and is absent from
/// [`ToolDefinition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolScope {
    #[default]
    All,
    Main,
}

/// How a tool participates in model-facing tool lists and search.
///
/// `Direct` tools are active, model-visible, and user-visible by default.
/// `Deferred` tools stay inactive until activated by default, a tool group,
/// search, or a loadout, and are searchable while inactive. `Hidden` tools are
/// never model-visible or searchable; only the host or a nested invocation can
/// execute them. `ModelOnly` tools behave like `Direct` for the model but are
/// omitted from user-facing tool listings.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolExposure {
    #[default]
    Direct,
    Deferred,
    Hidden,
    ModelOnly,
}

/// Declarative, advisory tool hints for hosts, policy, and UI. Providers never
/// see these annotations; enforcement remains the permission layer's job.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ToolAnnotations {
    #[serde(skip_serializing_if = "is_false")]
    pub read_only_hint: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub destructive_hint: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub idempotent_hint: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub open_world_hint: bool,
    /// Tool edits files in the workspace, so accept-edits mode may auto-allow
    /// it without matching a tool name.
    #[serde(default, skip_serializing_if = "is_false")]
    pub file_edit_hint: bool,
    /// Argument key carrying the shell command string, when the tool runs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shell_command_arg: Option<String>,
    /// Argument key carrying the working directory string, when the tool
    /// accepts a per-call directory override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir_arg: Option<String>,
    /// Argument key carrying the primary path for path-scoped permission
    /// rules; unannotated tools fall back to `path`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path_arg: Option<String>,
}

impl ToolAnnotations {
    pub fn with_file_edit_hint(mut self, value: bool) -> Self {
        self.file_edit_hint = value;
        self
    }

    pub fn with_shell_command_arg(mut self, key: impl Into<String>) -> Self {
        self.shell_command_arg = Some(key.into());
        self
    }

    pub fn with_workdir_arg(mut self, key: impl Into<String>) -> Self {
        self.workdir_arg = Some(key.into());
        self
    }

    pub fn with_path_arg(mut self, key: impl Into<String>) -> Self {
        self.path_arg = Some(key.into());
        self
    }
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Where a tool came from. Host-stamped in the toolkit and registration layer
/// so precedence, child filtering, and worktree rebinding can attribute tools.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToolOrigin {
    Builtin,
    Extension(String),
    Package(String),
    Mcp(String),
    /// Host-defined open origin formatted as `custom:<label>`.
    Custom(String),
}

impl ToolOrigin {
    pub fn extension(id: impl Into<String>) -> Self {
        Self::Extension(id.into())
    }

    pub fn package(id: impl Into<String>) -> Self {
        Self::Package(id.into())
    }

    pub fn mcp(server: impl Into<String>) -> Self {
        Self::Mcp(server.into())
    }

    pub fn custom(label: impl Into<String>) -> Self {
        Self::Custom(label.into())
    }

    pub fn is_builtin(&self) -> bool {
        matches!(self, Self::Builtin)
    }
}

impl fmt::Display for ToolOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Builtin => f.write_str("builtin"),
            Self::Extension(id) => write!(f, "extension:{id}"),
            Self::Package(id) => write!(f, "package:{id}"),
            Self::Mcp(server) => write!(f, "mcp:{server}"),
            Self::Custom(label) => write!(f, "custom:{label}"),
        }
    }
}

impl FromStr for ToolOrigin {
    type Err = LoomError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        if raw == "builtin" {
            return Ok(Self::Builtin);
        }
        let Some((kind, id)) = raw.split_once(':') else {
            return Err(invalid_origin(raw));
        };
        if id.is_empty() {
            return Err(invalid_origin(raw));
        }
        match kind {
            "extension" => Ok(Self::Extension(id.to_string())),
            "package" => Ok(Self::Package(id.to_string())),
            "mcp" => Ok(Self::Mcp(id.to_string())),
            "custom" => Ok(Self::Custom(id.to_string())),
            _ => Err(invalid_origin(raw)),
        }
    }
}

fn invalid_origin(raw: &str) -> LoomError {
    LoomError::config(format!("invalid tool origin: {raw:?}"))
}

impl Serialize for ToolOrigin {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for ToolOrigin {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        raw.parse().map_err(serde::de::Error::custom)
    }
}

/// Policy hint for whether older non-error, non-media results from a tool may
/// be microcompacted in request projections. Never sent to providers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResultCompactability {
    /// Compactable when `annotations.read_only_hint` is true; protected otherwise.
    #[default]
    Default,
    /// Explicitly safe to microcompact older non-error, non-media results.
    Compactable,
    /// Never microcompacted; preserved until durable compaction.
    Protected,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    /// JSON Schema object describing the tool's arguments.
    pub parameters: serde_json::Value,
    pub timeout: Option<Duration>,
    pub execution_mode: ExecutionMode,
    pub exposure: ToolExposure,
    pub namespace: Option<String>,
    pub default_active: bool,
    pub annotations: ToolAnnotations,
    pub result_compactability: ResultCompactability,
}

impl ToolSpec {
    pub fn with_result_compactability(mut self, mode: ResultCompactability) -> Self {
        self.result_compactability = mode;
        self
    }

    pub fn is_result_compactable(&self) -> bool {
        match self.result_compactability {
            ResultCompactability::Default => self.annotations.read_only_hint,
            ResultCompactability::Compactable => true,
            ResultCompactability::Protected => false,
        }
    }
}

/// Handle a tool uses to stream progress updates while it runs. Updates are
/// delivered as [`AgentEvent::ToolExecutionUpdate`](crate::event::AgentEvent)
/// before the call's terminal `ToolExecutionEnd`.
#[derive(Debug, Clone)]
pub struct ToolUpdateSender {
    tx: futures::channel::mpsc::UnboundedSender<serde_json::Value>,
}

impl ToolUpdateSender {
    pub fn new(tx: futures::channel::mpsc::UnboundedSender<serde_json::Value>) -> Self {
        Self { tx }
    }

    /// Returns false once the receiver is gone (run cancelled or call ended).
    pub fn send(&self, update: serde_json::Value) -> bool {
        self.tx.unbounded_send(update).is_ok()
    }
}

#[derive(Debug, Clone)]
pub struct ToolContext {
    pub call_id: String,
    pub tool_name: String,
    pub cancel: CancellationToken,
    pub updates: Option<ToolUpdateSender>,
    /// Nesting depth of this call: 0 for model-issued calls, incremented for
    /// each host-invoked nested tool call.
    pub nested_depth: usize,
}

impl ToolContext {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }

    /// Emit a progress update for this call; returns false when no update
    /// channel is attached or the receiver has been dropped.
    pub fn emit_update(&self, update: serde_json::Value) -> bool {
        self.updates
            .as_ref()
            .is_some_and(|sender| sender.send(update))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

impl From<&ToolSpec> for ToolDefinition {
    fn from(spec: &ToolSpec) -> Self {
        Self {
            name: spec.name.clone(),
            description: spec.description.clone(),
            parameters: spec.parameters.clone(),
        }
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;

    fn description(&self) -> &str;

    /// JSON Schema for the tool's arguments.
    fn parameters(&self) -> serde_json::Value;

    fn timeout(&self) -> Option<Duration> {
        None
    }

    fn execution_mode(&self) -> ExecutionMode {
        ExecutionMode::Parallel
    }

    /// Visibility scope for this tool; hosts hide `Main` tools from child
    /// agents. Deliberately not part of the model-visible definition.
    fn scope(&self) -> ToolScope {
        ToolScope::All
    }

    /// Model-facing exposure tier. See [`ToolExposure`] for the contract.
    fn exposure(&self) -> ToolExposure {
        ToolExposure::Direct
    }

    /// Optional namespace for grouping related tools (search and loadouts).
    fn namespace(&self) -> Option<&str> {
        None
    }

    /// Whether the tool starts active without group, search, or loadout
    /// activation. Deferred and Hidden tools default to inactive.
    fn default_active(&self) -> bool {
        !matches!(
            self.exposure(),
            ToolExposure::Deferred | ToolExposure::Hidden
        )
    }

    /// Declarative hints for hosts and UI; never sent to providers.
    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations::default()
    }

    /// Policy hint for whether older non-error, non-media results from this
    /// tool may be microcompacted. Never sent to providers.
    fn result_compactability(&self) -> ResultCompactability {
        ResultCompactability::Default
    }

    /// Whether the tool only observes state. Permission policies use this to
    /// distinguish read-only calls from mutating ones.
    fn is_read_only(&self) -> bool {
        false
    }

    /// Whether concurrent calls to this tool are safe. Tools with shared
    /// mutable state must opt out.
    fn is_concurrency_safe(&self) -> bool {
        true
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name().to_string(),
            description: self.description().to_string(),
            parameters: self.parameters(),
            timeout: self.timeout(),
            execution_mode: self.execution_mode(),
            exposure: self.exposure(),
            namespace: self.namespace().map(str::to_string),
            default_active: self.default_active(),
            annotations: self.annotations(),
            result_compactability: self.result_compactability(),
        }
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult;
}

// The error side is the ready-made ToolResult a tool returns unchanged; boxing
// it would only complicate every `?` site in tool implementations.
#[allow(clippy::result_large_err)]
pub fn parse_tool_args<T: serde::de::DeserializeOwned>(
    args: serde_json::Value,
) -> Result<T, ToolResult> {
    serde_json::from_value(args).map_err(|e| {
        ToolResult::error_kind(ErrorKind::InvalidRequest, format!("invalid arguments: {e}"))
    })
}

pub fn schema_for<T: JsonSchema>() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(T)).expect("schema serializes to JSON")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_origin_roundtrips_display_from_str_and_serde() {
        let origin = ToolOrigin::custom("voice");
        assert_eq!(origin, ToolOrigin::Custom("voice".to_string()));
        assert_eq!(origin.to_string(), "custom:voice");
        assert_eq!(ToolOrigin::from_str("custom:voice"), Ok(origin.clone()));

        let json = serde_json::to_value(&origin).unwrap();
        assert_eq!(json, serde_json::json!("custom:voice"));
        let decoded: ToolOrigin = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, origin);

        let namespaced = ToolOrigin::custom("voice:asr");
        assert_eq!(namespaced.to_string(), "custom:voice:asr");
        assert_eq!(ToolOrigin::from_str("custom:voice:asr"), Ok(namespaced));
    }

    #[test]
    fn empty_or_bare_custom_origin_is_rejected() {
        for raw in ["custom", "custom:"] {
            assert!(raw.parse::<ToolOrigin>().is_err(), "must reject {raw:?}");
            assert!(
                serde_json::from_value::<ToolOrigin>(serde_json::json!(raw)).is_err(),
                "serde must reject {raw:?}"
            );
        }
    }

    #[test]
    fn is_builtin_matches_only_builtin_variant() {
        assert!(ToolOrigin::Builtin.is_builtin());
        assert!(!ToolOrigin::extension("ext").is_builtin());
        assert!(!ToolOrigin::package("pkg").is_builtin());
        assert!(!ToolOrigin::mcp("server").is_builtin());
        assert!(!ToolOrigin::custom("voice").is_builtin());
        assert!(!ToolOrigin::custom("builtin").is_builtin());
    }

    #[test]
    fn tool_annotations_workdir_arg_serde_roundtrip() {
        let empty = ToolAnnotations::default();
        let json = serde_json::to_value(&empty).unwrap();
        assert!(json.get("workdir_arg").is_none());

        let with_workdir = ToolAnnotations::default()
            .with_shell_command_arg("command")
            .with_workdir_arg("workdir");
        let encoded = serde_json::to_value(&with_workdir).unwrap();
        assert_eq!(encoded["workdir_arg"], serde_json::json!("workdir"));
        let decoded: ToolAnnotations = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, with_workdir);
    }

    #[test]
    fn result_compactability_serde_roundtrip() {
        for (variant, wire) in [
            (ResultCompactability::Default, "default"),
            (ResultCompactability::Compactable, "compactable"),
            (ResultCompactability::Protected, "protected"),
        ] {
            let encoded = serde_json::to_value(variant).unwrap();
            assert_eq!(encoded, serde_json::json!(wire));
            let decoded: ResultCompactability = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, variant);
        }
        assert_eq!(
            ResultCompactability::default(),
            ResultCompactability::Default
        );
    }

    #[test]
    fn tool_spec_result_compactability_resolves_annotations_and_overrides() {
        let base = ToolSpec {
            name: "sample".to_string(),
            description: "sample tool".to_string(),
            parameters: serde_json::json!({"type": "object"}),
            timeout: None,
            execution_mode: ExecutionMode::Parallel,
            exposure: ToolExposure::Direct,
            namespace: None,
            default_active: true,
            annotations: ToolAnnotations::default(),
            result_compactability: ResultCompactability::Default,
        };
        assert!(!base.is_result_compactable());

        let read_only = ToolSpec {
            annotations: ToolAnnotations {
                read_only_hint: true,
                ..ToolAnnotations::default()
            },
            ..base.clone()
        };
        assert!(read_only.is_result_compactable());

        let explicit_compactable = base
            .clone()
            .with_result_compactability(ResultCompactability::Compactable);
        assert!(explicit_compactable.is_result_compactable());

        let explicit_protected = read_only
            .clone()
            .with_result_compactability(ResultCompactability::Protected);
        assert!(!explicit_protected.is_result_compactable());

        let def = ToolDefinition::from(&explicit_compactable);
        let def_json = serde_json::to_value(&def).unwrap();
        assert!(def_json.get("result_compactability").is_none());
        assert!(def_json.get("annotations").is_none());
    }
}
