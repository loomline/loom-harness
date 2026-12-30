//! Three-runtime extension conformance matrix asserting byte-identical hook,
//! middleware, RPC method, malformed-payload, metadata, and lifecycle behavior
//! across Native (`StaticRustAdapter`), Lua (`LuaRuntimeAdapter`), and RPC
//! (`RpcRuntimeAdapter` via `loom-rpc-fixture`).

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    AgentInput, CancellationToken, CompactionNext, ContentBlock, ErrorKind, ErrorPhase, Hook,
    HookPoint, HookRegistration, InputClaimed, LoomError, Message, Middleware, ModelCallNext,
    ModelEvent, ModelRequest, ModelSelectionAction, ModelSelectionContext, ModelStream,
    PromptSection, SystemPrompt, SystemPromptNext, ToolCallContext, ToolCallNext, ToolCallPayload,
    ToolGate, ToolLoadout, ToolResult, ToolResultAction, TurnControl, TurnEndAction, Verdict,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, COMMAND_REGISTER, COMPACTION_REGISTER,
    CONTEXT_READ, ExtensionContribution, ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER,
    HookContribution, HostServiceRouter, MIDDLEWARE_REGISTER, MODEL_REQUEST, NamedMiddleware,
    PROMPT_MODIFY, RpcMethodContribution, RuntimeAdapter, ServiceCall, ServiceError,
    ServiceHandler, TOOL_INTERCEPT, TOOL_REGISTER,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use loom_script::LuaRuntimeAdapter;
use loom_testing::{assert_conformance_byte_identical, run_hook_and_middleware_conformance};
use serde_json::{Value, json};

const CAPS: &[&str] = &[
    TOOL_REGISTER,
    COMMAND_REGISTER,
    HOOK_REGISTER,
    MIDDLEWARE_REGISTER,
    TOOL_INTERCEPT,
    MODEL_REQUEST,
    CONTEXT_READ,
    PROMPT_MODIFY,
];

fn caps_set() -> BTreeSet<String> {
    CAPS.iter().map(|s| (*s).to_string()).collect()
}

struct NoopRouter;

#[async_trait]
impl HostServiceRouter for NoopRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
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

struct EchoRpcHandler(String);

#[async_trait]
impl ServiceHandler for EchoRpcHandler {
    fn service_name(&self) -> &str {
        &self.0
    }

    fn required_capability(&self, _method: &str) -> Option<&str> {
        None
    }

    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Ok(json!({ "echo": call.params }))
    }
}

