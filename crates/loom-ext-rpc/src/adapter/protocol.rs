//! Bidirectional JSON-RPC 2.0 wire types for [`RpcRuntimeAdapter`](crate::adapter::RpcRuntimeAdapter).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use loom_core::{ErrorKind, ErrorPhase, HookRegistration, LoomError, MiddlewarePoint};
use loom_ext::abi::{
    ABI_API_VERSION, ALL_MIDDLEWARE_POINTS, AbiExecutionScope, AbiExecutionView, COMMAND_REGISTER,
    COMPACTION_REGISTER, CallLease, CommandOutputMode, EVENT_SUBSCRIBE, HOOK_REGISTER,
    MCP_REGISTER, MIDDLEWARE_REGISTER, PROMPT_MODIFY, PROVIDER_REGISTER, PromptSectionContribution,
    RichCommandSpec, SUBAGENT_REGISTER, ServiceError, TOOL_REGISTER, ToolGroupContribution,
    required_middleware_capability,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::adapter::resources::check_resource_capability;
pub use crate::adapter::resources::{
    MAX_RPC_VIRTUAL_RESOURCE_BYTES, MAX_RPC_VIRTUAL_RESOURCE_ENTRIES, RpcResourceKind,
    RpcResourceSpec,
};
use crate::protocol::{
    CANCELLED_ERROR_CODE, RPC_PROTOCOL_VERSION, RpcErrorObject, ToolDescriptor, error_codes,
};

/// Hook names supported over the bidirectional RPC bridge.
pub const SUPPORTED_RPC_HOOKS: &[&str] = &[
    "transform_input",
    "claim_input",
    "transform_context",
    "request_context",
    "convert_to_llm",
    "before_provider_request",
    "after_provider_response",
    "before_tool_call",
    "after_tool_call",
    "on_turn_end",
    "before_settle",
    "compact_before",
    "compact_summary",
    "tool_loadout",
    "on_system_prompt",
    "model_select",
    "thinking_select",
    "provider_headers",
    "on_event",
    "resource_discovery",
];

/// Middleware around-points supported over the bidirectional RPC bridge.
pub const SUPPORTED_RPC_MIDDLEWARE_POINTS: &[&str] =
    &["model_call", "tool_call", "compaction", "system_prompt"];

/// Hook declaration accepted either as a bare point name or an object carrying
/// per-handler registration metadata (`stage`, `once`, `timeout_ms`, `handler_id`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcHookDescriptor {
    Name(String),
    Object {
        #[serde(alias = "name")]
        point: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        handler_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stage: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        once: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timeout_ms: Option<u64>,
    },
}

impl RpcHookDescriptor {
    pub fn point_name(&self) -> &str {
        match self {
            Self::Name(name) => name.as_str(),
            Self::Object { point, .. } => point.as_str(),
        }
    }

    pub fn handler_id(&self) -> Option<&str> {
        match self {
            Self::Name(_) => None,
            Self::Object { handler_id, .. } => handler_id.as_deref(),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        let point = self.point_name();
        if !SUPPORTED_RPC_HOOKS.contains(&point) {
            return Err(format!("unsupported RPC hook `{point}`"));
        }
        if let Self::Object {
            timeout_ms: Some(0),
            ..
        } = self
        {
            return Err(format!("RPC hook `{point}` timeout_ms must be > 0"));
        }
        if let Self::Object {
            handler_id: Some(id),
            ..
        } = self
            && id.trim().is_empty()
        {
            return Err(format!("RPC hook `{point}` handler_id must not be empty"));
        }
        Ok(())
    }

    pub(crate) fn to_registration(&self, extension_id: &str, index: usize) -> HookRegistration {
        let default_name = match self.handler_id() {
            Some(id) => id.to_string(),
            None => format!("{extension_id}:{}:{index}", self.point_name()),
        };
        let mut reg = HookRegistration::new(default_name);
        if let Self::Object {
            stage,
            once,
            timeout_ms,
            ..
        } = self
        {
            if let Some(stage) = stage {
                reg.stage = *stage;
            }
            if let Some(once) = once {
                reg.once = *once;
            }
            if let Some(ms) = timeout_ms {
                reg.timeout = Some(Duration::from_millis(*ms));
            }
        }
        reg
    }
}

/// Model provider descriptor advertised by an RPC extension in `initialize`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RpcProviderDescriptor {
    pub name: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub catalog_models: Vec<Value>,
}

