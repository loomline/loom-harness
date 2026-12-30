use std::sync::Arc;

use async_trait::async_trait;
use loom_core::{
    ErrorKind, PermissionDecision, PermissionMode, PermissionPolicy, PermissionRequest, Tool,
    ToolContext, ToolResult,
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
    loom_core::delegate_tool_methods!(self.inner);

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
