//! Secondary-host proof that `HookMatcher` and per-point `MiddlewareRegistry`
//! ordering work through harness APIs without `loom-coding-agent`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ExecutionMode, Hook, HookMatcher, HookPoint, HookRegistration, HookRegistry,
    LoomError, ToolAnnotations, ToolCallContext, ToolCallPayload, ToolExposure, ToolGate, ToolSpec,
};
use serde_json::json;

struct CountingToolHook(Arc<AtomicUsize>);

#[async_trait]
impl Hook for CountingToolHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(ToolGate::Allow)
    }
}

#[tokio::test]
async fn secondary_host_hook_matcher_gates_tool_before_without_coding_agent() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = HookRegistry::new();
    registry.add_with_registration(
        Arc::new(CountingToolHook(Arc::clone(&calls))),
        HookRegistration::new("destructive-guard")
            .with_point(HookPoint::ToolBefore)
            .with_matcher(HookMatcher::new().with_destructive(true)),
    );

    let make_payload = |name: &str, destructive: bool| {
        let annotations = ToolAnnotations {
            destructive_hint: destructive,
            ..Default::default()
        };
        let spec = ToolSpec {
            name: name.to_string(),
            description: String::new(),
            parameters: json!({ "type": "object" }),
            timeout: None,
            execution_mode: ExecutionMode::Sequential,
            exposure: ToolExposure::Direct,
            namespace: Some("app".to_string()),
            default_active: true,
            annotations,
            result_compactability: Default::default(),
        };
        let call = ToolCallContext::new("c1", name, json!({}), CancellationToken::new());
        ToolCallPayload::from_context(&call, spec, None, false)
    };

    let ctx = loom_core::ReadonlyContext::default();
    let mut safe = make_payload("update_note", false);
    registry.before_tool_call(&ctx, &mut safe).await.unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let mut destructive = make_payload("delete_note", true);
    registry
        .before_tool_call(&ctx, &mut destructive)
        .await
        .unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
