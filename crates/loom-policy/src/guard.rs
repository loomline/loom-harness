use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, ExecutionMode, PermissionDecision, PermissionMode, PermissionPolicy,
    PermissionRequest, ReplaySafety, ResultCompactability, Tool, ToolAnnotations, ToolContext,
    ToolExposure, ToolResult, ToolScope,
};

/// Tool decorator that gates execution through a [`PermissionPolicy`].
/// Approval prompts are not handled here: a brokerless wrapper fails closed on
/// `Ask`, so a host that supports interactive approval layers its own broker
/// outside this guard.
pub struct GuardedTool {
    inner: Arc<dyn Tool>,
    policy: Arc<dyn PermissionPolicy>,
    mode: PermissionMode,
}

impl GuardedTool {
    pub fn new(
        inner: Arc<dyn Tool>,
        policy: Arc<dyn PermissionPolicy>,
        mode: PermissionMode,
    ) -> Self {
        Self {
            inner,
            policy,
            mode,
        }
    }
}

#[async_trait]
impl Tool for GuardedTool {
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
        self.inner.timeout()
    }

    fn execution_mode(&self) -> ExecutionMode {
        self.inner.execution_mode()
    }

    fn annotations(&self) -> ToolAnnotations {
        self.inner.annotations()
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

    fn result_compactability(&self) -> ResultCompactability {
        self.inner.result_compactability()
    }

    fn is_read_only(&self) -> bool {
        self.inner.is_read_only()
    }

    fn is_concurrency_safe(&self) -> bool {
        self.inner.is_concurrency_safe()
    }

    fn replay_safety(&self) -> ReplaySafety {
        self.inner.replay_safety()
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        let request = PermissionRequest::new(
            ctx.call_id.clone(),
            self.inner.name().to_string(),
            args.clone(),
            self.mode.clone(),
            self.inner.is_read_only(),
        )
        .with_annotations(self.inner.annotations());
        match self.policy.evaluate(&request) {
            PermissionDecision::Allow => self.inner.execute(args, ctx).await,
            PermissionDecision::Deny { reason } => {
                ToolResult::error_kind(ErrorKind::Permission, format!("tool call denied: {reason}"))
            }
            PermissionDecision::UserRejected { reason } => ToolResult::error_kind(
                ErrorKind::UserRejected,
                format!("tool call rejected by user: {reason}"),
            ),
            PermissionDecision::TimedOut { reason } => ToolResult::error_kind(
                ErrorKind::ApprovalTimeout,
                format!("approval timed out: {reason}"),
            ),
            PermissionDecision::Ask { reason, .. } => ToolResult::error_kind(
                ErrorKind::Permission,
                format!("tool call denied: approval required: {reason}"),
            ),
        }
    }
}