fn first_text(messages: &[Message]) -> String {
    messages
        .first()
        .and_then(|m| m.content.first())
        .and_then(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .unwrap_or("")
        .to_string()
}

fn invalid_req(msg: &str, phase: ErrorPhase) -> LoomError {
    LoomError::new(ErrorKind::InvalidRequest, msg).with_phase(phase)
}

struct ConformanceHook;

#[async_trait]
impl Hook for ConformanceHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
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
            "typed_unavailable" => Ok(ToolGate::Unavailable {
                state: "maintenance".to_string(),
                reason: "read-only window".to_string(),
            }),
            "abort_me" => Ok(ToolGate::AbortRun {
                reason: "fatal policy abort".to_string(),
            }),
            "malformed_tool_before" => Err(invalid_req("invalid ToolGate", ErrorPhase::Hook)),
            "sleep_hook" => {
                call.cancel.cancelled().await;
                Err(LoomError::cancel())
            }
            _ => Ok(ToolGate::Allow),
        }
    }

    async fn after_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &ToolCallPayload,
        result: &mut ToolResult,
    ) -> Result<ToolResultAction, LoomError> {
        match call.tool_name.as_str() {
            "continue_result" => Ok(ToolResultAction::Continue),
            "replace_result" => {
                let replaced = ToolResult {
                    content: vec![ContentBlock::text("sanitized")],
                    is_error: false,
                    synthetic: false,
                    error: None,
                    failure: None,
                    structured_output: None,
                };
                *result = replaced.clone();
                Ok(ToolResultAction::Replace(replaced))
            }
            "block_result" => Ok(ToolResultAction::Block {
                reason: "secret leaked".to_string(),
            }),
            "malformed_tool_after" => {
                Err(invalid_req("invalid ToolResultAction", ErrorPhase::Hook))
            }
            _ => Ok(ToolResultAction::Continue),
        }
    }

    async fn before_provider_request(
        &self,
        _ctx: &loom_core::ReadonlyContext,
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
            "malformed_model_request" => Err(invalid_req("invalid Verdict", ErrorPhase::Hook)),
            "sleep_hook" => {
                request.attempt.cancel.cancelled().await;
                Err(LoomError::cancel())
            }
            _ => Ok(Verdict::Continue),
        }
    }

    async fn claim_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &AgentInput,
    ) -> Result<Option<InputClaimed>, LoomError> {
        let text = match input.content.first() {
            Some(ContentBlock::Text { text }) => text.as_str(),
            _ => "",
        };
        match text {
            "claim_handled" => Ok(Some(InputClaimed {
                message: Some("claimed-ack".to_string()),
            })),
            "claim_unclaimed" => Ok(None),
            "malformed_claim_input" => {
                Err(invalid_req("invalid InputClaimOutcome", ErrorPhase::Hook))
            }
            _ => Ok(None),
        }
    }

    async fn on_turn_end(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        turn: usize,
        _continuation_active: bool,
    ) -> Result<TurnEndAction, LoomError> {
        if turn == 999 {
            return Err(invalid_req("invalid TurnEndAction", ErrorPhase::Hook));
        }
        let control = if turn == 1 {
            TurnControl::ForceContinue
        } else {
            TurnControl::Continue
        };
        Ok(TurnEndAction {
            items: Vec::new(),
            entries: Vec::new(),
            reason: None,
            control,
        })
    }

    async fn before_settle(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        continuation_active: bool,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        if continuation_active {
            Ok(None)
        } else {
            Ok(Some(TurnEndAction {
                items: Vec::new(),
                entries: Vec::new(),
                reason: Some("pending verification".to_string()),
                control: TurnControl::ForceContinue,
            }))
        }
    }

    async fn compact_before(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        messages: &[Message],
    ) -> Result<Verdict, LoomError> {
        match first_text(messages).as_str() {
            "deny_compact" => Ok(Verdict::Deny {
                reason: "compact blocked".to_string(),
            }),
            "malformed_compact_before" => Err(invalid_req("invalid Verdict", ErrorPhase::Hook)),
            _ => Ok(Verdict::Continue),
        }
    }

    async fn compact_summary(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        messages: &[Message],
    ) -> Result<Option<String>, LoomError> {
        if first_text(messages) == "skip_summary" {
            Ok(None)
        } else {
            Ok(Some("concise-summary".to_string()))
        }
    }

    async fn model_select(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        match selection.model.as_str() {
            "select_replace" => Ok(ModelSelectionAction::Replace {
                provider: Some("alt".to_string()),
                model: Some("alt-model".to_string()),
                params: None,
            }),
            "select_reject" => Ok(ModelSelectionAction::Reject("model disallowed".to_string())),
            "malformed_model_select" => Err(invalid_req(
                "invalid WireModelSelectionAction",
                ErrorPhase::Hook,
            )),
            _ => Ok(ModelSelectionAction::Continue),
        }
    }

    async fn tool_loadout(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        loadout: &mut ToolLoadout,
    ) -> Result<(), LoomError> {
        if loadout
            .descriptors()
            .first()
            .is_some_and(|d| d.name == "malformed_tool_loadout")
        {
            return Err(invalid_req("unknown tool_loadout action", ErrorPhase::Hook));
        }
        loadout.deny_namespace("secret");
        loadout.activate_namespace("extra");
        Ok(())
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
            "malformed_model_mw" => {
                let err = invalid_req("invalid ModelCallDecision", ErrorPhase::Middleware);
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
                synthetic: false,
                error: None,
                failure: None,
                structured_output: None,
            },
            "mw_error" => {
                let err = LoomError::new(ErrorKind::Permission, "tool mw blocked")
                    .with_retryable(false)
                    .with_phase(ErrorPhase::Middleware);
                ToolResult::with_error(err.clone(), err.message)
            }
            "mw_rewrite_attempt" => {
                let err = invalid_req(
                    "middleware `conformance-mw` cannot rewrite approved tool arguments; use tool.before hook",
                    ErrorPhase::Protocol,
                );
                ToolResult::with_error(err.clone(), err.message)
            }
            "malformed_tool_mw" => {
                let err = invalid_req("invalid ToolCallDecision", ErrorPhase::Middleware);
                ToolResult::with_error(err.clone(), err.message)
            }
            _ => next(call).await,
        }
    }

    async fn compaction(
        &self,
        messages: Vec<Message>,
        next: CompactionNext,
    ) -> Result<String, LoomError> {
        match first_text(&messages).as_str() {
            "override_compact" => Ok("mw-compacted".to_string()),
            "malformed_compact_mw" => {
                Err(invalid_req("invalid compaction", ErrorPhase::Middleware))
            }
            _ => next(messages).await,
        }
    }

    async fn system_prompt(
        &self,
        mut prompt: SystemPrompt,
        next: SystemPromptNext,
    ) -> Result<SystemPrompt, LoomError> {
        if prompt.render().contains("malformed_prompt_mw") {
            return Err(invalid_req("invalid system_prompt", ErrorPhase::Middleware));
        }
        prompt
            .sections
            .push(PromptSection::new("mw-sec", "MW", "injected-by-mw"));
        next(prompt).await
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
        let hook = Arc::new(ConformanceHook);
        let mut contribution = ExtensionContribution::new(self.id(), self.origin());
        contribution.hooks.push(HookContribution::new(
            hook.clone(),
            HookRegistration::new("btc-1")
                .with_stage(-20)
                .with_once(false)
                .with_timeout(Duration::from_millis(2500))
                .with_point(HookPoint::ToolBefore),
            [HookPoint::ToolBefore],
        ));
        contribution.hooks.push(HookContribution::new(
            hook.clone(),
            HookRegistration::new("atc-1")
                .with_stage(10)
                .with_once(false)
                .with_timeout(Duration::from_millis(2500))
                .with_point(HookPoint::ToolAfter),
            [HookPoint::ToolAfter],
        ));
        for point in [
            HookPoint::ModelRequest,
            HookPoint::InputClaim,
            HookPoint::TurnEnd,
            HookPoint::RunBeforeSettle,
            HookPoint::CompactBefore,
            HookPoint::CompactSummary,
            HookPoint::ModelSelect,
            HookPoint::ToolLoadout,
        ] {
            contribution
                .hooks
                .push(HookContribution::for_point(point, hook.clone()));
        }
        contribution.middlewares.push(NamedMiddleware::new(
            "conformance-mw",
            Arc::new(ConformanceMiddleware),
        ));
        contribution.rpc_methods.push(RpcMethodContribution::new(
            self.id(),
            "echo_rpc",
            None,
            Arc::new(EchoRpcHandler(self.id().to_string())),
        ));
        Ok(contribution)
    }
}

