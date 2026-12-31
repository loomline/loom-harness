//! Shared serde wire decision and payload contracts across Rust, Lua, and RPC.
//!
//! All extension runtimes serialize and deserialize the same decision enums so
//! verdicts, tool gates, tool result actions, and middleware decisions remain
//! byte-identical across native, Lua, and out-of-process RPC execution.

use std::collections::BTreeMap;

use loom_core::{
    ContentBlock, ErrorKind, ErrorPhase, ExecutionMode, LoomError, Message, ModelParams,
    ModelRequest, ModelSelectionAction, ToolAnnotations, ToolCallPayload, ToolDefinition,
    ToolExposure, ToolLoadout, ToolOrigin, ToolResult, ToolSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use loom_core::{
    HookMatcher, InputClaimOutcome, MAX_BOUNDARY_ENTRIES_PER_BATCH, MAX_BOUNDARY_ENTRY_BYTES,
    PendingBoundaryEntry, StreamMode, ToolGate, ToolResultAction, TurnControl, TurnEndAction,
    Verdict, validate_boundary_entries,
};

pub use crate::abi::wire_codec::{
    CANONICAL_HOOK_NAMES, apply_tool_loadout_value, decode_and_apply_model_selection,
    decode_before_settle_reply, decode_compact_summary_reply, decode_input_claim_reply,
    decode_model_call_decision, decode_tool_call_decision, decode_turn_end_reply,
    decode_verdict_reply, encode_model_request, encode_tool_loadout, hook_points_for_name,
    parse_tool_loadout_patch, primary_hook_point_for_name,
};

use crate::abi::contribution::SessionMutationDecision;

/// Typed error payload exchanged over Lua/RPC wire boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireError {
    pub code: String,
    pub message: String,
    #[serde(default)]
    pub retryable: bool,
}

impl WireError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            retryable: false,
        }
    }

    pub fn with_retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }

    pub fn from_loom_error(error: &LoomError) -> Self {
        let code = serde_json::to_value(error.kind)
            .ok()
            .and_then(|v| v.as_str().map(str::to_string))
            .unwrap_or_else(|| "internal".to_string());
        Self {
            code,
            message: error.message.clone(),
            retryable: error.retryable,
        }
    }

    pub fn to_loom_error(&self, default_phase: ErrorPhase) -> LoomError {
        let kind = serde_json::from_value::<ErrorKind>(Value::String(self.code.clone()))
            .unwrap_or(ErrorKind::Internal);
        LoomError::new(kind, self.message.clone())
            .with_retryable(self.retryable)
            .with_phase(default_phase)
    }
}

/// Typed tool result payload exchanged when middleware short-circuits a tool call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireToolResult {
    #[serde(default)]
    pub content: Vec<ContentBlock>,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<WireError>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_output: Option<Value>,
}

impl WireToolResult {
    pub fn into_tool_result(self) -> ToolResult {
        ToolResult {
            content: self.content,
            is_error: self.is_error,
            synthetic: false,
            error: self
                .error
                .map(|err| err.to_loom_error(ErrorPhase::Middleware)),
            failure: None,
            structured_output: self.structured_output,
        }
    }

    pub fn from_tool_result(result: &ToolResult) -> Self {
        Self {
            content: result.content.clone(),
            is_error: result.is_error,
            error: result.error.as_ref().map(WireError::from_loom_error),
            structured_output: result.structured_output.clone(),
        }
    }
}

/// Field-specific request patch returned by `model_call` middleware.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRequestPatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<Vec<Message>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<ToolDefinition>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<ModelParams>,
}

impl ModelRequestPatch {
    /// Applies present patch fields onto `request`, leaving omitted fields untouched.
    pub fn apply_to(self, request: &mut ModelRequest) {
        if let Some(model) = self.model {
            request.model = model;
        }
        if let Some(system) = self.system {
            request.system = Some(system);
        }
        if let Some(messages) = self.messages {
            request.messages = messages;
        }
        if let Some(tools) = self.tools {
            request.tools = tools;
        }
        if let Some(params) = self.params {
            request.params = params;
        }
    }
}

