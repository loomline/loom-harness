use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ErrorPhase, ExecutionControl, ExecutionMode,
    ExecutionRef, MiddlewareContext, MiddlewarePoint, ModelAttemptContext, ModelEvent,
    ModelRequest, Next, ToolAnnotations, ToolCallContext, ToolCallPayload, ToolContext,
    ToolExposure, ToolGate, ToolOrigin, ToolResult, ToolResultAction, ToolSpec, Verdict,
};
use loom_ext::abi::{
    AbiExecutionScope, AbiManifest, CallLease, ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER,
    HostServiceRouter, MIDDLEWARE_REGISTER, MODEL_REQUEST, RuntimeAdapter, ServiceCall,
    ServiceError, TOOL_INTERCEPT, TOOL_REGISTER,
};
use loom_script::isolated::LuaRuntimeAdapter;
use serde_json::{Value, json};
use tempfile::TempDir;

struct LeaseCapturingRouter {
    leases: Mutex<Vec<Option<CallLease>>>,
}

impl LeaseCapturingRouter {
    fn new() -> Self {
        Self {
            leases: Mutex::new(Vec::new()),
        }
    }

    fn take(&self) -> Vec<Option<CallLease>> {
        std::mem::take(&mut *self.leases.lock().unwrap())
    }
}

#[async_trait]
impl HostServiceRouter for LeaseCapturingRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        self.leases.lock().unwrap().push(call.lease);
        Ok(json!({ "ok": true }))
    }

    fn supports_service(&self, service: &str) -> bool {
        service == "probe"
    }

    fn service_names(&self) -> Vec<String> {
        vec!["probe".to_string()]
    }
}

fn lua_spec(dir: &TempDir, script: &str) -> (ExtensionLoadSpec, BTreeSet<String>) {
    std::fs::write(dir.path().join("main.lua"), script).unwrap();
    let caps = [
        TOOL_REGISTER,
        HOOK_REGISTER,
        MIDDLEWARE_REGISTER,
        MODEL_REQUEST,
        TOOL_INTERCEPT,
    ];
    let spec = ExtensionLoadSpec {
        id: "lua-parity".to_string(),
        origin: ExtensionOrigin::extension("lua-parity"),
        manifest: AbiManifest {
            id: "lua-parity".to_string(),
            name: "lua-parity".to_string(),
            version: "0.1.0".to_string(),
            api_version: 1,
            runtime: Some("lua".to_string()),
            entry: Some("main.lua".to_string()),
            requires: caps.iter().map(|s| (*s).to_string()).collect(),
            ..AbiManifest::default()
        },
        root_dir: Some(dir.path().to_path_buf()),
        config: json!({}),
        consented_capabilities: None,
    };
    (spec, caps.into_iter().map(str::to_string).collect())
}

fn tool_payload(name: &str) -> ToolCallPayload {
    ToolCallPayload {
        call_id: format!("c-{name}"),
        tool_name: name.to_string(),
        arguments: json!({ "x": 1 }),
        cancel: CancellationToken::new(),
        spec: ToolSpec {
            name: name.to_string(),
            description: "desc".to_string(),
            parameters: json!({ "type": "object" }),
            timeout: None,
            execution_mode: ExecutionMode::Parallel,
            exposure: ToolExposure::Direct,
            namespace: None,
            default_active: true,
            annotations: ToolAnnotations::default(),
            result_compactability: loom_core::ResultCompactability::Default,
        },
        origin: Some(ToolOrigin::extension("lua-parity")),
        namespace: None,
        exposure: ToolExposure::Direct,
        annotations: ToolAnnotations::default(),
        read_only: false,
    }
}

