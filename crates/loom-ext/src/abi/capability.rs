//! Pure capability tokens, host capability sets, and per-extension grants.
//!
//! Tokens use the form `category:value` with a non-empty category and value;
//! matching is case-sensitive. A [`CapabilityGrant`] contains only the tokens
//! an extension declared in its manifest and the host confirmed it supports.

use std::fmt;

use loom_core::{ErrorKind, HookPoint, LoomError, MiddlewarePoint};
use serde::{Deserialize, Deserializer, Serialize};

use crate::abi::manifest::AbiManifest;
pub use crate::abi::scope::validate_capability_token;

/// Capability required to append session entries (`append_entry`).
pub const SESSION_WRITE: &str = "session:write";
/// Capability required to subscribe an event handler with `on`.
pub const EVENT_SUBSCRIBE: &str = "event:subscribe";
/// Capability required to register a tool.
pub const TOOL_REGISTER: &str = "tool:register";
/// Capability required to execute a tool through the host nested-tool path.
pub const TOOL_EXECUTE: &str = "tool:execute";
/// Capability required to register a slash-style command.
pub const COMMAND_REGISTER: &str = "command:register";
/// Capability required to register a model provider.
pub const PROVIDER_REGISTER: &str = "provider:register";
/// Capability required to register a core hook.
pub const HOOK_REGISTER: &str = "hook:register";
/// Capability required to register core middleware.
pub const MIDDLEWARE_REGISTER: &str = "middleware:register";
/// Capability reserved for resource registrations.
pub const RESOURCE_REGISTER: &str = "resource:register";
/// Capability required to register a skill.
pub const SKILL_REGISTER: &str = "skill:register";
/// Capability required to register a prompt template.
pub const TEMPLATE_REGISTER: &str = "template:register";
/// Capability required to register a theme.
pub const THEME_REGISTER: &str = "theme:register";
/// Capability required to register a subagent definition.
pub const SUBAGENT_REGISTER: &str = "subagent:register";
/// Capability required to show, update, close, or wait on extension custom UI.
pub const UI_REQUEST: &str = "ui:request";
/// Capability required to declare optional sandboxed `ui://` UI resources.
pub const UI_RESOURCE: &str = "ui:resource";
/// Capability required to request host-admitted runtime input turns.
pub const TURN_REQUEST: &str = "turn:request";
/// Capability required to read session entries and projected messages.
pub const SESSION_READ: &str = "session:read";
/// Capability required to submit or cancel auxiliary model completion jobs.
pub const MODEL_CALL: &str = "model:call";
/// Capability required to append durable extension state entries.
pub const STATE_WRITE: &str = "state:write";
/// Capability required to invoke guarded host session operations.
pub const SESSION_CONTROL: &str = "session:control";
/// Capability required to read package cache entries.
pub const CACHE_READ: &str = "cache:read";
/// Capability required to write or delete package cache entries.
pub const CACHE_WRITE: &str = "cache:write";
/// Capability required to publish inter-extension bus events.
pub const EVENT_PUBLISH: &str = "event:publish";
/// Capability required to drain pending inter-extension bus deliveries.
pub const BUS_DRAIN: &str = "bus:drain";
/// Capability required to submit auxiliary model completion jobs.
pub const JOBS_SUBMIT: &str = "jobs:submit";
/// Capability required to cancel auxiliary model completion jobs.
pub const JOBS_CANCEL: &str = "jobs:cancel";
/// Capability required to read auxiliary model completion jobs.
pub const JOBS_READ: &str = "jobs:read";
/// Capability required to read input admission receipts.
pub const TURN_READ: &str = "turn:read";
/// Capability required to register or remove extension UI descriptors.
pub const UI_DESCRIPTOR: &str = "ui:descriptor";
/// Data-plane capability covering hooks/middleware that receive session content.
pub const CONTEXT_READ: &str = "context:read";
/// Data-plane capability covering prompt assembly and context injection hooks.
pub const PROMPT_MODIFY: &str = "prompt:modify";
/// Data-plane capability covering `model.request` interception.
///
/// Intentionally excluded from [`STANDARD_CAPABILITIES`] so hosts must grant
/// it explicitly (including for bundled extensions).
pub const MODEL_REQUEST: &str = "model:request";
/// Data-plane capability covering `tool.before` / `tool.after` interception.
pub const TOOL_INTERCEPT: &str = "tool:intercept";
/// Capability required to control subagent lifecycle (`spawn`, `stop`, `list`, etc.).
pub const SUBAGENT_CONTROL: &str = "subagent:control";
/// Capability required to read shared collaboration boards.
pub const BOARD_READ: &str = "board:read";
/// Capability required to post or mutate shared collaboration boards.
pub const BOARD_WRITE: &str = "board:write";
/// Capability required to schedule, reset, list, or cancel host timers.
pub const TIMER_SCHEDULE: &str = "timer:schedule";
/// Capability required to read named milestone artifacts.
pub const ARTIFACTS_READ: &str = "artifacts:read";
/// Capability required to publish named milestone artifacts.
pub const ARTIFACTS_WRITE: &str = "artifacts:write";
/// Capability required to initiate orchestrator successor session handoff.
pub const SESSION_HANDOFF: &str = "session:handoff";
/// Capability required to register an extension compaction handler.
pub const COMPACTION_REGISTER: &str = "compaction:register";
/// Capability required to read background task metadata and output.
pub const TASKS_READ: &str = "tasks:read";
/// Capability required to stop or send input to background tasks.
pub const TASKS_WRITE: &str = "tasks:write";
/// Capability required to inspect the active tool catalog and metadata.
pub const TOOLS_READ: &str = "tools:read";
/// Capability required to narrow or tune session tool declarations.
pub const TOOLS_CONTROL: &str = "tools:control";
/// Capability required to inspect active model, thinking level, context usage, and catalog.
pub const MODEL_READ: &str = "model:read";
/// Capability required to switch the active model or thinking level.
pub const MODEL_CONTROL: &str = "model:control";
/// Capability required to contribute declarative input admission predicates.
pub const INPUT_ADMIT: &str = "input:admit";
/// Capability required to contribute declarative MCP server definitions.
///
/// Intentionally excluded from [`STANDARD_CAPABILITIES`] because stdio MCP
/// servers spawn subprocesses; hosts must grant it explicitly and package
/// install/upgrade consent treats it as a privileged grant.
pub const MCP_REGISTER: &str = "mcp:register";