impl RpcProviderDescriptor {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("provider descriptor `name` must not be empty".to_string());
        }
        Ok(())
    }
}

/// Parameters sent in the host -> plugin `initialize` request for ABI adapters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiInitializeParams {
    pub protocol_version: u32,
    pub api_version: u32,
    pub extension_id: String,
    pub generation: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    pub capabilities: Vec<String>,
    pub config: Value,
    pub workspace: String,
    pub scope: AbiExecutionScope,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    #[serde(default)]
    pub preview: bool,
}

/// Command descriptor accepted in `initialize` results. Supports both the
/// legacy `{ name, description }` shape and rich ABI fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AbiCommandDescriptor {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub argument_hint: Option<String>,
    #[serde(default)]
    pub output_mode: CommandOutputMode,
    #[serde(default)]
    pub action: Option<String>,
    #[serde(default)]
    pub hidden: bool,
    #[serde(default)]
    pub overrides_local: bool,
    #[serde(default)]
    pub has_completions: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keybinding_hint: Option<loom_ext::KeybindingHint>,
}

impl AbiCommandDescriptor {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() || self.name.starts_with('/') {
            return Err(format!(
                "command descriptor `name` `{}` must be non-empty without a leading `/`",
                self.name
            ));
        }
        Ok(())
    }

    pub(crate) fn to_rich_spec(&self) -> RichCommandSpec {
        RichCommandSpec {
            name: self.name.clone(),
            description: self.description.clone().filter(|d| !d.is_empty()),
            argument_hint: self.argument_hint.clone(),
            output_mode: self.output_mode,
            action: self.action.clone(),
            hidden: self.hidden,
            overrides_local: self.overrides_local,
            has_completions: self.has_completions,
            keybinding_hint: self.keybinding_hint.clone(),
        }
    }
}

/// Middleware declaration accepted either as a bare id string or an object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MiddlewareDescriptor {
    Name(String),
    Object {
        id: String,
        #[serde(default)]
        points: Vec<String>,
    },
}

impl MiddlewareDescriptor {
    pub fn id(&self) -> &str {
        match self {
            Self::Name(id) | Self::Object { id, .. } => id.as_str(),
        }
    }

    pub fn points(&self) -> &[String] {
        match self {
            Self::Name(_) => &[],
            Self::Object { points, .. } => points.as_slice(),
        }
    }

    /// Resolves declared middleware points, defaulting to all four points when
    /// none were listed (fail-closed for capability checks and wrapping).
    pub fn resolved_points(&self) -> BTreeSet<MiddlewarePoint> {
        if self.points().is_empty() {
            return ALL_MIDDLEWARE_POINTS.iter().copied().collect();
        }
        self.points()
            .iter()
            .filter_map(|p| match p.as_str() {
                "model_call" => Some(MiddlewarePoint::ModelCall),
                "tool_call" => Some(MiddlewarePoint::ToolCall),
                "compaction" => Some(MiddlewarePoint::Compaction),
                "system_prompt" => Some(MiddlewarePoint::SystemPrompt),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.id().trim().is_empty() {
            return Err("middleware descriptor `id` must not be empty".to_string());
        }
        for point in self.points() {
            if !SUPPORTED_RPC_MIDDLEWARE_POINTS.contains(&point.as_str()) {
                return Err(format!(
                    "unsupported RPC middleware point `{point}` (supported: model_call, tool_call, compaction, system_prompt)"
                ));
            }
        }
        Ok(())
    }
}

/// Namespaced RPC method exposed by the extension (`ext/<id>/<method>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcMethodDescriptor {
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_capability: Option<String>,
}

impl RpcMethodDescriptor {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.method.trim().is_empty() || self.method.contains('/') {
            return Err(format!(
                "rpc_method descriptor `method` `{}` must be non-empty and must not contain `/`",
                self.method
            ));
        }
        Ok(())
    }
}

