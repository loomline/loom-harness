//! Shared serde wire decision and payload contracts across Rust, Lua, and RPC.
//!
//! All extension runtimes serialize and deserialize the same decision enums so
//! verdicts, tool gates, tool result actions, and middleware decisions remain
//! byte-identical across native, Lua, and out-of-process RPC execution.

use loom_core::{
    ContentBlock, ErrorKind, ErrorPhase, ExecutionMode, LoomError, Message, ModelParams,
    ToolAnnotations, ToolCallPayload, ToolDefinition, ToolExposure, ToolOrigin, ToolResult,
    ToolSpec,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub use loom_core::{
    InputClaimOutcome, StreamMode, ToolGate, ToolResultAction, TurnControl, TurnEndAction, Verdict,
};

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
            error: self
                .error
                .map(|err| err.to_loom_error(ErrorPhase::Middleware)),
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

/// Unified `model_call` middleware wire decision.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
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
#[serde(tag = "action", rename_all = "snake_case")]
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
            result,
        }
    }
}
