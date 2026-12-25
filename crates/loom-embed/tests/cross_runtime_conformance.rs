//! Three-runtime extension conformance matrix asserting byte-identical hook and
//! middleware decisions across Native (`StaticRustAdapter`), Lua
//! (`LuaRuntimeAdapter`), and RPC (`RpcRuntimeAdapter` via `loom-rpc-fixture`).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    ContentBlock, ErrorKind, ErrorPhase, Hook, HookPoint, LoomError, Message, Middleware,
    ModelCallNext, ModelEvent, ModelRequest, ModelStream, ToolCallContext, ToolCallNext,
    ToolCallPayload, ToolGate, ToolResult, ToolResultAction, Verdict,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiManifest, COMMAND_REGISTER, ExtensionContribution, ExtensionLoadSpec,
    ExtensionOrigin, HOOK_REGISTER, HookContribution, HostServiceRouter, MIDDLEWARE_REGISTER,
    MODEL_REQUEST, NamedMiddleware, RuntimeAdapter, ServiceCall, ServiceError, TOOL_INTERCEPT,
    TOOL_REGISTER,
};
use loom_ext_host::{NativeExtension, StaticRustAdapter};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use loom_script::LuaRuntimeAdapter;
use loom_testing::{assert_conformance_byte_identical, run_hook_and_middleware_conformance};
use serde_json::json;

const CAPS: &[&str] = &[
    TOOL_REGISTER,
    COMMAND_REGISTER,
    HOOK_REGISTER,
    MIDDLEWARE_REGISTER,
    TOOL_INTERCEPT,
    MODEL_REQUEST,
];

fn caps_set() -> BTreeSet<String> {
    CAPS.iter().map(|s| (*s).to_string()).collect()
}

struct NoopRouter;

#[async_trait]
impl HostServiceRouter for NoopRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<serde_json::Value, ServiceError> {
        Err(ServiceError::NotFound(format!(
            "service `{}` not registered",
            call.service
        )))
    }

    fn supports_service(&self, _service: &str) -> bool {
        false
    }

    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

struct ConformanceHook;

#[async_trait]
impl Hook for ConformanceHook {
    async fn before_tool_call(&self, call: &mut ToolCallPayload) -> Result<ToolGate, LoomError> {
        match call.tool_name.as_str() {
            "typed_allow" => Ok(ToolGate::Allow),
            "conformance_rewrite" => {
                let args = json!({ "rewritten": true, "tool": "conformance_rewrite" });
                call.arguments = args.clone();
                Ok(ToolGate::Rewrite { arguments: args })
            }
            "typed_deny" => Ok(ToolGate::DenyToModel {
                reason: "nope".to_string(),
            }),
            "typed_ask" => Ok(ToolGate::Ask {
                reason: "confirm action".to_string(),
            }),
            "abort_me" => Ok(ToolGate::AbortRun {
                reason: "fatal policy abort".to_string(),
            }),
            "sleep_hook" => {
                call.cancel.cancelled().await;
                Err(LoomError::cancel())
            }
            _ => Ok(ToolGate::Allow),
        }
    }

    async fn after_tool_call(
        &self,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        match call.tool_name.as_str() {
            "continue_result" => Ok(ToolResultAction::Continue),
            "replace_result" => {
                let replaced = ToolResult {
                    content: vec![ContentBlock::text("sanitized")],
                    is_error: false,
                    error: None,
                    structured_output: None,
                };
                *result = replaced.clone();
                Ok(ToolResultAction::Replace(replaced))
            }
            "block_result" => Ok(ToolResultAction::Block {
                reason: "secret leaked".to_string(),
            }),
            _ => Ok(ToolResultAction::Continue),
        }
    }

