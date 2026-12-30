use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{Tool, ToolContext, ToolResult};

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
    loom_core::delegate_tool_methods!(self.inner, except[timeout]);

    fn timeout(&self) -> Option<Duration> {
        self.timeout.or_else(|| self.inner.timeout())
    }

    async fn execute(&self, args: serde_json::Value, ctx: ToolContext) -> ToolResult {
        self.inner.execute(args, ctx).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::{ReplaySafety, ResultCompactability};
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

    #[test]
    fn timeout_tool_delegates_all_metadata_and_updates_spec_timeout() {
        let probe = loom_testing::FullMetadataProbeTool::new().with_probe_token(0x710E_0001);
        let overridden = TimeoutTool::new(Arc::new(probe.clone()), Some(Duration::from_secs(7)));
        assert_eq!(overridden.timeout(), Some(Duration::from_secs(7)));
        assert_eq!(overridden.spec().timeout, Some(Duration::from_secs(7)));
        loom_testing::assert_tool_delegates_all_except(&probe, &overridden, &["timeout"]);

        let fallback = TimeoutTool::new(Arc::new(probe.clone()), None);
        assert_eq!(fallback.timeout(), probe.timeout());
        loom_testing::assert_tool_delegates_all(&probe, &fallback);
    }
}
