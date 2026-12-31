//! Secondary-host Native + RPC cross-runtime conformance suite (zero
//! `loom-coding-agent` and zero `loom-script` dependencies).

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    AgentInput, ContentBlock, ErrorKind, ErrorPhase, Hook, HookPoint, HookRegistration,
    InputClaimed, LoomError, Message, Middleware, MiddlewareContext, ModelEvent, ModelRequest,
    ModelSelectionAction, ModelSelectionContext, ModelStream, Next, ToolCallContext,
    ToolCallPayload, ToolGate, ToolLoadout, ToolResult, ToolResultAction, TurnControl,
    TurnEndAction, Verdict,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, AdapterGeneration, AdapterPreview,
    COMMAND_REGISTER, COMPACTION_REGISTER, CONTEXT_READ, ExtensionContribution, ExtensionLoadSpec,
    ExtensionOrigin, HOOK_REGISTER, HookContribution, HostServiceRouter, MIDDLEWARE_REGISTER,
    MODEL_REQUEST, NamedMiddleware, PROMPT_MODIFY, RpcMethodContribution, RuntimeAdapter,
    RuntimeSupportMatrix, ServiceCall, ServiceError, ServiceHandler, TOOL_INTERCEPT, TOOL_REGISTER,
};
use loom_ext_host::{
    CompositeExtensionHost, InMemoryExtensionSource, NativeExtension, StaticRustAdapter,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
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

struct NoopRouter;

#[async_trait]
impl HostServiceRouter for NoopRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        Err(ServiceError::NotFound(call.service))
    }
    fn supports_service(&self, _service: &str) -> bool {
        false
    }
    fn service_names(&self) -> Vec<String> {
        Vec::new()
    }
}

struct EchoRpc(String);

