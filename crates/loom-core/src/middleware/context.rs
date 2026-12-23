use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::error::LoomError;
use crate::execution::{ExecutionControl, ExecutionRef, ModelAttemptContext};
use crate::provider::ModelRequest;

/// Closed catalog of middleware around-points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MiddlewarePoint {
    ModelCall,
    ToolCall,
    Compaction,
    SystemPrompt,
}

impl MiddlewarePoint {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ModelCall => "model_call",
            Self::ToolCall => "tool_call",
            Self::Compaction => "compaction",
            Self::SystemPrompt => "system_prompt",
        }
    }

    /// Default per-registration `next` call ceiling for this around-point.
    pub const fn default_max_next_calls(self) -> u32 {
        match self {
            Self::ModelCall => 8,
            Self::ToolCall => 1,
            Self::Compaction => 2,
            Self::SystemPrompt => 1,
        }
    }
}

/// Stream interception mode declared by a `model_call` middleware.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamMode {
    #[default]
    Passthrough,
    WrapStream,
    RequiresCompleteResponse,
}

/// Lightweight read-only view pointing to the active Execution Context plus
/// point metadata and remaining `Next` call budget.
///
/// Per C8, this never duplicates `cancel`, `deadline`, or `attempt` carriers.
pub struct MiddlewareContext<'a> {
    pub execution: &'a ExecutionRef,
    pub control: &'a ExecutionControl,
    pub attempt: Option<&'a ModelAttemptContext>,
    pub point: MiddlewarePoint,
    pub next_budget: u32,
}

impl<'a> MiddlewareContext<'a> {
    pub fn new(
        execution: &'a ExecutionRef,
        control: &'a ExecutionControl,
        attempt: Option<&'a ModelAttemptContext>,
        point: MiddlewarePoint,
        next_budget: u32,
    ) -> Self {
        Self {
            execution,
            control,
            attempt,
            point,
            next_budget,
        }
    }
}

/// Optional host callback invoked when `model_call` middleware mutates
/// `model`, `tools`, or `messages` after the `model.request` hook (C3).
pub type ModelCallRewriteValidator =
    Arc<dyn Fn(&ModelRequest) -> Result<(), LoomError> + Send + Sync>;