    async fn before_provider_request(
        &self,
        request: &mut ModelRequest,
    ) -> Result<Verdict, LoomError> {
        match request.model.as_str() {
            "verdict_continue" => Ok(Verdict::Continue),
            "verdict_deny" => Ok(Verdict::Deny {
                reason: "model blocked".to_string(),
            }),
            "verdict_ask" => Ok(Verdict::Ask {
                reason: "model ask".to_string(),
            }),
            "sleep_hook" => {
                request.attempt.cancel.cancelled().await;
                Err(LoomError::cancel())
            }
            _ => Ok(Verdict::Continue),
        }
    }
}

struct ConformanceMiddleware;

#[async_trait]
impl Middleware for ConformanceMiddleware {
    fn name(&self) -> &str {
        "conformance-mw"
    }

    async fn model_call(&self, mut request: ModelRequest, next: ModelCallNext) -> ModelStream {
        match request.model.as_str() {
            "mw_proceed_patch" => {
                request.model = "patched-model".to_string();
                request.system = Some("patched-sys".to_string());
                next(request).await
            }
            "mw_short_circuit" => futures::stream::once(async {
                ModelEvent::Message(Message::assistant_text("short-circuited"))
            })
            .boxed(),
            "mw_typed_error" => {
                let err = LoomError::new(ErrorKind::Permission, "mw denied")
                    .with_retryable(false)
                    .with_phase(ErrorPhase::Middleware);
                futures::stream::once(async move { ModelEvent::Error(err) }).boxed()
            }
            "sleep_mw" => {
                request.attempt.cancel.cancelled().await;
                futures::stream::once(async { ModelEvent::Error(LoomError::cancel()) }).boxed()
            }
            _ => next(request).await,
        }
    }

    async fn tool_call(&self, call: ToolCallContext, next: ToolCallNext) -> ToolResult {
        match call.tool_name.as_str() {
            "mw_proceed" => next(call).await,
            "mw_short_circuit" => ToolResult {
                content: vec![ContentBlock::text("cached-result")],
                is_error: false,
                error: None,
                structured_output: None,
            },
            "mw_error" => {
                let err = LoomError::new(ErrorKind::Permission, "tool mw blocked")
                    .with_retryable(false)
                    .with_phase(ErrorPhase::Middleware);
                ToolResult::with_error(err.clone(), err.message)
            }
            "mw_rewrite_attempt" => {
                let err = LoomError::new(
                    ErrorKind::InvalidRequest,
                    "middleware `conformance-mw` cannot rewrite approved tool arguments; use tool.before hook",
                )
                .with_phase(ErrorPhase::Protocol);
                ToolResult::with_error(err.clone(), err.message)
            }
            _ => next(call).await,
        }
    }
}

struct NativeConformanceExt;

#[async_trait]
impl NativeExtension for NativeConformanceExt {
    fn id(&self) -> &str {
        "native-conformance"
    }

    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("native-conformance")
    }

    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "native-conformance".to_string(),
            name: "native-conformance".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("native".to_string()),
            requires: CAPS.iter().map(|s| (*s).to_string()).collect(),
            ..AbiManifest::default()
        }
    }

    fn build_contributions(
        &self,
        _router: Arc<dyn HostServiceRouter>,
    ) -> Result<ExtensionContribution, LoomError> {
        let mut contribution = ExtensionContribution::new(self.id(), self.origin());
        contribution.hooks.push(HookContribution::for_points(
            [
                HookPoint::ToolBefore,
                HookPoint::ToolAfter,
                HookPoint::ModelRequest,
            ],
            Arc::new(ConformanceHook),
        ));
        contribution.middlewares.push(NamedMiddleware::new(
            "conformance-mw",
            Arc::new(ConformanceMiddleware),
        ));
        Ok(contribution)
    }
}

