//! Host-mediated nested tool execution contract.

use async_trait::async_trait;
use loom_core::LoomError;
use loom_core::ToolResult;
use loom_core::cancellation::CancellationToken;
use serde_json::Value;

use crate::event::Generation;

/// Optional options for a nested tool call.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NestedToolOptions {
    /// Explicit parent call id overriding the active tool call id.
    pub parent: Option<String>,
}

/// One nested tool invocation requested by an extension.
#[derive(Debug, Clone)]
pub struct NestedToolRequest {
    pub tool_name: String,
    pub arguments: Value,
    pub parent_call_id: Option<String>,
    pub depth: usize,
    pub cancel: CancellationToken,
}

/// Host sink that executes one tool on behalf of an extension. Implementations
/// own permission, origin, depth, record, and cancellation policy.
#[async_trait]
pub trait NestedToolExecutor: Send + Sync {
    async fn execute_tool(
        &self,
        extension_id: &str,
        generation: Generation,
        request: NestedToolRequest,
    ) -> Result<ToolResult, LoomError>;
}

/// Tool call currently executing inside the extension runtime. A nested call
/// derives its parent, depth, and cancellation token from it.
#[derive(Debug, Clone)]
pub struct ActiveToolCall {
    pub call_id: String,
    pub depth: usize,
    pub cancel: CancellationToken,
}
