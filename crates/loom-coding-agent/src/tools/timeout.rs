use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    ExecutionMode, ReplaySafety, ResultCompactability, Tool, ToolAnnotations, ToolContext,
    ToolExposure, ToolResult, ToolScope,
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

    fn as_any(&self) -> Option<&dyn std::any::Any> {
        self.inner.as_any()
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        self.inner.execute(args, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct CompactabilityStub(ResultCompactability);

    #[async_trait]
    impl Tool for CompactabilityStub {
        fn name(&self) -> &str {
            "stub"
        }
        fn description(&self) -> &str {
            "stub"
        }
        fn parameters(&self) -> serde_json::Value {
            json!({"type": "object"})
        }
        fn result_compactability(&self) -> ResultCompactability {
            self.0
        }
        async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
            ToolResult::text("ok")
        }
    }

    #[test]
    fn timeout_tool_forwards_result_compactability() {
        for mode in [
            ResultCompactability::Default,
            ResultCompactability::Compactable,
            ResultCompactability::Protected,
        ] {
            let wrapped = TimeoutTool::new(
                Arc::new(CompactabilityStub(mode)),
                Some(Duration::from_secs(5)),
            );
            assert_eq!(wrapped.result_compactability(), mode);
            assert_eq!(wrapped.spec().result_compactability, mode);
        }
    }

    #[test]
    fn timeout_tool_forwards_replay_safety() {
        struct ReplayStub(ReplaySafety);

        #[async_trait]
        impl Tool for ReplayStub {
            fn name(&self) -> &str {
                "replay_stub"
            }
            fn description(&self) -> &str {
                "replay stub"
            }
            fn parameters(&self) -> serde_json::Value {
                json!({"type": "object"})
            }
            fn replay_safety(&self) -> ReplaySafety {
                self.0.clone()
            }
            async fn execute(&self, _args: serde_json::Value, _ctx: ToolContext) -> ToolResult {
                ToolResult::text("ok")
            }
        }

        for safety in [
            ReplaySafety::NotReplaySafe,
            ReplaySafety::ReplaySafe {
                idempotency_key: "stable-timeout-key".to_string(),
            },
        ] {
            let wrapped = TimeoutTool::new(
                Arc::new(ReplayStub(safety.clone())),
                Some(Duration::from_secs(5)),
            );
            assert_eq!(wrapped.replay_safety(), safety);
        }
    }
}
