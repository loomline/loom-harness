//! Regression tests for strict Lua middleware wire contracts and host-evaluated
//! `HookMatcher` filtering.

use std::collections::BTreeSet;
use std::sync::Arc;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ErrorKind, ExecutionControl, ExecutionMode, ExecutionRef, HookRegistry,
    MiddlewareContext, MiddlewarePoint, ModelAttemptContext, ModelEvent, ModelRequest, Next,
    ToolAnnotations, ToolCallContext, ToolCallPayload, ToolExposure, ToolGate, ToolSpec,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, ExtensionLoadSpec, ExtensionOrigin,
    HOOK_REGISTER, HostServiceRouter, MIDDLEWARE_REGISTER, MODEL_REQUEST, RuntimeAdapter,
    ServiceCall, ServiceError, TOOL_INTERCEPT,
};
use loom_script::isolated::LuaRuntimeAdapter;
use serde_json::{Value, json};
use tempfile::TempDir;

struct NoopRouter;

#[async_trait]
impl HostServiceRouter for NoopRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Err(ServiceError::NotFound(format!(
            "{}:{}",
            call.service, call.method
        )))
    }

    fn supports_service(&self, _service: &str) -> bool {
        false
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

fn lua_spec(dir: &TempDir, script: &str) -> (ExtensionLoadSpec, BTreeSet<String>) {
    std::fs::write(dir.path().join("main.lua"), script).unwrap();
    let caps: BTreeSet<String> = [
        HOOK_REGISTER,
        MIDDLEWARE_REGISTER,
        MODEL_REQUEST,
        TOOL_INTERCEPT,
    ]
    .into_iter()
    .map(str::to_string)
    .collect();
    let manifest = AbiManifest {
        id: "wire-test".to_string(),
        name: "wire-test".to_string(),
        version: "1.0.0".to_string(),
        api_version: ABI_API_VERSION,
        runtime: Some("lua".to_string()),
        requires: caps.iter().cloned().collect(),
        ..Default::default()
    };
    (
        ExtensionLoadSpec {
            id: "wire-test".to_string(),
            origin: ExtensionOrigin::extension("wire-test"),
            manifest,
            root_dir: Some(dir.path().to_path_buf()),
            config: json!({}),
            consented_capabilities: Some(caps.clone()),
        },
        caps,
    )
}

#[tokio::test]
async fn lua_rejects_host_only_compaction_and_system_prompt_middleware() {
    for point in ["compaction", "system_prompt"] {
        let dir = TempDir::new().unwrap();
        let script = format!("loom.register_middleware({{ {point} = function(x) return x end }})");
        let (spec, caps) = lua_spec(&dir, &script);
        let generation = LuaRuntimeAdapter::new()
            .load_generation(loom_ext::abi::LoadGenerationRequest::new(
                1,
                vec![spec],
                caps.clone(),
                Arc::new(NoopRouter),
            ))
            .await
            .unwrap();
        assert_eq!(
            generation.load_errors().len(),
            1,
            "expected `{point}` middleware to be rejected in Lua"
        );
        assert!(
            generation.load_errors()[0].message.contains("host-only"),
            "unexpected error for `{point}`: {}",
            generation.load_errors()[0].message
        );
    }
}

#[tokio::test]
async fn lua_rejects_legacy_ad_hoc_model_call_middleware_table() {
    let dir = TempDir::new().unwrap();
    let script = r#"
loom.register_middleware({
    model_call = function(req)
        return { model = "legacy-model" }
    end
})
"#;
    let (spec, caps) = lua_spec(&dir, script);
    let generation = LuaRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps.clone(),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let mw = generation
        .scoped_contributions(
            loom_ext::abi::ScopedContributionsRequest::new(AbiExecutionScope::root("s1"))
                .with_lease("wire-test", loom_ext::abi::CallLease::new("lease-1")),
        )
        .middlewares()
        .next()
        .unwrap()
        .middleware
        .clone();
    let exec = ExecutionRef::new("s1", "a", "i");
    let ctrl = ExecutionControl::default();
    let ctx = MiddlewareContext::new(&exec, &ctrl, None, MiddlewarePoint::ModelCall, 1);
    let mut stream = mw
        .model_call(
            &ctx,
            ModelRequest {
                model: "orig".into(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "lua", 1, |_| {
                panic!("next must not run on invalid legacy table")
            }),
        )
        .await;
    match stream.next().await {
        Some(ModelEvent::Error(err)) => assert_eq!(err.kind, ErrorKind::InvalidRequest),
        other => panic!("expected InvalidRequest error, got {other:?}"),
    }
}

#[tokio::test]
async fn lua_tool_hook_matcher_prevents_unmatched_vm_invocations() {
    let dir = TempDir::new().unwrap();
    let script = r#"
local count = 0
loom.on("before_tool_call", function(event)
    count = count + 1
    return { action = "deny_to_model", reason = "matched:" .. count .. ":" .. event.tool_name }
end, {
    matcher = {
        tool_name = "fs_*",
        namespace = "fs",
        read_only = false,
    }
})
"#;
    let (spec, caps) = lua_spec(&dir, script);
    let generation = LuaRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps.clone(),
            Arc::new(NoopRouter),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let contrib = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(AbiExecutionScope::root("s1"))
            .with_lease("wire-test", loom_ext::abi::CallLease::new("lease-1")),
    );
    let mut registry = HookRegistry::new();
    for hook in contrib.hooks() {
        registry.add_with_registration(hook.hook.clone(), hook.registration.clone());
    }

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
    // Unmatched tool calls must NEVER enter the Lua VM (so `count` stays 0).
    let mut unmatched_name = make_payload("net_get", "fs", false);
    assert_eq!(
        registry
            .before_tool_call(&ctx, &mut unmatched_name)
            .await
            .unwrap(),
        ToolGate::Allow
    );
    let mut unmatched_ro = make_payload("fs_read", "fs", true);
    assert_eq!(
        registry
            .before_tool_call(&ctx, &mut unmatched_ro)
            .await
            .unwrap(),
        ToolGate::Allow
    );

    // First matched call must see count == 1, proving zero prior Lua wakeups.
    let mut matched = make_payload("fs_write", "fs", false);
    assert_eq!(
        registry.before_tool_call(&ctx, &mut matched).await.unwrap(),
        ToolGate::DenyToModel {
            reason: "matched:1:fs_write".to_string(),
        }
    );
}