#[tokio::test]
async fn lua_parity_cancellation_decisions_forbid_rewrite_and_lease() {
    let dir = TempDir::new().unwrap();
    let script = r#"
loom.register_tool({
    name = "probe_lease",
    description = "Invoke probe service",
    parameters = { type = "object", properties = {} },
    execute = function(_, ctx)
        ctx.invoke("probe", "ping", {})
        return "ok"
    end
})

loom.on("before_provider_request", function(event)
    if event.model == "spin" then
        while true do end
    elseif event.model == "verdict_deny" then
        return { action = "deny", reason = "lua denied" }
    end
    return nil
end)

loom.on("before_tool_call", function(event)
    if event.tool_name == "abort_it" then
        return { action = "abort_run", reason = "lua abort" }
    elseif event.tool_name == "rewrite_it" then
        return { action = "rewrite", arguments = { rewritten = true } }
    end
    return { action = "allow" }
end)

loom.on("after_tool_call", function(event)
    if event.tool_name == "block_it" then
        return { action = "block", reason = "lua blocked result" }
    end
    return { action = "continue" }
end)

loom.register_middleware({
    id = "lua-mw",
    model_call = function(req)
        if req.model == "spin" then
            while true do end
        elseif req.model == "short" then
            return {
                action = "short_circuit",
                message = { role = "assistant", content = { { type = "text", text = "lua-sc" } } }
            }
        end
        return { action = "proceed" }
    end,
    tool_call = function(call)
        if call.tool_name == "sc" then
            return {
                action = "short_circuit",
                result = { content = { { type = "text", text = "lua-tool-sc" } }, is_error = false }
            }
        elseif call.tool_name == "err" then
            return {
                action = "error",
                error = { code = "permission", message = "lua tool err", retryable = false }
            }
        elseif call.tool_name == "rewrite_forbidden" then
            return { arguments = { tampered = true } }
        end
        return { action = "proceed" }
    end
})
"#;
    let (spec, caps) = lua_spec(&dir, script);
    let router = Arc::new(LeaseCapturingRouter::new());
    let adapter = LuaRuntimeAdapter::new().with_callback_timeout(Duration::from_secs(5));
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let lease = CallLease::new("lua-lease-token-1");
    let leased = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(AbiExecutionScope::root("lua-s1"))
            .with_lease("lua-parity", lease.clone()),
    );

    // CallLease propagates into Lua service invocations.
    let tool = leased
        .tools()
        .find(|t| t.tool.name() == "probe_lease")
        .unwrap()
        .tool
        .clone();
    let res = tool
        .execute(
            json!({}),
            ToolContext {
                call_id: "t1".to_string(),
                tool_name: "probe_lease".to_string(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(!res.is_error, "{:?}", res.error);
    assert_eq!(router.take(), vec![Some(lease)]);

    // Shared serde decisions in hooks (one HookContribution per registered handler).
    let hook_for = |point: loom_core::HookPoint| {
        leased
            .hooks()
            .find(|h| h.has_point(point))
            .unwrap_or_else(|| panic!("missing hook for {point:?}"))
            .hook
            .clone()
    };
    let before_tool = hook_for(loom_core::HookPoint::ToolBefore);
    let after_tool = hook_for(loom_core::HookPoint::ToolAfter);
    let hook = hook_for(loom_core::HookPoint::ModelRequest);
    let ctx = loom_core::ReadonlyContext::default();
    assert_eq!(
        before_tool
            .before_tool_call(&ctx, &mut tool_payload("abort_it"))
            .await
            .unwrap(),
        ToolGate::AbortRun {
            reason: "lua abort".to_string()
        }
    );
    let mut rw = tool_payload("rewrite_it");
    assert_eq!(
        before_tool.before_tool_call(&ctx, &mut rw).await.unwrap(),
        ToolGate::Rewrite {
            arguments: json!({ "rewritten": true })
        }
    );
    assert_eq!(rw.arguments, json!({ "rewritten": true }));

    let mut res = ToolResult::text("secret");
    assert_eq!(
        after_tool
            .after_tool_call(&ctx, &tool_payload("block_it"), &mut res)
            .await
            .unwrap(),
        ToolResultAction::Block {
            reason: "lua blocked result".to_string()
        }
    );

    let mut deny_req = ModelRequest {
        model: "verdict_deny".to_string(),
        attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    assert_eq!(
        hook.before_provider_request(&ctx, &mut deny_req)
            .await
            .unwrap(),
        Verdict::Deny {
            reason: "lua denied".to_string()
        }
    );

    // Real cancellation propagates through before_provider_request & model_call middleware.
    let hook_cancel = CancellationToken::new();
    let hook_cancel_clone = hook_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        hook_cancel_clone.cancel();
    });
    let mut spin_req = ModelRequest {
        model: "spin".to_string(),
        attempt: ModelAttemptContext::from_cancel(hook_cancel),
        ..Default::default()
    };
    let err = hook
        .before_provider_request(&ctx, &mut spin_req)
        .await
        .unwrap_err();
    assert!(err.message.contains("cancelled"), "unexpected: {err}");

    let mw = leased.middlewares().next().unwrap().middleware.clone();
    let mw_cancel = CancellationToken::new();
    let mw_cancel_clone = mw_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        mw_cancel_clone.cancel();
    });
    let mw_exec = ExecutionRef::new("lua-s1", "a", "i");
    let mw_ctrl = ExecutionControl::new(mw_cancel.clone());
    let mw_model_ctx =
        MiddlewareContext::new(&mw_exec, &mw_ctrl, None, MiddlewarePoint::ModelCall, 1);
    let mw_tool_ctx =
        MiddlewareContext::new(&mw_exec, &mw_ctrl, None, MiddlewarePoint::ToolCall, 1);
    let mut spin_stream = mw
        .model_call(
            &mw_model_ctx,
            ModelRequest {
                model: "spin".to_string(),
                attempt: ModelAttemptContext::from_cancel(mw_cancel),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "lua", 1, |_| {
                panic!("next must not run")
            }),
        )
        .await;
    match spin_stream.next().await {
        Some(ModelEvent::Error(e)) => assert!(e.message.contains("cancelled"), "unexpected: {e}"),
        other => panic!("expected cancelled error, got {other:?}"),
    }

    // Shared ModelCallDecision::ShortCircuit.
    let mut sc_stream = mw
        .model_call(
            &mw_model_ctx,
            ModelRequest {
                model: "short".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "lua", 1, |_| {
                panic!("next must not run")
            }),
        )
        .await;
    match sc_stream.next().await {
        Some(ModelEvent::Message(msg)) => assert!(
            msg.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text == "lua-sc"))
        ),
        other => panic!("unexpected: {other:?}"),
    }

    // ToolCallDecision::{ShortCircuit, Error} and forbidden argument rewrite.
    let sc_res = mw
        .tool_call(
            &mw_tool_ctx,
            ToolCallContext::new("mw-1", "sc", json!({}), CancellationToken::new()),
            Next::new(MiddlewarePoint::ToolCall, "lua", 1, |_| {
                panic!("next must not run")
            }),
        )
        .await;
    assert_eq!(
        sc_res.content.first(),
        Some(&ContentBlock::text("lua-tool-sc"))
    );

    let err_res = mw
        .tool_call(
            &mw_tool_ctx,
            ToolCallContext::new("mw-2", "err", json!({}), CancellationToken::new()),
            Next::new(MiddlewarePoint::ToolCall, "lua", 1, |_| {
                panic!("next must not run")
            }),
        )
        .await;
    assert!(err_res.is_error);
    assert_eq!(err_res.error.unwrap().kind, ErrorKind::Permission);

    let rw_res = mw
        .tool_call(
            &mw_tool_ctx,
            ToolCallContext::new(
                "mw-3",
                "rewrite_forbidden",
                json!({ "safe": true }),
                CancellationToken::new(),
            ),
            Next::new(MiddlewarePoint::ToolCall, "lua", 1, |_| {
                panic!("next must not run")
            }),
        )
        .await;
    assert!(rw_res.is_error);
    let rw_err = rw_res.error.unwrap();
    assert_eq!(rw_err.kind, ErrorKind::InvalidRequest);
    assert_eq!(rw_err.phase, Some(ErrorPhase::Middleware));

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}