const LUA_CONFORMANCE_SCRIPT: &str = r#"
loom.on("before_tool_call", function(event)
    if event.tool_name == "typed_allow" then
        return { action = "allow" }
    elseif event.tool_name == "conformance_rewrite" then
        return {
            action = "rewrite",
            arguments = { rewritten = true, tool = "conformance_rewrite" }
        }
    elseif event.tool_name == "typed_deny" then
        return { action = "deny_to_model", reason = "nope" }
    elseif event.tool_name == "typed_ask" then
        return { action = "ask", reason = "confirm action" }
    elseif event.tool_name == "abort_me" then
        return { action = "abort_run", reason = "fatal policy abort" }
    elseif event.tool_name == "sleep_hook" then
        while true do end
    end
    return { action = "allow" }
end)

loom.on("after_tool_call", function(event)
    if event.tool_name == "continue_result" then
        return { action = "continue" }
    elseif event.tool_name == "replace_result" then
        return {
            action = "replace",
            content = { { type = "text", text = "sanitized" } },
            is_error = false
        }
    elseif event.tool_name == "block_result" then
        return { action = "block", reason = "secret leaked" }
    end
    return { action = "continue" }
end)

loom.on("before_provider_request", function(event)
    if event.model == "verdict_continue" then
        return { action = "continue" }
    elseif event.model == "verdict_deny" then
        return { action = "deny", reason = "model blocked" }
    elseif event.model == "verdict_ask" then
        return { action = "ask", reason = "model ask" }
    elseif event.model == "sleep_hook" then
        while true do end
    end
    return { action = "continue" }
end)

loom.register_middleware({
    id = "conformance-mw",
    model_call = function(req)
        if req.model == "mw_proceed_patch" then
            return {
                action = "proceed",
                request = { model = "patched-model", system = "patched-sys" }
            }
        elseif req.model == "mw_short_circuit" then
            return {
                action = "short_circuit",
                message = { role = "assistant", content = { { type = "text", text = "short-circuited" } } }
            }
        elseif req.model == "mw_typed_error" then
            return {
                action = "error",
                error = { code = "permission", message = "mw denied", retryable = false }
            }
        elseif req.model == "sleep_mw" then
            while true do end
        end
        return { action = "proceed" }
    end,
    tool_call = function(call)
        if call.tool_name == "mw_proceed" then
            return { action = "proceed" }
        elseif call.tool_name == "mw_short_circuit" then
            return {
                action = "short_circuit",
                result = { content = { { type = "text", text = "cached-result" } }, is_error = false }
            }
        elseif call.tool_name == "mw_error" then
            return {
                action = "error",
                error = { code = "permission", message = "tool mw blocked", retryable = false }
            }
        elseif call.tool_name == "mw_rewrite_attempt" then
            return { action = "proceed", arguments = { tampered = true } }
        end
        return { action = "proceed" }
    end
})
"#;

