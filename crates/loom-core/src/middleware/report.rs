use serde::{Deserialize, Serialize};

use crate::error::LoomError;

use super::context::{MiddlewarePoint, StreamMode};

/// Default per-registration `next` call cap on `model_call`.
pub const DEFAULT_MODEL_CALL_MAX_NEXT_CALLS: u32 = 8;
/// Default per-registration `next` call cap on `tool_call`.
pub const DEFAULT_TOOL_CALL_MAX_NEXT_CALLS: u32 = 1;
/// Default per-registration `next` call cap on `compaction`.
pub const DEFAULT_COMPACTION_MAX_NEXT_CALLS: u32 = 2;
/// Default per-registration `next` call cap on `system_prompt`.
pub const DEFAULT_SYSTEM_PROMPT_MAX_NEXT_CALLS: u32 = 1;

/// Registration metadata attached to a middleware layer inside
/// [`super::MiddlewareRegistry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiddlewareRegistration {
    pub name: String,
    pub point: Option<MiddlewarePoint>,
    pub slot_order: i32,
    pub stage: i32,
    pub scope: Option<String>,
    pub max_next_calls: Option<u32>,
    pub stream_mode: StreamMode,
}

impl MiddlewareRegistration {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            point: None,
            slot_order: 0,
            stage: 0,
            scope: None,
            max_next_calls: None,
            stream_mode: StreamMode::Passthrough,
        }
    }

    pub fn with_point(mut self, point: MiddlewarePoint) -> Self {
        self.point = Some(point);
        self
    }

    pub fn with_slot_order(mut self, slot_order: i32) -> Self {
        self.slot_order = slot_order;
        self
    }

    pub fn with_stage(mut self, stage: i32) -> Self {
        self.stage = stage;
        self
    }

    pub fn with_scope(mut self, scope: impl Into<String>) -> Self {
        self.scope = Some(scope.into());
        self
    }

    pub fn with_max_next_calls(mut self, limit: u32) -> Self {
        self.max_next_calls = Some(limit);
        self
    }

    pub fn with_stream_mode(mut self, mode: StreamMode) -> Self {
        self.stream_mode = mode;
        self
    }
}

/// Pure metadata-only report summarizing one middleware stack invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MiddlewareReport {
    pub point: MiddlewarePoint,
    pub chain: Vec<String>,
    pub next_calls: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub adopted_attempt: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_circuited_by: Option<String>,
    pub buffered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ttft_cost_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<LoomError>,
    pub cancelled: bool,
}

impl MiddlewareReport {
    pub fn new(point: MiddlewarePoint, chain: Vec<String>, buffered: bool) -> Self {
        Self {
            point,
            chain,
            next_calls: 0,
            adopted_attempt: None,
            short_circuited_by: None,
            buffered,
            ttft_cost_ms: None,
            error: None,
            cancelled: false,
        }
    }
}
