use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, Tool, ToolAnnotations, ToolContext, ToolExposure, ToolResult, ToolScope,
};

/// Adapter that overrides a tool's declared timeout with a configured value.
/// Delegates every other `Tool` method so permission and scheduling metadata
/// are preserved.
pub struct TimeoutTool {
    inner: Arc<dyn Tool>,
    timeout: Option<Duration>,
}

impl TimeoutTool {
    pub fn new(inner: Arc<dyn Tool>, timeout: Option<Duration>) -> Self {
        Self { inner, timeout }
    }

    pub fn inner(&self) -> &Arc<dyn Tool> {
        &self.inner
    }
}

#[async_trait]
impl Tool for TimeoutTool {
    fn name(&self) -> &str {
        self.inner.name()
    }

    fn description(&self) -> &str {
        self.inner.description()
    }

    fn parameters(&self) -> serde_json::Value {
        self.inner.parameters()
    }

    fn timeout(&self) -> Option<Duration> {
        self.timeout.or_else(|| self.inner.timeout())
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.inner.execution_mode()
    }

    fn scope(&self) -> ToolScope {
        self.inner.scope()
    }

    fn exposure(&self) -> ToolExposure {
        self.inner.exposure()
    }

    fn namespace(&self) -> Option<&str> {
        self.inner.namespace()
    }

    fn default_active(&self) -> bool {
        self.inner.default_active()
    }

    fn annotations(&self) -> ToolAnnotations {
        self.inner.annotations()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn is_concurrency_safe(&self) -> bool {
        self.inner.is_concurrency_safe()
    }

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        self.inner.as_any()
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        self.inner.execute(args, ctx).await
    }
}