/// Returns the data-plane capability required to register a hook on `point`,
/// or `None` when `HOOK_REGISTER` alone suffices.
pub const fn required_data_plane_capability(point: HookPoint) -> Option<&'static str> {
    match point {
        HookPoint::ContextTransform
        | HookPoint::ModelConvert
        | HookPoint::ModelResponse
        | HookPoint::CompactBefore
        | HookPoint::CompactSummary
        | HookPoint::InputTransform
        | HookPoint::InputClaim
        | HookPoint::TurnEnd => Some(CONTEXT_READ),
        HookPoint::PromptAssemble | HookPoint::ContextInject => Some(PROMPT_MODIFY),
        HookPoint::ModelRequest => Some(MODEL_REQUEST),
        HookPoint::ToolBefore | HookPoint::ToolAfter | HookPoint::ToolLoadout => {
            Some(TOOL_INTERCEPT)
        }
        _ => None,
    }
}

/// Returns the data-plane capability required to register a middleware
/// intercepting `point`.
pub const fn required_middleware_capability(point: MiddlewarePoint) -> &'static str {
    match point {
        MiddlewarePoint::ModelCall => MODEL_REQUEST,
        MiddlewarePoint::ToolCall => TOOL_INTERCEPT,
        MiddlewarePoint::Compaction | MiddlewarePoint::SystemPrompt => CONTEXT_READ,
    }
}

/// Operation tokens the host supports out of the box. They still must be
/// listed in a manifest's `requires` to enter that extension's grant.
///
/// Note: [`MODEL_REQUEST`] is intentionally omitted so it is never granted by
/// default.
pub const STANDARD_CAPABILITIES: &[&str] = &[
    SESSION_WRITE,
    SESSION_READ,
    STATE_WRITE,
    TURN_REQUEST,
    MODEL_CALL,
    EVENT_SUBSCRIBE,
    EVENT_PUBLISH,
    SESSION_CONTROL,
    CACHE_READ,
    CACHE_WRITE,
    TOOL_REGISTER,
    TOOL_EXECUTE,
    COMMAND_REGISTER,
    PROVIDER_REGISTER,
    HOOK_REGISTER,
    MIDDLEWARE_REGISTER,
    RESOURCE_REGISTER,
    SKILL_REGISTER,
    TEMPLATE_REGISTER,
    THEME_REGISTER,
    SUBAGENT_REGISTER,
    UI_REQUEST,
    UI_RESOURCE,
    CONTEXT_READ,
    PROMPT_MODIFY,
    TOOL_INTERCEPT,
    SUBAGENT_CONTROL,
    BOARD_READ,
    BOARD_WRITE,
    TIMER_SCHEDULE,
    ARTIFACTS_READ,
    ARTIFACTS_WRITE,
    SESSION_HANDOFF,
    COMPACTION_REGISTER,
    TASKS_READ,
    TASKS_WRITE,
    TOOLS_READ,
    TOOLS_CONTROL,
    MODEL_READ,
    MODEL_CONTROL,
    INPUT_ADMIT,
];

/// Ordered, deduplicated set of validated capability tokens.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct CapabilitySet {
    tokens: Vec<String>,
}

