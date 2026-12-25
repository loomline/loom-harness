//! Bidirectional JSON-RPC 2.0 wire types for [`RpcRuntimeAdapter`](crate::adapter::RpcRuntimeAdapter).

use std::collections::{BTreeMap, BTreeSet};

use loom_core::{ErrorKind, ErrorPhase, LoomError};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiExecutionView, COMMAND_REGISTER, CallLease,
    CommandOutputMode, EVENT_SUBSCRIBE, HOOK_REGISTER, MIDDLEWARE_REGISTER, RichCommandSpec,
    ServiceError, TOOL_REGISTER,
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
    "before_tool_call",
    "after_tool_call",
    "on_system_prompt",
    "transform_context",
    "before_provider_request",
    "model_select",
    "tool_loadout",
    "provider_headers",
    "on_turn_end",
    "resource_discovery",
];

/// Middleware around-points supported over the bidirectional RPC bridge.
///
/// `compaction` and `system_prompt` remain in-process Rust host middleware.
pub const SUPPORTED_RPC_MIDDLEWARE_POINTS: &[&str] = &["model_call", "tool_call"];

/// Parameters sent in the host -> plugin `initialize` request for ABI adapters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AbiInitializeParams {
    pub protocol_version: u32,
    pub api_version: u32,
    pub extension_id: String,
    pub generation: u64,
    pub capabilities: Vec<String>,
    pub config: Value,
    pub workspace: String,
    pub scope: AbiExecutionScope,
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
}

impl AbiCommandDescriptor {
    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("command descriptor `name` must not be empty".to_string());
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

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.id().trim().is_empty() {
            return Err("middleware descriptor `id` must not be empty".to_string());
        }
        for point in self.points() {
            if !SUPPORTED_RPC_MIDDLEWARE_POINTS.contains(&point.as_str()) {
                return Err(format!(
                    "unsupported RPC middleware point `{point}` (supported: model_call, tool_call)"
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
        if self.method.trim().is_empty() {
            return Err("rpc_method descriptor `method` must not be empty".to_string());
        }
        Ok(())
    }
}

/// Result returned by a plugin from the ABI `initialize` request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AbiInitializeResult {
    pub tools: Vec<ToolDescriptor>,
    pub commands: Vec<AbiCommandDescriptor>,
    pub events: Vec<String>,
    pub hooks: Vec<String>,
    pub middlewares: Vec<MiddlewareDescriptor>,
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
    pub(crate) fn validate(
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
            if !SUPPORTED_RPC_HOOKS.contains(&hook.as_str()) {
                return Err(invalid_init(
                    extension_id,
                    format!("unsupported RPC hook `{hook}`"),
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
        if !self.commands.is_empty() && !granted.contains(COMMAND_REGISTER) {
            return Err(missing_cap(extension_id, COMMAND_REGISTER));
        }
        if !self.hooks.is_empty() && !granted.contains(HOOK_REGISTER) {
            return Err(missing_cap(extension_id, HOOK_REGISTER));
        }
        if !self.middlewares.is_empty() && !granted.contains(MIDDLEWARE_REGISTER) {
            return Err(missing_cap(extension_id, MIDDLEWARE_REGISTER));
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
    /// Optional opaque call lease token issued by the host for this callback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_lease: Option<CallLease>,
    /// Optional call id used to correlate this callback with an in-flight
    /// host -> plugin call's authoritative scope.
    #[serde(default)]
    pub call_id: Option<String>,
    /// Ignored by the host for authorization; authoritative scope always comes
    /// from the host's active scope tracker or validated call lease.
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

/// Host -> plugin `hook/call` parameters.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HookCallParams {
    #[serde(default)]
    pub call_id: String,
    pub hook: String,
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