/// Unified `model_call` middleware wire decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ModelCallDecision {
    Proceed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request: Option<ModelRequestPatch>,
    },
    ShortCircuit {
        message: Message,
    },
    Error {
        error: WireError,
    },
    Accept,
    Replace {
        message: Message,
    },
}

/// Unified pre-call `tool_call` middleware wire decision.
///
/// Argument rewrites and response-phase mutations are forbidden in `tool_call`
/// middleware; post-execution tool result rewriting belongs to `tool.after`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ToolCallDecision {
    Proceed,
    ShortCircuit { result: WireToolResult },
    Error { error: WireError },
}

/// Serializable projection of [`ToolSpec`] shared by Lua and RPC hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    pub execution_mode: ExecutionMode,
    pub exposure: ToolExposure,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub default_active: bool,
    pub annotations: ToolAnnotations,
}

impl WireToolSpec {
    pub fn from_spec(spec: &ToolSpec) -> Self {
        Self {
            name: spec.name.clone(),
            description: spec.description.clone(),
            parameters: spec.parameters.clone(),
            timeout_ms: spec
                .timeout
                .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
            execution_mode: spec.execution_mode,
            exposure: spec.exposure,
            namespace: spec.namespace.clone(),
            default_active: spec.default_active,
            annotations: spec.annotations.clone(),
        }
    }
}

/// Serializable projection of [`ToolCallPayload`] shared by Lua and RPC hooks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireToolCallPayload {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: Value,
    pub spec: WireToolSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<ToolOrigin>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub namespace: Option<String>,
    pub exposure: ToolExposure,
    pub annotations: ToolAnnotations,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<ToolResult>,
}

impl WireToolCallPayload {
    pub fn from_payload(call: &ToolCallPayload, result: Option<ToolResult>) -> Self {
        Self {
            call_id: call.call_id.clone(),
            tool_name: call.tool_name.clone(),
            arguments: call.arguments.clone(),
            spec: WireToolSpec::from_spec(&call.spec),
            origin: call.origin.clone(),
            namespace: call.namespace.clone(),
            exposure: call.exposure,
            annotations: call.annotations.clone(),
            read_only: call.read_only,
            result,
        }
    }
}

/// Shared wire representation of [`ModelSelectionAction`].
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WireModelSelectionAction {
    #[default]
    Continue,
    Replace {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        params: Option<ModelParams>,
    },
    Reject {
        reason: String,
    },
}

impl WireModelSelectionAction {
    pub fn from_action(action: &ModelSelectionAction) -> Self {
        match action {
            ModelSelectionAction::Continue => Self::Continue,
            ModelSelectionAction::Replace {
                provider,
                model,
                params,
            } => Self::Replace {
                provider: provider.clone(),
                model: model.clone(),
                params: params.clone(),
            },
            ModelSelectionAction::Reject(reason) => Self::Reject {
                reason: reason.clone(),
            },
        }
    }

    pub fn into_action(self) -> ModelSelectionAction {
        match self {
            Self::Continue => ModelSelectionAction::Continue,
            Self::Replace {
                provider,
                model,
                params,
            } => ModelSelectionAction::Replace {
                provider,
                model,
                params,
            },
            Self::Reject { reason } => ModelSelectionAction::Reject(reason),
        }
    }
}

impl From<ModelSelectionAction> for WireModelSelectionAction {
    fn from(action: ModelSelectionAction) -> Self {
        Self::from_action(&action)
    }
}

impl From<WireModelSelectionAction> for ModelSelectionAction {
    fn from(action: WireModelSelectionAction) -> Self {
        action.into_action()
    }
}

/// Shared wire patch describing narrowing and activation mutations on a [`ToolLoadout`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireToolLoadoutPatch {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub enable: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub disable: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_only: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_namespace: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activate_namespace: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hide_declarations: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub description_overrides: BTreeMap<String, String>,
}

impl WireToolLoadoutPatch {
    pub fn is_empty(&self) -> bool {
        self.enable.is_empty()
            && self.disable.is_empty()
            && self.allow_only.is_none()
            && self.deny_namespace.is_empty()
            && self.activate_namespace.is_empty()
            && self.hide_declarations.is_empty()
            && self.description_overrides.is_empty()
    }