impl CapabilitySet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_tokens<I, S>(tokens: I) -> Result<Self, LoomError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut set = Self::new();
        for token in tokens {
            set.insert(token.as_ref())?;
        }
        Ok(set)
    }

    /// Inserts a token, keeping first-insertion order. Returns `true` when the
    /// token was new.
    pub fn insert(&mut self, token: &str) -> Result<bool, LoomError> {
        validate_capability_token(token)?;
        if self.contains(token) {
            return Ok(false);
        }
        self.tokens.push(token.to_string());
        Ok(true)
    }

    pub fn contains(&self, token: &str) -> bool {
        self.tokens.iter().any(|existing| existing == token)
    }

    pub fn as_slice(&self) -> &[String] {
        &self.tokens
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> {
        self.tokens.iter().map(String::as_str)
    }

    pub fn len(&self) -> usize {
        self.tokens.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }
}

impl<'de> Deserialize<'de> for CapabilitySet {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let tokens = Vec::<String>::deserialize(deserializer)?;
        Self::from_tokens(tokens).map_err(serde::de::Error::custom)
    }
}

impl fmt::Display for CapabilitySet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (index, token) in self.tokens.iter().enumerate() {
            if index > 0 {
                f.write_str(", ")?;
            }
            f.write_str(token)?;
        }
        Ok(())
    }
}

/// Capabilities supported by the host. Standard operation tokens are included
/// by default; compatibility builders add existing `mode:*`, `skill:*`,
/// `feature:*`, and `tool:*` kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCapabilities {
    tokens: CapabilitySet,
}

impl Default for HostCapabilities {
    fn default() -> Self {
        Self::new()
    }
}

impl HostCapabilities {
    /// Host capabilities including all standard operation tokens.
    pub fn new() -> Self {
        Self::standard()
    }

    pub fn standard() -> Self {
        let mut tokens = CapabilitySet::new();
        for token in STANDARD_CAPABILITIES {
            let _ = tokens.insert(token);
        }
        Self { tokens }
    }

    pub fn from_set(tokens: CapabilitySet) -> Self {
        Self { tokens }
    }

    /// Adds an arbitrary capability token. Malformed tokens are ignored and
    /// therefore never supported (fail-closed).
    pub fn with_capability(mut self, token: impl AsRef<str>) -> Self {
        let _ = self.tokens.insert(token.as_ref());
        self
    }

    pub fn with_capabilities<I, S>(mut self, tokens: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for token in tokens {
            let _ = self.tokens.insert(token.as_ref());
        }
        self
    }

    pub fn with_modes<I, S>(self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.with_kind("mode", values)
    }

    pub fn with_skills<I, S>(self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.with_kind("skill", values)
    }

    pub fn with_features<I, S>(self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.with_kind("feature", values)
    }

    pub fn with_tools<I, S>(self, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.with_kind("tool", values)
    }

    fn with_kind<I, S>(mut self, category: &str, values: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for value in values {
            let token = format!("{category}:{}", value.into());
            let _ = self.tokens.insert(&token);
        }
        self
    }

    /// Malformed tokens are never supported.
    pub fn supports(&self, token: &str) -> bool {
        validate_capability_token(token).is_ok() && self.tokens.contains(token)
    }

    pub fn tokens(&self) -> &CapabilitySet {
        &self.tokens
    }
}

/// Capabilities granted to one loaded extension instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct CapabilityGrant {
    tokens: CapabilitySet,
}

impl CapabilityGrant {
    /// Builds a grant from required tokens, failing closed on the first token
    /// the host does not support.
    pub fn from_requirements<I, S>(
        requirements: I,
        host: &HostCapabilities,
    ) -> Result<Self, LoomError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let tokens = CapabilitySet::from_tokens(requirements)?;
        for token in tokens.iter() {
            if !host.supports(token) {
                return Err(LoomError::config(format!("missing requirement: {token}")));
            }
        }
        Ok(Self { tokens })
    }

    /// Builds a grant from an [`AbiManifest`]'s required capability tokens,
    /// failing closed on the first token the host does not support.
    pub fn from_abi_manifest(
        manifest: &AbiManifest,
        host: &HostCapabilities,
    ) -> Result<Self, LoomError> {
        Self::from_requirements(manifest.requires.iter().map(String::as_str), host).map_err(
            |error| {
                if error.message.starts_with("missing requirement:") {
                    LoomError::config(format!("extension `{}`: {}", manifest.name, error.message))
                } else {
                    error
                }
            },
        )
    }

    pub fn contains(&self, token: &str) -> bool {
        self.tokens.contains(token)
    }

    /// Call-time check. Missing capabilities are permission errors.
    pub fn require(&self, token: &str) -> Result<(), LoomError> {
        if self.contains(token) {
            Ok(())
        } else {
            Err(LoomError::new(
                ErrorKind::Permission,
                format!("missing capability: {token}"),
            ))
        }
    }

    pub fn tokens(&self) -> &CapabilitySet {
        &self.tokens
    }

    pub fn is_empty(&self) -> bool {
        self.tokens.is_empty()
    }
}