const LUA_CONFORMANCE_SCRIPT: &str = r#"
local function first_text(messages)
    if messages and messages[1] and messages[1].content and messages[1].content[1] then
        return messages[1].content[1].text or ""
    end
    return ""
end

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
    elseif event.tool_name == "typed_unavailable" then
        return { action = "unavailable", state = "maintenance", reason = "read-only window" }
    elseif event.tool_name == "abort_me" then
        return { action = "abort_run", reason = "fatal policy abort" }
    elseif event.tool_name == "malformed_tool_before" then
        return { action = "not_a_gate" }
    elseif event.tool_name == "sleep_hook" then
        while true do end
    end
    return { action = "allow" }
end, { name = "btc-1", stage = -20, once = false, timeout_ms = 2500 })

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
    elseif event.tool_name == "malformed_tool_after" then
        return { action = "invalid_action" }
    end
    return { action = "continue" }
end, { name = "atc-1", stage = 10, once = false, timeout_ms = 2500 })

loom.on("before_provider_request", function(event)
    if event.model == "verdict_continue" then
        return { action = "continue" }
    elseif event.model == "verdict_deny" then
        return { action = "deny", reason = "model blocked" }
    elseif event.model == "verdict_ask" then
        return { action = "ask", reason = "model ask" }
    elseif event.model == "malformed_model_request" then
        return { action = "invalid_verdict" }
    elseif event.model == "sleep_hook" then
        while true do end
    end
    return { action = "continue" }
end)

loom.on("claim_input", function(event)
    if event.input == "claim_handled" then
        return { action = "handled", message = "claimed-ack" }
    elseif event.input == "malformed_claim_input" then
        return { action = "bogus_claim" }
    end
    return { action = "unclaimed" }
end)

loom.on("on_turn_end", function(event)
    if event.turn == 999 then
        return { control = "invalid_control" }
    elseif event.turn == 1 then
        return { items = {}, control = "force_continue" }
    end
    return { items = {}, control = "continue" }
end)

loom.on("before_settle", function(event)
    if event.continuation_active then
        return nil
    end
    return { items = {}, control = "force_continue", reason = "pending verification" }
end)

loom.on("compact_before", function(event)
    local text = first_text(event.messages)
    if text == "deny_compact" then
        return { action = "deny", reason = "compact blocked" }
    elseif text == "malformed_compact_before" then
        return { action = "invalid_compact" }
    end
    return { action = "continue" }
end)

loom.on("compact_summary", function(event)
    if first_text(event.messages) == "skip_summary" then
        return nil
    end
    return { summary = "concise-summary" }
end)