    /// Applies narrowing operations before activation to preserve [`ToolLoadout`] monotonicity.
    pub fn apply_to(&self, loadout: &mut ToolLoadout) {
        if let Some(names) = &self.allow_only {
            loadout.allow_only(names);
        }
        for ns in &self.deny_namespace {
            loadout.deny_namespace(ns);
        }
        for name in &self.disable {
            loadout.disable(name);
        }
        for name in &self.hide_declarations {
            loadout.hide_declaration(name);
        }
        for (name, description) in &self.description_overrides {
            loadout.override_description(name, description.clone());
        }
        for ns in &self.activate_namespace {
            loadout.activate_namespace(ns);
        }
        for name in &self.enable {
            loadout.enable(name);
        }
    }

    /// Captures the delta between two [`ToolLoadout`] snapshots as a patch.
    pub fn from_loadout_changes(before: &ToolLoadout, after: &ToolLoadout) -> Self {
        let enable = after
            .enabled()
            .difference(before.enabled())
            .cloned()
            .collect();
        let disable = after
            .denied()
            .difference(before.denied())
            .cloned()
            .collect();
        let allow_only = if after.ceiling() != before.ceiling() {
            Some(after.ceiling().iter().cloned().collect())
        } else {
            None
        };
        let hide_declarations = after
            .hidden_declarations()
            .difference(before.hidden_declarations())
            .cloned()
            .collect();
        let description_overrides = after
            .description_overrides()
            .iter()
            .filter(|(name, desc)| before.description_override(name) != Some(desc.as_str()))
            .map(|(name, desc)| (name.clone(), desc.clone()))
            .collect();
        Self {
            enable,
            disable,
            allow_only,
            deny_namespace: Vec::new(),
            activate_namespace: Vec::new(),
            hide_declarations,
            description_overrides,
        }
    }
}

/// Shared wire representation of [`SessionMutationDecision`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WireSessionMutationDecision {
    #[default]
    Continue,
    Veto {
        reason: String,
    },
}

impl WireSessionMutationDecision {
    pub fn from_decision(decision: &SessionMutationDecision) -> Self {
        match decision {
            SessionMutationDecision::Continue => Self::Continue,
            SessionMutationDecision::Veto(reason) => Self::Veto {
                reason: reason.clone(),
            },
        }
    }

    pub fn into_decision(self) -> SessionMutationDecision {
        match self {
            Self::Continue => SessionMutationDecision::Continue,
            Self::Veto { reason } => SessionMutationDecision::Veto(reason),
        }
    }
}

impl From<SessionMutationDecision> for WireSessionMutationDecision {
    fn from(decision: SessionMutationDecision) -> Self {
        Self::from_decision(&decision)
    }
}

impl From<WireSessionMutationDecision> for SessionMutationDecision {
    fn from(decision: WireSessionMutationDecision) -> Self {
        decision.into_decision()
    }
}

/// Maximum serialized JSON byte size permitted for a tool suspension `checkpoint`.
pub const MAX_SUSPEND_CHECKPOINT_BYTES: usize = 64 * 1024;

/// Host-authoritative metadata stamped onto a parsed tool suspension request.
#[derive(Debug, Clone, Copy)]
pub struct ToolSuspendContext<'a> {
    pub call_id: &'a str,
    pub tool_name: &'a str,
    pub operation_id: &'a str,
    pub attempt: u32,
    pub argument_digest: &'a str,
    pub extension_id: &'a str,
    pub extension_generation: u64,
}