/// Declarative MCP server specification advertised by an RPC extension in `initialize`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcMcpServerSpec {
    pub name: String,
    pub config: Value,
}

impl RpcMcpServerSpec {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("mcp_server descriptor `name` must not be empty".to_string());
        }
        if !self.config.is_object() {
            return Err(format!(
                "mcp_server `{}` `config` must be a JSON object",
                self.name
            ));
        }
        Ok(())
    }

    pub(crate) fn into_contribution(self) -> loom_ext::abi::McpServerContribution {
        loom_ext::abi::McpServerContribution::new(self.name, self.config)
    }
}

/// Custom point subscription descriptor accepted as either a bare point name
/// or an object carrying stage/once/timeout metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RpcCustomPointDescriptor {
    Name(String),
    Object {
        point: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        handler_id: Option<String>,
        #[serde(default)]
        stage: Option<i32>,
        #[serde(default)]
        once: bool,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
}

impl RpcCustomPointDescriptor {
    pub(crate) fn point_name(&self) -> &str {
        match self {
            Self::Name(point) => point,
            Self::Object { point, .. } => point,
        }
    }

    pub(crate) fn handler_id(&self) -> Option<&str> {
        match self {
            Self::Name(_) => None,
            Self::Object { handler_id, .. } => handler_id.as_deref(),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        let point = self.point_name();
        if point.trim().is_empty() || point.trim() != point {
            return Err(
                "custom point descriptor `point` must be non-empty without surrounding whitespace"
                    .to_string(),
            );
        }
        if loom_ext::abi::is_reserved_point_name(point) {
            return Err(format!(
                "custom point `{point}` collides with a reserved built-in hook or lifecycle event"
            ));
        }
        if let Self::Object {
            timeout_ms: Some(0),
            ..
        } = self
        {
            return Err(format!(
                "custom point `{point}` `timeout_ms` must be greater than 0"
            ));
        }
        Ok(())
    }

    pub(crate) fn to_registration(
        &self,
        extension_id: &str,
        index: usize,
    ) -> loom_core::HookRegistration {
        match self {
            Self::Name(point) => loom_core::HookRegistration::new(format!(
                "{extension_id}:custom_point:{point}:{index}"
            )),
            Self::Object {
                point,
                name,
                handler_id,
                stage,
                once,
                timeout_ms,
            } => loom_core::HookRegistration {
                name: handler_id
                    .clone()
                    .or_else(|| name.clone())
                    .unwrap_or_else(|| format!("{extension_id}:custom_point:{point}:{index}")),
                stage: stage.unwrap_or(0),
                once: *once,
                timeout: timeout_ms.map(std::time::Duration::from_millis),
                scope: None,
                point: None,
                target: loom_core::HookDispatchTarget::Any,
            },
        }
    }
}

/// Result returned by a plugin from the ABI `initialize` request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AbiInitializeResult {
    pub tools: Vec<ToolDescriptor>,
    pub tool_groups: Vec<ToolGroupContribution>,
    pub prompt_sections: Vec<PromptSectionContribution>,
    pub mcp_servers: Vec<RpcMcpServerSpec>,
    pub commands: Vec<AbiCommandDescriptor>,
    pub events: Vec<String>,
    pub hooks: Vec<RpcHookDescriptor>,
    #[serde(default)]
    pub custom_points: Vec<RpcCustomPointDescriptor>,
    pub middlewares: Vec<MiddlewareDescriptor>,
    pub providers: Vec<RpcProviderDescriptor>,
    pub subagents: Vec<Value>,
    pub session_mutations: Vec<String>,
    pub compaction_handler: Option<bool>,
    pub resources: Vec<RpcResourceSpec>,
    pub bus_topics: Vec<String>,
    pub custom_slots: BTreeMap<String, Vec<Value>>,
    pub rpc_methods: Vec<RpcMethodDescriptor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub protocol_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_version: Option<u32>,
}

