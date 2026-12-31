//! Regression tests for strict RPC middleware handshake validation and
//! host-evaluated `RpcHookDescriptor` matchers.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    CancellationToken, ExecutionMode, Hook, HookRegistry, LoomError, ToolAnnotations,
    ToolCallContext, ToolCallPayload, ToolExposure, ToolGate, ToolSpec,
};
use loom_ext::abi::{HOOK_REGISTER, MIDDLEWARE_REGISTER, MODEL_REQUEST, TOOL_INTERCEPT};
use loom_ext_rpc::{AbiInitializeResult, MiddlewareDescriptor, RpcHookDescriptor};
use serde_json::json;

fn caps(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|s| (*s).to_string()).collect()
}

#[test]
fn rpc_handshake_rejects_compaction_and_system_prompt_middleware() {
    let granted = caps(&[MIDDLEWARE_REGISTER, MODEL_REQUEST, TOOL_INTERCEPT]);
    for point in ["compaction", "system_prompt"] {
        let init = AbiInitializeResult {
            middlewares: vec![MiddlewareDescriptor::Object {
                id: "host-only-mw".to_string(),
                points: vec![point.to_string()],
            }],
            ..Default::default()
        };
        let err = init
            .validate("rpc-ext", &granted)
            .expect_err("host-only middleware point must fail RPC handshake");
        assert!(
            err.message.contains("host-only"),
            "unexpected message for `{point}`: {}",
            err.message
        );
    }

    // Valid wire-supported points still pass.
    let ok = AbiInitializeResult {
        middlewares: vec![MiddlewareDescriptor::Object {
            id: "wire-mw".to_string(),
            points: vec!["model_call".to_string(), "tool_call".to_string()],
        }],
        ..Default::default()
    };
    assert!(ok.validate("rpc-ext", &granted).is_ok());
}

#[tokio::test]
async fn rpc_hook_descriptor_matcher_prevents_unmatched_dispatches() {
    let descriptor: RpcHookDescriptor = serde_json::from_value(json!({
        "point": "before_tool_call",
        "handler_id": "rpc-fs-guard",
        "matcher": {
            "tool_name": "fs_*",
            "namespace": "fs",
            "read_only": false
        }
    }))
    .unwrap();
    let granted = caps(&[HOOK_REGISTER, TOOL_INTERCEPT]);
    let init = AbiInitializeResult {
        hooks: vec![descriptor.clone()],
        ..Default::default()
    };
    init.validate("rpc-ext", &granted).unwrap();

    struct CountingHook(Arc<AtomicUsize>);

    #[async_trait]
    impl Hook for CountingHook {
        async fn before_tool_call(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _call: &mut ToolCallPayload,
        ) -> Result<ToolGate, LoomError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(ToolGate::DenyToModel {
                reason: "matched".to_string(),
            })
        }
    }

    // Mirror RpcRuntimeAdapter's registration construction.
    let mut reg =
        serde_json::from_value::<RpcHookDescriptor>(serde_json::to_value(&descriptor).unwrap())
            .unwrap();
    let _ = &mut reg;
    let calls = Arc::new(AtomicUsize::new(0));
    let mut registry = HookRegistry::new();
    let hook_reg = match descriptor {
        RpcHookDescriptor::Object { matcher, .. } => {
            loom_core::HookRegistration::new("rpc-fs-guard")
                .with_point(loom_core::HookPoint::ToolBefore)
                .with_matcher(matcher.unwrap())
        }
        RpcHookDescriptor::Name(_) => unreachable!(),
    };
    registry.add_with_registration(Arc::new(CountingHook(Arc::clone(&calls))), hook_reg);

    let make_payload = |name: &str, ns: &str, ro: bool| {
        let annotations = ToolAnnotations {
            read_only_hint: ro,
            ..Default::default()
        };
        let spec = ToolSpec {
            name: name.to_string(),
            description: String::new(),
            parameters: json!({ "type": "object" }),
            timeout: None,
            execution_mode: ExecutionMode::Parallel,
            exposure: ToolExposure::Direct,
            namespace: Some(ns.to_string()),
            default_active: true,
            annotations,
            result_compactability: Default::default(),
        };
        let call = ToolCallContext::new("c1", name, json!({}), CancellationToken::new());
        ToolCallPayload::from_context(&call, spec, None, ro)
    };

    let ctx = loom_core::ReadonlyContext::default();
    let mut unmatched = make_payload("http_get", "net", true);
    assert_eq!(
        registry
            .before_tool_call(&ctx, &mut unmatched)
            .await
            .unwrap(),
        ToolGate::Allow
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let mut matched = make_payload("fs_write", "fs", false);
    assert_eq!(
        registry.before_tool_call(&ctx, &mut matched).await.unwrap(),
        ToolGate::DenyToModel {
            reason: "matched".to_string(),
        }
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}