/// Parses a structured `{ suspend = { ... } }` tool return payload into a
/// stamped [`loom_core::SuspensionRequest`].
///
/// Accepts either shorthand `kind` (`"confirmation"`, `"credential"`,
/// `"user_input"`) or full `type` (`"confirmation_required"`,
/// `"credential_required"`, `"user_input"`). Always host-derives
/// `interaction_id` and stamps the host's authoritative `call_id`,
/// `operation_id`, `attempt`, `extension_id`, `extension_generation`, and
/// canonical `argument_digest` so plugins cannot spoof provenance or collide
/// with another tool call's suspension.
pub fn parse_tool_suspend_payload(
    payload: &serde_json::Value,
    ctx: ToolSuspendContext<'_>,
) -> Result<loom_core::SuspensionRequest, LoomError> {
    let ToolSuspendContext {
        call_id,
        tool_name,
        operation_id,
        attempt,
        argument_digest,
        extension_id,
        extension_generation,
    } = ctx;
    let invalid = |msg: String| LoomError::new(ErrorKind::InvalidRequest, msg);
    let obj = payload
        .as_object()
        .ok_or_else(|| invalid("suspend payload must be an object".to_string()))?;
    let raw_kind = obj
        .get("type")
        .or_else(|| obj.get("kind"))
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| invalid("suspend payload requires string `kind` or `type`".to_string()))?;
    let interaction_id = format!("suspend:{extension_id}:{operation_id}:{attempt}:{call_id}");
    let remaining_timeout_ms = obj
        .get("remaining_timeout_ms")
        .and_then(serde_json::Value::as_u64);
    let checkpoint = obj.get("checkpoint").filter(|v| !v.is_null()).cloned();
    if let Some(cp) = &checkpoint {
        let byte_len = serde_json::to_vec(cp)
            .map_err(|err| invalid(format!("failed to serialize suspend checkpoint: {err}")))?
            .len();
        if byte_len > MAX_SUSPEND_CHECKPOINT_BYTES {
            return Err(invalid(format!(
                "suspend checkpoint exceeds maximum size of {MAX_SUSPEND_CHECKPOINT_BYTES} bytes (got {byte_len})"
            )));
        }
    }
    let string_vec = |key: &str| -> Result<Vec<String>, LoomError> {
        match obj.get(key) {
            None | Some(serde_json::Value::Null) => Ok(Vec::new()),
            Some(serde_json::Value::Array(items)) => items
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| invalid(format!("suspend `{key}` entries must be strings")))
                })
                .collect(),
            // Lua encodes empty tables as `{}`; treat empty object as `[]`.
            Some(serde_json::Value::Object(map)) if map.is_empty() => Ok(Vec::new()),
            Some(_) => Err(invalid(format!(
                "suspend `{key}` must be an array of strings"
            ))),
        }
    };
    let header = loom_core::SuspensionHeader {
        interaction_id,
        tool_call_id: call_id.to_string(),
        operation_id: operation_id.to_string(),
        attempt,
        remaining_timeout_ms,
        argument_digest: Some(argument_digest.to_string()),
        extension_id: Some(extension_id.to_string()),
        extension_generation: Some(extension_generation),
        checkpoint,
    };
    let req = match raw_kind {
        "confirmation" | "confirmation_required" => {
            let reason = obj
                .get("reason")
                .or_else(|| obj.get("prompt"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    invalid("confirmation suspend requires non-empty string `reason`".to_string())
                })?
                .to_string();
            loom_core::SuspensionRequest::ConfirmationRequired {
                header,
                tool_name: tool_name.to_string(),
                reason,
                suggestions: string_vec("suggestions")?,
                scope_options: string_vec("scope_options")?,
            }
        }
        "credential" | "credential_required" => {
            let audience = obj
                .get("audience")
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    invalid("credential suspend requires non-empty string `audience`".to_string())
                })?
                .to_string();
            let reason = obj
                .get("reason")
                .or_else(|| obj.get("prompt"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    invalid("credential suspend requires non-empty string `reason`".to_string())
                })?
                .to_string();
            loom_core::SuspensionRequest::CredentialRequired {
                header,
                audience,
                scopes: string_vec("scopes")?,
                reason,
            }
        }
        "user_input" => {
            let prompt = obj
                .get("prompt")
                .or_else(|| obj.get("reason"))
                .and_then(serde_json::Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| {
                    invalid("user_input suspend requires non-empty string `prompt`".to_string())
                })?
                .to_string();
            loom_core::SuspensionRequest::UserInput {
                header,
                prompt,
                options: string_vec("options")?,
            }
        }
        other => {
            return Err(invalid(format!(
                "unsupported suspend kind `{other}` (expected confirmation, credential, or user_input)"
            )));
        }
    };
    Ok(req)
}