#[async_trait]
impl ServiceHandler for EchoRpc {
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

struct SecondaryConformanceHook;

#[async_trait]
impl Hook for SecondaryConformanceHook {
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
            _ => Ok(Verdict::Continue),
        }
    }

    async fn claim_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &AgentInput,
    ) -> Result<Option<InputClaimed>, LoomError> {
        match input.content.first() {
            Some(ContentBlock::Text { text }) if text == "claim_handled" => {
                Ok(Some(InputClaimed {
                    message: Some("claimed-ack".to_string()),
                }))
            }
            Some(ContentBlock::Text { text }) if text == "malformed_claim_input" => {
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
        Ok(TurnEndAction {
            items: Vec::new(),
            control: if turn == 1 {
                TurnControl::ForceContinue
            } else {
                TurnControl::Continue
            },
            reason: None,
            entries: Vec::new(),
        })
    }

    async fn before_settle(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        active: bool,
    ) -> Result<Option<TurnEndAction>, LoomError> {
        Ok((!active).then_some(TurnEndAction {
            items: Vec::new(),
            control: TurnControl::ForceContinue,
            reason: Some("pending verification".to_string()),
            entries: Vec::new(),
        }))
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
            "malformed_model_select" => Err(invalid_req("invalid model_select", ErrorPhase::Hook)),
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

struct SecondaryConformanceMiddleware;

#[async_trait]
impl Middleware for SecondaryConformanceMiddleware {
    async fn model_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        mut request: ModelRequest,
        next: Next<ModelRequest, ModelStream>,
    ) -> ModelStream {
        match request.model.as_str() {
            "mw_proceed_patch" => {
                request.model = "patched-model".to_string();
                request.system = Some("patched-sys".to_string());
                match next.call(request).await {
                    Ok(stream) => stream,
                    Err(err) => {
                        futures::stream::once(async move { ModelEvent::Error(err) }).boxed()
                    }
                }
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
            _ => match next.call(request).await {
                Ok(stream) => stream,
                Err(err) => futures::stream::once(async move { ModelEvent::Error(err) }).boxed(),
            },
        }
    }

    async fn tool_call(
        &self,
        _ctx: &MiddlewareContext<'_>,
        call: ToolCallContext,
        next: Next<ToolCallContext, ToolResult>,
    ) -> ToolResult {
        match call.tool_name.as_str() {
            "mw_proceed" => match next.call(call).await {
                Ok(result) => result,
                Err(err) => ToolResult::with_error(err.clone(), err.message),
            },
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
                    "middleware `sec-mw` cannot rewrite approved tool arguments; use tool.before hook",
                    ErrorPhase::Protocol,
                );
                ToolResult::with_error(err.clone(), err.message)
            }
            "malformed_tool_mw" => {
                let err = invalid_req("invalid ToolCallDecision", ErrorPhase::Middleware);
                ToolResult::with_error(err.clone(), err.message)
            }
            _ => match next.call(call).await {
                Ok(result) => result,
                Err(err) => ToolResult::with_error(err.clone(), err.message),
            },
        }
    }
}

struct SecondaryConformanceExt;

#[async_trait]
impl NativeExtension for SecondaryConformanceExt {
    fn id(&self) -> &str {
        "sec-conf"
    }
    fn origin(&self) -> ExtensionOrigin {
        ExtensionOrigin::extension("sec-conf")
    }
    fn manifest(&self) -> AbiManifest {
        AbiManifest {
            id: "sec-conf".to_string(),
            name: "sec-conf".to_string(),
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
        let hook = Arc::new(SecondaryConformanceHook);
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
            "sec-mw",
            Arc::new(SecondaryConformanceMiddleware),
        ));
        contribution.rpc_methods.push(RpcMethodContribution::new(
            self.id(),
            "echo_rpc",
            None,
            Arc::new(EchoRpc(self.id().to_string())),
        ));
        Ok(contribution)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn secondary_host_native_and_rpc_conformance_is_byte_identical() {
    let caps: BTreeSet<String> = CAPS.iter().map(|s| (*s).to_string()).collect();
    let router: Arc<dyn HostServiceRouter> = Arc::new(NoopRouter);

    let native_adapter = StaticRustAdapter::new();
    native_adapter.register(Arc::new(SecondaryConformanceExt));
    let native_gen = native_adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            native_adapter.extension_specs(),
            caps.clone(),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(native_gen.load_errors().is_empty());
    let native_report = run_hook_and_middleware_conformance("native", native_gen.as_ref()).await;

    let exe_name = format!("loom-rpc-fixture{}", std::env::consts::EXE_SUFFIX);
    let rpc_bin = std::env::current_exe()
        .ok()
        .and_then(|p| {
            p.parent()
                .and_then(|p| p.parent())
                .map(|d| d.join(&exe_name))
        })
        .filter(|p| p.is_file())
        .unwrap_or_else(|| {
            let status = std::process::Command::new(env!("CARGO"))
                .args([
                    "build",
                    "--quiet",
                    "-p",
                    "loom-ext-rpc",
                    "--bin",
                    "loom-rpc-fixture",
                ])
                .status()
                .expect("build loom-rpc-fixture");
            assert!(status.success());
            std::env::current_exe()
                .unwrap()
                .parent()
                .unwrap()
                .parent()
                .unwrap()
                .join(&exe_name)
        });
    let rpc_spec = ExtensionLoadSpec {
        id: "rpc-sec-conf".to_string(),
        origin: ExtensionOrigin::extension("rpc-sec-conf"),
        manifest: AbiManifest {
            id: "rpc-sec-conf".to_string(),
            name: "rpc-sec-conf".to_string(),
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
    let rpc_gen = RpcRuntimeAdapter::new()
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![rpc_spec],
            caps,
            router,
        ))
        .await
        .unwrap();
    assert!(
        rpc_gen.load_errors().is_empty(),
        "{:?}",
        rpc_gen.load_errors()
    );
    let rpc_report = run_hook_and_middleware_conformance("rpc", rpc_gen.as_ref()).await;

    assert_conformance_byte_identical(&[&native_report, &rpc_report]);
    native_gen.shutdown(Duration::from_secs(1)).await.unwrap();
    rpc_gen.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn support_matrix_rejects_unsupported_capability_before_load() {
    struct RestrictedAdapter;

    #[async_trait]
    impl RuntimeAdapter for RestrictedAdapter {
        fn runtime_kind(&self) -> &str {
            "restricted"
        }
        fn support_matrix(&self) -> RuntimeSupportMatrix {
            RuntimeSupportMatrix {
                supports_compaction_handler: false,
                unsupported_capabilities: [COMPACTION_REGISTER.to_string()].into_iter().collect(),
                ..RuntimeSupportMatrix::full()
            }
        }
        async fn preview(
            &self,
            _specs: &[ExtensionLoadSpec],
            _caps: &BTreeSet<String>,
        ) -> Result<AdapterPreview, LoomError> {
            Ok(AdapterPreview::default())
        }
        async fn load_generation(
            &self,
            _request: loom_ext::abi::LoadGenerationRequest,
        ) -> Result<Box<dyn AdapterGeneration>, LoomError> {
            panic!("load_generation must not run when support_matrix rejects capability");
        }
    }

    let restricted_spec = ExtensionLoadSpec {
        id: "needs-compaction".to_string(),
        origin: ExtensionOrigin::extension("needs-compaction"),
        manifest: AbiManifest {
            id: "needs-compaction".to_string(),
            name: "needs-compaction".to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some("restricted".to_string()),
            requires: vec![COMPACTION_REGISTER.to_string()],
            ..AbiManifest::default()
        },
        root_dir: None,
        config: Value::Null,
        consented_capabilities: None,
    };
    let host = CompositeExtensionHost::builder()
        .with_adapter(Arc::new(RestrictedAdapter))
        .with_capabilities([COMPACTION_REGISTER])
        .build();
    let report = host
        .load(
            &InMemoryExtensionSource::new(vec![restricted_spec]),
            AbiExecutionScope::root("matrix-sec"),
        )
        .await
        .unwrap();
    assert_eq!(report.load_errors.len(), 1);
    assert!(report.load_errors[0].message.contains(COMPACTION_REGISTER));
}
