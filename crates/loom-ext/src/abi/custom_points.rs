//! Host-registered custom gate, transform, and notify extension points.
//!
//! Custom points keep [`loom_core::HookPoint`] closed and domain-agnostic while
//! letting secondary hosts (such as voice or workflow hosts) register typed,
//! capability-gated extension hooks validated against JSON Schema.

use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{CancellationToken, HookPoint, HookRegistration, LoomError};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::abi::scope::{AbiExecutionScope, validate_capability_token};

/// Reserved built-in lifecycle, hook, and adapter event names that custom
/// points may never collide with.
pub const RESERVED_BUILTIN_EVENT_NAMES: &[&str] = &[
    "session_start",
    "session_shutdown",
    "session_forked",
    "session_tree_navigated",
    "agent_start",
    "agent_end",
    "turn_start",
    "turn_end",
    "model_call_start",
    "model_call_end",
    "tool_call_start",
    "tool_call_end",
    "system_prompt",
    "system_prompt_assembled",
    "agent_settled",
    "extension_input_result",
    "model_complete",
    "subagent_spawned",
    "subagent_progress",
    "subagent_ended",
    "board_posted",
    "timer_fired",
    "task_spawned",
    "task_progress",
    "task_ended",
    "custom",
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
    "on_system_prompt",
    "tool_loadout",
    "model_select",
    "thinking_select",
    "provider_headers",
    "on_event",
    "resource_discovery",
    "session_before_switch",
    "session_before_fork",
    "session_before_tree",
    "context",
    "before_model_call",
    "after_model_call",
];

/// Returns true when `name` collides with a closed [`HookPoint`] name or a
/// reserved built-in lifecycle event name.
pub fn is_reserved_point_name(name: &str) -> bool {
    HookPoint::ALL.iter().any(|point| point.as_str() == name)
        || RESERVED_BUILTIN_EVENT_NAMES.contains(&name)
}

/// Dispatch semantics for a host-registered custom point.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CustomPointKind {
    /// Fail-closed gate: handlers return a [`loom_core::Verdict`] JSON value.
    /// Stops on the first block or error.
    GateFailClosed,
    /// Fail-closed pipeline transform: each handler receives the previous
    /// payload and returns the replacement payload validated against
    /// `output_schema`. Stops on the first error or schema violation.
    TransformFailClosed,
    /// Fail-open notification: handler errors are logged and swallowed.
    Notify,
}

/// Host-registered specification for one named custom extension point.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CustomPointDescriptor {
    pub point: String,
    pub kind: CustomPointKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_capability: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_timeout_ms: Option<u64>,
}

impl CustomPointDescriptor {
    /// Validates descriptor invariants before registration:
    /// non-blank name, no collision with closed [`HookPoint`] or built-in
    /// lifecycle event names, valid capability token, non-zero timeout, and
    /// compilable JSON Schemas.
    pub fn validate(&self) -> Result<(), LoomError> {
        let trimmed = self.point.trim();
        if trimmed.is_empty() || trimmed != self.point {
            return Err(LoomError::config(
                "custom point name must be non-empty and contain no leading/trailing whitespace",
            ));
        }
        if is_reserved_point_name(trimmed) {
            return Err(LoomError::config(format!(
                "custom point `{trimmed}` collides with a reserved built-in hook or lifecycle event"
            )));
        }
        if let Some(cap) = &self.required_capability {
            validate_capability_token(cap)?;
        }
        if self.default_timeout_ms == Some(0) {
            return Err(LoomError::config(format!(
                "custom point `{trimmed}` default_timeout_ms must be greater than 0"
            )));
        }
        if let Some(schema) = &self.input_schema {
            jsonschema::validator_for(schema).map_err(|err| {
                LoomError::config(format!(
                    "custom point `{trimmed}` has invalid input_schema: {err}"
                ))
            })?;
        }
        if let Some(schema) = &self.output_schema {
            jsonschema::validator_for(schema).map_err(|err| {
                LoomError::config(format!(
                    "custom point `{trimmed}` has invalid output_schema: {err}"
                ))
            })?;
        }
        Ok(())
    }
}

/// Async handler subscribed to a host-registered custom point.
#[async_trait]
pub trait AbiCustomPointHandler: Send + Sync {
    async fn invoke(
        &self,
        payload: Value,
        scope: &AbiExecutionScope,
        cancel: CancellationToken,
    ) -> Result<Value, LoomError>;
}

/// Extension subscription targeting a named host-registered custom point.
#[derive(Clone)]
pub struct CustomPointContribution {
    pub point: String,
    pub registration: HookRegistration,
    pub handler: Arc<dyn AbiCustomPointHandler>,
}

impl CustomPointContribution {
    pub fn new(
        point: impl Into<String>,
        registration: HookRegistration,
        handler: Arc<dyn AbiCustomPointHandler>,
    ) -> Self {
        Self {
            point: point.into(),
            registration,
            handler,
        }
    }
}

/// Precompiled JSON Schema validator shared by custom-point hosts without
/// requiring host crates to depend on `jsonschema` directly.
#[derive(Clone)]
pub struct CompiledSchema {
    validator: Arc<jsonschema::Validator>,
}

impl CompiledSchema {
    pub fn compile(schema: &Value) -> Result<Self, String> {
        let validator = jsonschema::validator_for(schema).map_err(|err| err.to_string())?;
        Ok(Self {
            validator: Arc::new(validator),
        })
    }

    pub fn validate(&self, value: &Value) -> Result<(), String> {
        self.validator
            .validate(value)
            .map_err(|err| err.to_string())
    }
}

/// Outcome returned by dispatching a host-registered custom point.
#[derive(Debug, Clone, PartialEq)]
pub enum CustomPointOutcome {
    Allowed,
    Blocked { reason: String },
    Transformed(Value),
    Notified,
}