fn ensure_rpc_fixture_bin() -> PathBuf {
    let exe_name = format!("loom-rpc-fixture{}", std::env::consts::EXE_SUFFIX);
    if let Ok(current_exe) = std::env::current_exe()
        && let Some(profile_dir) = current_exe.parent().and_then(|p| p.parent())
    {
        let candidate = profile_dir.join(&exe_name);
        if candidate.is_file() {
            return candidate;
        }
    }
    let status = Command::new(env!("CARGO"))
        .args([
            "build",
            "--quiet",
            "-p",
            "loom-ext-rpc",
            "--bin",
            "loom-rpc-fixture",
        ])
        .status()
        .expect("failed to invoke cargo build for loom-rpc-fixture");
    assert!(status.success(), "building loom-rpc-fixture failed");
    let current_exe = std::env::current_exe().expect("current_exe");
    let profile_dir = current_exe
        .parent()
        .and_then(|p| p.parent())
        .expect("profile dir");
    let bin = profile_dir.join(&exe_name);
    assert!(bin.is_file(), "expected rpc fixture at {}", bin.display());
    bin
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_lua_and_rpc_conformance_matrix_is_byte_identical() {
    let router: Arc<dyn HostServiceRouter> = Arc::new(NoopRouter);
    let caps = caps_set();

    // 1. Native (`StaticRustAdapter`)
    let native_ext = Arc::new(NativeConformanceExt);
    let native_spec = ExtensionLoadSpec {
        id: native_ext.id().to_string(),
        origin: native_ext.origin(),
        manifest: native_ext.manifest(),
        root_dir: None,
        config: serde_json::Value::Null,
        consented_capabilities: None,
    };
    let native_adapter = StaticRustAdapter::new();
    native_adapter.register(native_ext as Arc<dyn NativeExtension>);
    let native_gen = native_adapter
        .load_generation(1, &[native_spec], &caps, Arc::clone(&router))
        .await
        .expect("native load_generation");
    assert!(
        native_gen.load_errors().is_empty(),
        "{:?}",
        native_gen.load_errors()
    );
    let native_report = run_hook_and_middleware_conformance("native", native_gen.as_ref()).await;

    // 2. Lua (`LuaRuntimeAdapter`)
    let lua_dir = tempfile::tempdir().expect("tempdir");
    let ext_dir = lua_dir.path().join("lua-conformance");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(ext_dir.join("main.lua"), LUA_CONFORMANCE_SCRIPT).unwrap();
    let lua_spec = ExtensionLoadSpec {
        id: "lua-conformance".to_string(),
        origin: ExtensionOrigin::extension("lua-conformance"),
        manifest: AbiManifest {
            id: "lua-conformance".to_string(),
            name: "lua-conformance".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            entry: Some("main.lua".to_string()),
            requires: CAPS.iter().map(|s| (*s).to_string()).collect(),
            ..AbiManifest::default()
        },
        root_dir: Some(ext_dir),
        config: serde_json::Value::Null,
        consented_capabilities: None,
    };
    let lua_adapter = LuaRuntimeAdapter::new().with_callback_timeout(Duration::from_secs(5));
    let lua_gen = lua_adapter
        .load_generation(1, &[lua_spec], &caps, Arc::clone(&router))
        .await
        .expect("lua load_generation");
    assert!(
        lua_gen.load_errors().is_empty(),
        "{:?}",
        lua_gen.load_errors()
    );
    let lua_report = run_hook_and_middleware_conformance("lua", lua_gen.as_ref()).await;

    // 3. RPC (`RpcRuntimeAdapter` via `loom-rpc-fixture --v2 --v2-init-mode parity`)
    let rpc_bin = ensure_rpc_fixture_bin();
    let rpc_spec = ExtensionLoadSpec {
        id: "rpc-conformance".to_string(),
        origin: ExtensionOrigin::extension("rpc-conformance"),
        manifest: AbiManifest {
            id: "rpc-conformance".to_string(),
            name: "rpc-conformance".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": [rpc_bin],
                "args": ["--v2", "--v2-init-mode", "parity"],
                "limits": {
                    "max_message_bytes": 1024 * 1024,
                    "request_timeout_ms": 5000,
                    "startup_timeout_ms": 5000,
                    "shutdown_grace_ms": 300,
                    "max_stderr_line_bytes": 4096
                }
            }),
            requires: CAPS.iter().map(|s| (*s).to_string()).collect(),
            ..AbiManifest::default()
        },
        root_dir: None,
        config: serde_json::Value::Null,
        consented_capabilities: None,
    };
    let rpc_adapter = RpcRuntimeAdapter::new();
    let rpc_gen = rpc_adapter
        .load_generation(1, &[rpc_spec], &caps, router)
        .await
        .expect("rpc load_generation");
    assert!(
        rpc_gen.load_errors().is_empty(),
        "{:?}",
        rpc_gen.load_errors()
    );
    let rpc_report = run_hook_and_middleware_conformance("rpc", rpc_gen.as_ref()).await;

    assert_conformance_byte_identical(&[&native_report, &lua_report, &rpc_report]);

    native_gen.shutdown(Duration::from_secs(1)).await.unwrap();
    lua_gen.shutdown(Duration::from_secs(1)).await.unwrap();
    rpc_gen.shutdown(Duration::from_secs(1)).await.unwrap();
}