loom.on("model_select", function(event)
    if event.model == "select_replace" then
        return { action = "replace", provider = "alt", model = "alt-model" }
    elseif event.model == "select_reject" then
        return { action = "reject", reason = "model disallowed" }
    elseif event.model == "malformed_model_select" then
        return { action = "invalid_select" }
    end
    return { action = "continue" }
end)

loom.on("tool_loadout", function(event)
    if event.descriptors and event.descriptors[1] and event.descriptors[1].name == "malformed_tool_loadout" then
        return { unknown_patch = { "x" } }
    end
    return {
        deny_namespaces = { "secret" },
        activate_namespaces = { "extra" }
    }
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
        elseif req.model == "malformed_model_mw" then
            return { action = "short_circuit" }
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
        elseif call.tool_name == "malformed_tool_mw" then
            return { action = "bogus_tool_mw" }
        end
        return { action = "proceed" }
    end,
    compaction = function(event)
        local text = first_text(event.messages)
        if text == "override_compact" then
            return { result = "mw-compacted" }
        elseif text == "malformed_compact_mw" then
            return { bad = true }
        end
        return nil
    end,
    system_prompt = function(event)
        if event.prompt and string.find(event.prompt, "malformed_prompt_mw", 1, true) then
            return { bad = true }
        end
        local sections = event.sections or {}
        table.insert(sections, { id = "mw-sec", title = "MW", body = "injected-by-mw" })
        return { sections = sections }
    end
})

loom.register_rpc_method("echo_rpc", function(params)
    return { echo = params }
end)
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
        config: Value::Null,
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
        config: Value::Null,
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
        config: Value::Null,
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

    // Verify stale generation rejection after shutdown.
    native_gen.shutdown(Duration::from_secs(1)).await.unwrap();
    lua_gen.shutdown(Duration::from_secs(1)).await.unwrap();
    rpc_gen.shutdown(Duration::from_secs(1)).await.unwrap();

    let lua_hook = lua_gen
        .contributions()
        .hooks()
        .find(|h| h.has_point(HookPoint::ToolBefore))
        .unwrap()
        .hook
        .clone();
    let rpc_hook = rpc_gen
        .contributions()
        .hooks()
        .find(|h| h.has_point(HookPoint::ToolBefore))
        .unwrap()
        .hook
        .clone();
    let make_probe = || ToolCallPayload {
        call_id: "stale-1".to_string(),
        tool_name: "typed_allow".to_string(),
        arguments: json!({}),
        cancel: CancellationToken::new(),
        spec: loom_core::ToolSpec {
            name: "typed_allow".to_string(),
            description: String::new(),
            parameters: json!({ "type": "object" }),
            timeout: None,
            execution_mode: loom_core::ExecutionMode::Parallel,
            exposure: loom_core::ToolExposure::Direct,
            namespace: None,
            default_active: true,
            annotations: loom_core::ToolAnnotations::default(),
            result_compactability: loom_core::ResultCompactability::Default,
        },
        origin: None,
        namespace: None,
        exposure: loom_core::ToolExposure::Direct,
        annotations: loom_core::ToolAnnotations::default(),
        read_only: false,
    };
    assert!(
        lua_hook
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut make_probe())
            .await
            .is_err()
    );
    assert!(
        rpc_hook
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut make_probe())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn support_matrix_rejects_unsupported_lua_compaction_capability_at_load() {
    let lua_dir = tempfile::tempdir().expect("tempdir");
    let ext_dir = lua_dir.path().join("lua-compact");
    std::fs::create_dir_all(&ext_dir).unwrap();
    std::fs::write(ext_dir.join("main.lua"), "-- empty").unwrap();
    let spec = ExtensionLoadSpec {
        id: "lua-compact".to_string(),
        origin: ExtensionOrigin::extension("lua-compact"),
        manifest: AbiManifest {
            id: "lua-compact".to_string(),
            name: "lua-compact".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("lua".to_string()),
            entry: Some("main.lua".to_string()),
            requires: vec![COMPACTION_REGISTER.to_string()],
            ..AbiManifest::default()
        },
        root_dir: Some(ext_dir),
        config: Value::Null,
        consented_capabilities: None,
    };
    let host = CompositeExtensionHost::builder()
        .with_adapter(Arc::new(LuaRuntimeAdapter::new()))
        .with_capabilities([COMPACTION_REGISTER])
        .build();
    let source = InMemoryExtensionSource::new(vec![spec]);
    let report = host
        .load(&source, AbiExecutionScope::root("matrix-test"))
        .await
        .unwrap();
    assert_eq!(report.load_errors.len(), 1);
    assert!(
        report.load_errors[0].message.contains(COMPACTION_REGISTER),
        "unexpected error: {}",
        report.load_errors[0].message
    );
}