impl AbiInitializeResult {
    pub fn validate(
        &self,
        extension_id: &str,
        granted: &BTreeSet<String>,
    ) -> Result<(), LoomError> {
        if let Some(version) = self.protocol_version
            && version != RPC_PROTOCOL_VERSION
        {
            return Err(invalid_init(
                extension_id,
                format!(
                    "unsupported protocol version {version}; host requires {RPC_PROTOCOL_VERSION}"
                ),
            ));
        }
        if let Some(version) = self.api_version
            && version != ABI_API_VERSION
        {
            return Err(invalid_init(
                extension_id,
                format!("unsupported ABI api_version {version}; host requires {ABI_API_VERSION}"),
            ));
        }
        for tool in &self.tools {
            tool.validate()
                .map_err(|msg| invalid_init(extension_id, msg))?;
        }
        for command in &self.commands {
            command
                .validate()
                .map_err(|msg| invalid_init(extension_id, msg))?;
        }
        for hook in &self.hooks {
            hook.validate()
                .map_err(|msg| invalid_init(extension_id, msg))?;
        }
        for custom in &self.custom_points {
            custom
                .validate()
                .map_err(|msg| invalid_init(extension_id, msg))?;
        }
        if !self.custom_points.is_empty() && !granted.contains(HOOK_REGISTER) {
            return Err(missing_cap(extension_id, HOOK_REGISTER));
        }
        for provider in &self.providers {
            provider
                .validate()
                .map_err(|msg| invalid_init(extension_id, msg))?;
        }
        for subagent in &self.subagents {
            let valid = subagent
                .as_object()
                .and_then(|map| map.get("name"))
                .and_then(Value::as_str)
                .is_some_and(|name| !name.trim().is_empty());
            if !valid {
                return Err(invalid_init(
                    extension_id,
                    "subagent descriptor must be an object with non-empty `name`".to_string(),
                ));
            }
        }
        for mutation in &self.session_mutations {
            if !matches!(
                mutation.as_str(),
                "session_before_switch" | "session_before_fork" | "session_before_tree" | "*"
            ) {
                return Err(invalid_init(
                    extension_id,
                    format!("unsupported session mutation `{mutation}`"),
                ));
            }
        }
        for middleware in &self.middlewares {
            middleware
                .validate()
                .map_err(|msg| invalid_init(extension_id, msg))?;
        }
        for resource in &self.resources {
            resource
                .validate()
                .map_err(|msg| invalid_init(extension_id, msg))?;
        }
        for rpc_method in &self.rpc_methods {
            rpc_method
                .validate()
                .map_err(|msg| invalid_init(extension_id, msg))?;
        }
        for topic in &self.bus_topics {
            if topic.trim().is_empty() {
                return Err(invalid_init(
                    extension_id,
                    "bus topic must not be empty".to_string(),
                ));
            }
        }
        if !self.tools.is_empty() && !granted.contains(TOOL_REGISTER) {
            return Err(missing_cap(extension_id, TOOL_REGISTER));
        }
        if !self.tool_groups.is_empty() && !granted.contains(TOOL_REGISTER) {
            return Err(missing_cap(extension_id, TOOL_REGISTER));
        }
        for group in &self.tool_groups {
            if group.name.trim().is_empty() {
                return Err(invalid_init(
                    extension_id,
                    "tool group descriptor `name` must not be empty".to_string(),
                ));
            }
        }
        if !self.prompt_sections.is_empty() && !granted.contains(PROMPT_MODIFY) {
            return Err(missing_cap(extension_id, PROMPT_MODIFY));
        }
        for section in &self.prompt_sections {
            if section.id.trim().is_empty() {
                return Err(invalid_init(
                    extension_id,
                    "prompt section descriptor `id` must not be empty".to_string(),
                ));
            }
        }
        if !self.mcp_servers.is_empty() && !granted.contains(MCP_REGISTER) {
            return Err(missing_cap(extension_id, MCP_REGISTER));
        }
        for server in &self.mcp_servers {
            server
                .validate()
                .map_err(|msg| invalid_init(extension_id, msg))?;
        }
        if !self.commands.is_empty() && !granted.contains(COMMAND_REGISTER) {
            return Err(missing_cap(extension_id, COMMAND_REGISTER));
        }
        if !self.hooks.is_empty() && !granted.contains(HOOK_REGISTER) {
            return Err(missing_cap(extension_id, HOOK_REGISTER));
        }
        if !self.session_mutations.is_empty() && !granted.contains(HOOK_REGISTER) {
            return Err(missing_cap(extension_id, HOOK_REGISTER));
        }
        if !self.middlewares.is_empty() && !granted.contains(MIDDLEWARE_REGISTER) {
            return Err(missing_cap(extension_id, MIDDLEWARE_REGISTER));
        }
        for middleware in &self.middlewares {
            for point in middleware.resolved_points() {
                let required = required_middleware_capability(point);
                if !granted.contains(required) {
                    return Err(missing_cap(extension_id, required));
                }
            }
        }
        if !self.providers.is_empty() && !granted.contains(PROVIDER_REGISTER) {
            return Err(missing_cap(extension_id, PROVIDER_REGISTER));
        }
        if !self.subagents.is_empty() && !granted.contains(SUBAGENT_REGISTER) {
            return Err(missing_cap(extension_id, SUBAGENT_REGISTER));
        }
        if self.compaction_handler == Some(true) && !granted.contains(COMPACTION_REGISTER) {
            return Err(missing_cap(extension_id, COMPACTION_REGISTER));
        }
        if !self.events.is_empty() && !granted.contains(EVENT_SUBSCRIBE) {
            return Err(missing_cap(extension_id, EVENT_SUBSCRIBE));
        }
        for resource in &self.resources {
            check_resource_capability(extension_id, resource.kind, granted)?;
        }
        Ok(())
    }
}

fn invalid_init(extension_id: &str, message: String) -> LoomError {
    LoomError::new(
        ErrorKind::Upstream,
        format!("RPC extension `{extension_id}` returned an invalid initialize result: {message}"),
    )
    .with_phase(ErrorPhase::Protocol)
}

fn missing_cap(extension_id: &str, capability: &str) -> LoomError {
    LoomError::new(
        ErrorKind::Permission,
        format!("RPC extension `{extension_id}` missing capability: {capability}"),
    )
}

/// Parameters sent in plugin -> host `service/invoke` requests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ServiceInvokeParams {
    pub service: String,
    pub method: String,
    #[serde(default)]
    pub params: Value,
    /// Opaque call lease token issued by the host for this callback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    /// Wire call id correlating this callback with an in-flight
    /// host -> plugin call or notification.
    #[serde(default)]
    pub call_id: Option<String>,
    /// Ignored by the host for authorization; authoritative scope always comes
    /// from the active call matched by `call_lease` / `call_id`.
    #[serde(default)]
    pub scope: Option<Value>,
}

/// Maps a [`ServiceError`] into a structured JSON-RPC error object.
pub(crate) fn service_error_to_rpc(error: &ServiceError) -> RpcErrorObject {
    let code = match error {
        ServiceError::StaleGeneration { .. }
        | ServiceError::LeaseInvalid { .. }
        | ServiceError::CapabilityDenied { .. }
        | ServiceError::ScopeDenied { .. }
        | ServiceError::OwnershipViolation(_) => -32001,
        ServiceError::ServiceUnavailable { .. } | ServiceError::NotFound(_) => {
            error_codes::METHOD_NOT_FOUND
        }
        ServiceError::InvalidParams(_) => error_codes::INVALID_PARAMS,
        ServiceError::Cancelled => CANCELLED_ERROR_CODE,
        ServiceError::Internal(_) => error_codes::INTERNAL_ERROR,
    };
    RpcErrorObject {
        code,
        message: error.to_string(),
        data: serde_json::to_value(error).ok(),
    }
}

/// Host -> plugin `tool/call` parameters for the ABI adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiToolCallParams {
    pub call_id: String,
    pub name: String,
    #[serde(default)]
    pub args: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<AbiExecutionView>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume: Option<loom_core::ToolResumeContext>,
    pub scope: AbiExecutionScope,
}

/// Host -> plugin `command/call` parameters for the ABI adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiCommandCallParams {
    pub call_id: String,
    pub command: String,
    #[serde(default)]
    pub args: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<AbiExecutionView>,
    pub scope: AbiExecutionScope,
}

/// Host -> plugin `command/complete` parameters for the ABI adapter.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiCommandCompleteParams {
    pub call_id: String,
    pub command: String,
    #[serde(default)]
    pub prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    pub scope: AbiExecutionScope,
}

/// Host -> plugin `hook/call` parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookCallParams {
    #[serde(default)]
    pub call_id: String,
    pub hook: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handler_id: Option<String>,
    pub payload: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<AbiExecutionView>,
    pub scope: AbiExecutionScope,
}

/// Response returned from `hook/call` for decision hooks.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HookDecisionResponse {
    pub decision: String,
    pub reason: Option<String>,
    pub tool_name: Option<String>,
    pub arguments: Option<Value>,
    pub model: Option<String>,
    pub system: Option<String>,
    pub params: Option<Value>,
    pub messages: Option<Value>,
}

/// Host -> plugin `middleware/model_call` request payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MiddlewareModelCallParams {
    #[serde(default)]
    pub call_id: String,
    pub middleware_id: String,
    pub phase: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<AbiExecutionView>,
    pub scope: AbiExecutionScope,
}

/// Host -> plugin `middleware/tool_call` request payload (pre-call only).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MiddlewareToolCallParams {
    pub call_id: String,
    pub middleware_id: String,
    pub tool_call_id: String,
    pub tool_name: String,
    #[serde(default)]
    pub arguments: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<AbiExecutionView>,
    pub scope: AbiExecutionScope,
}

/// Plugin response for `middleware/model_call`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MiddlewareModelCallResponse {
    pub action: String,
    pub request: Option<Value>,
    pub message: Option<Value>,
    pub reason: Option<String>,
    pub wrap_response: bool,
}

/// Host -> plugin `middleware/compaction` request payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MiddlewareCompactionParams {
    pub call_id: String,
    pub middleware_id: String,
    pub messages: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<AbiExecutionView>,
    pub scope: AbiExecutionScope,
}

/// Host -> plugin `middleware/system_prompt` request payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MiddlewareSystemPromptParams {
    pub call_id: String,
    pub middleware_id: String,
    pub sections: Value,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<AbiExecutionView>,
    pub scope: AbiExecutionScope,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_method_and_command_validation_reject_slashes_and_custom_point_honors_handler_id() {
        let bad_method = RpcMethodDescriptor {
            method: "a/b".to_string(),
            required_capability: None,
        };
        assert!(bad_method.validate().is_err());

        let good_method = RpcMethodDescriptor {
            method: "ping".to_string(),
            required_capability: None,
        };
        assert!(good_method.validate().is_ok());

        let bad_cmd = AbiCommandDescriptor {
            name: "/help".to_string(),
            description: None,
            argument_hint: None,
            output_mode: CommandOutputMode::Display,
            action: None,
            hidden: false,
            overrides_local: false,
            has_completions: false,
            keybinding_hint: None,
        };
        assert!(bad_cmd.validate().is_err());

        let desc = RpcCustomPointDescriptor::Object {
            point: "voice.admit".to_string(),
            name: Some("fallback-name".to_string()),
            handler_id: Some("custom-handler-id".to_string()),
            stage: Some(5),
            once: true,
            timeout_ms: Some(120),
        };
        let reg = desc.to_registration("ext-a", 0);
        assert_eq!(reg.name, "custom-handler-id");
        assert_eq!(reg.stage, 5);
        assert!(reg.once);
        assert_eq!(reg.timeout, Some(Duration::from_millis(120)));
    }
}
