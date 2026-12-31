use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ErrorPhase, ExecutionControl, ExecutionMode,
    ExecutionRef, Message, MiddlewareContext, MiddlewarePoint, ModelAttemptContext, ModelEvent,
    ModelParams, ModelRequest, Next, ToolAnnotations, ToolCallContext, ToolCallPayload,
    ToolContext, ToolDescriptor, ToolExposure, ToolGate, ToolLoadout, ToolOrigin, ToolResult,
    ToolResultAction, ToolSpec, TurnControl, Verdict,
};
use loom_ext::abi::{
    ABI_API_VERSION, AbiExecutionScope, AbiManifest, COMMAND_REGISTER, CONTEXT_READ, CallLease,
    CommandContext, ExtensionLoadSpec, ExtensionOrigin, HOOK_REGISTER, HostServiceRouter,
    MIDDLEWARE_REGISTER, MODEL_REQUEST, RuntimeAdapter, ServiceCall, ServiceError, TOOL_INTERCEPT,
    TOOL_REGISTER,
};
use loom_ext_rpc::{RPC_RUNTIME_KIND, RpcRuntimeAdapter};
use serde_json::{Value, json};

const CAPS: &[&str] = &[
    TOOL_REGISTER,
    COMMAND_REGISTER,
    HOOK_REGISTER,
    MIDDLEWARE_REGISTER,
    CONTEXT_READ,
    TOOL_INTERCEPT,
    MODEL_REQUEST,
    "echo:use",
];

fn caps(tokens: &[&str]) -> BTreeSet<String> {
    tokens.iter().map(|s| (*s).to_string()).collect()
}

fn parity_spec(id: &str, init_mode: &str) -> ExtensionLoadSpec {
    ExtensionLoadSpec {
        id: id.to_string(),
        origin: ExtensionOrigin::extension(id),
        manifest: AbiManifest {
            id: id.to_string(),
            name: id.to_string(),
            version: "0.1.0".to_string(),
            api_version: ABI_API_VERSION,
            runtime: Some(RPC_RUNTIME_KIND.to_string()),
            runtime_config: json!({
                "command": [env!("CARGO_BIN_EXE_loom-rpc-fixture")],
                "args": ["--v2", "--v2-init-mode", init_mode],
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
    }
}

struct LeaseCheckingRouter {
    expected_lease: CallLease,
    authoritative_scope: AbiExecutionScope,
}

#[async_trait]
impl HostServiceRouter for LeaseCheckingRouter {
    async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
        let Some(lease) = call.lease else {
            return Err(ServiceError::LeaseInvalid {
                reason: "missing call lease".to_string(),
            });
        };
        if lease != self.expected_lease {
            return Err(ServiceError::LeaseInvalid {
                reason: "unknown call lease".to_string(),
            });
        }
        Ok(json!({ "session_id": self.authoritative_scope.session_id }))
    }

    fn supports_service(&self, service: &str) -> bool {
        service == "echo_session"
    }

    fn service_names(&self) -> Vec<String> {
        vec!["echo_session".to_string()]
    }
}

fn make_tool_payload(name: &str) -> ToolCallPayload {
    ToolCallPayload {
        call_id: format!("c-{name}"),
        tool_name: name.to_string(),
        arguments: json!({ "a": 1 }),
        cancel: CancellationToken::new(),
        spec: ToolSpec {
            name: name.to_string(),
            description: "test".to_string(),
            parameters: json!({ "type": "object" }),
            timeout: Some(Duration::from_millis(200)),
            execution_mode: ExecutionMode::Parallel,
            exposure: ToolExposure::Direct,
            namespace: Some("ns".to_string()),
            default_active: true,
            annotations: ToolAnnotations::default(),
            result_compactability: loom_core::ResultCompactability::Default,
        },
        origin: Some(ToolOrigin::extension("ext-parity")),
        namespace: Some("ns".to_string()),
        exposure: ToolExposure::Direct,
        annotations: ToolAnnotations::default(),
        read_only: false,
    }
}

fn text_of(result: &ToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn handshake_rejects_unsupported_middleware_point() {
    let router = Arc::new(LeaseCheckingRouter {
        expected_lease: CallLease::new("rpc-lease-token-5"),
        authoritative_scope: AbiExecutionScope::root("lease-session"),
    });
    let adapter = RpcRuntimeAdapter::new();
    let spec = parity_spec("rpc-bad-mw", "unsupported-mw-point");
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(CAPS),
            router,
        ))
        .await
        .unwrap();
    assert_eq!(generation.load_errors().len(), 1);
    assert!(
        generation.load_errors()[0]
            .message
            .contains("unsupported RPC middleware point `bogus_point`"),
        "unexpected error: {}",
        generation.load_errors()[0].message
    );
}

#[tokio::test]
async fn rpc_parity_leases_typed_hooks_middleware_and_cancel() {
    let scope = AbiExecutionScope::root("lease-session");
    let lease = CallLease::new("rpc-lease-token-5");
    let router = Arc::new(LeaseCheckingRouter {
        expected_lease: lease.clone(),
        authoritative_scope: scope.clone(),
    });

    let adapter =
        RpcRuntimeAdapter::new().with_default_scope(AbiExecutionScope::root("wrong-root"));
    let spec = parity_spec("rpc-parity", "parity");
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            5,
            vec![spec],
            caps(CAPS),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );

    let leased = generation.scoped_contributions(
        loom_ext::abi::ScopedContributionsRequest::new(scope.clone())
            .with_lease("rpc-parity", lease),
    );
    let echo_lease = leased
        .tools()
        .find(|t| t.tool.name() == "echo_lease")
        .unwrap()
        .tool
        .clone();

    // Valid lease resolves authoritative scope even when plugin spoofs scope.
    let res = echo_lease
        .execute(
            json!({
                "service": "echo_session",
                "method": "ping",
                "params": {},
                "spoof_scope": { "session_id": "evil-session" }
            }),
            ToolContext {
                call_id: "lease-1".to_string(),
                tool_name: "echo_lease".to_string(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(!res.is_error, "{:?}", res.error);
    let out = res.structured_output().unwrap();
    assert_eq!(out["saw_lease"], json!(true));
    assert_eq!(out["result"]["session_id"], json!("lease-session"));

    // Invalid lease fails closed with LeaseInvalid.
    let bad = echo_lease
        .execute(
            json!({
                "service": "echo_session",
                "method": "ping",
                "params": {},
                "override_lease": "forged-token"
            }),
            ToolContext {
                call_id: "lease-bad".to_string(),
                tool_name: "echo_lease".to_string(),
                cancel: CancellationToken::new(),
                ..Default::default()
            },
        )
        .await;
    assert!(bad.is_error);
    assert_eq!(
        bad.structured_output().unwrap()["service_error"]["data"]["code"],
        json!("lease_invalid")
    );

    // Typed hooks (one HookContribution per declared handler): ToolCallPayload, ToolGate::{Rewrite, AbortRun, Ask, DenyToModel}, ToolResultAction::{Block, Replace}, Verdict, TurnEndAction, tool_loadout.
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
    let model_req_hook = hook_for(loom_core::HookPoint::ModelRequest);
    let turn_end_hook = hook_for(loom_core::HookPoint::TurnEnd);
    let loadout_hook = hook_for(loom_core::HookPoint::ToolLoadout);

    let ctx = loom_core::ReadonlyContext::default();
    let mut rewrite_call = make_tool_payload("typed_rewrite");
    let gate = before_tool
        .before_tool_call(&ctx, &mut rewrite_call)
        .await
        .unwrap();
    assert!(matches!(gate, ToolGate::Rewrite { .. }));
    assert_eq!(rewrite_call.arguments["has_spec"], json!(true));
    assert_eq!(rewrite_call.arguments["has_origin"], json!(true));
    assert_eq!(rewrite_call.arguments["has_namespace"], json!(true));
    assert_eq!(rewrite_call.arguments["has_exposure"], json!(true));
    assert_eq!(rewrite_call.arguments["has_annotations"], json!(true));
    assert_eq!(rewrite_call.arguments["saw_lease"], json!(true));

    assert_eq!(
        before_tool
            .before_tool_call(&ctx, &mut make_tool_payload("abort_me"))
            .await
            .unwrap(),
        ToolGate::AbortRun {
            reason: "fatal policy abort".to_string()
        }
    );
    assert_eq!(
        before_tool
            .before_tool_call(&ctx, &mut make_tool_payload("typed_ask"))
            .await
            .unwrap(),
        ToolGate::Ask {
            reason: "confirm action".to_string()
        }
    );
    assert_eq!(
        before_tool
            .before_tool_call(&ctx, &mut make_tool_payload("typed_deny"))
            .await
            .unwrap(),
        ToolGate::DenyToModel {
            reason: "nope".to_string()
        }
    );

    let mut res_to_block = ToolResult::text("secret");
    assert_eq!(
        after_tool
            .after_tool_call(&ctx, &make_tool_payload("block_result"), &mut res_to_block)
            .await
            .unwrap(),
        ToolResultAction::Block {
            reason: "secret leaked".to_string()
        }
    );
    let mut res_to_replace = ToolResult::text("raw");
    let replaced = after_tool
        .after_tool_call(
            &ctx,
            &make_tool_payload("replace_result"),
            &mut res_to_replace,
        )
        .await
        .unwrap();
    assert!(matches!(replaced, ToolResultAction::Replace(_)));
    assert_eq!(text_of(&res_to_replace), "sanitized");

    let mut req_deny = ModelRequest {
        model: "verdict_deny".to_string(),
        attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    assert_eq!(
        model_req_hook
            .before_provider_request(&ctx, &mut req_deny)
            .await
            .unwrap(),
        Verdict::Deny {
            reason: "model blocked".to_string()
        }
    );

    let turn_action = turn_end_hook.on_turn_end(&ctx, 1, false).await.unwrap();
    assert_eq!(turn_action.control, TurnControl::ForceContinue);
    let turn_action_2 = turn_end_hook.on_turn_end(&ctx, 2, true).await.unwrap();
    assert_eq!(turn_action_2.control, TurnControl::Continue);

    let descriptors = vec![
        ToolDescriptor {
            name: "s1".to_string(),
            description: String::new(),
            namespace: Some("secret".to_string()),
            exposure: ToolExposure::Direct,
            origin: ToolOrigin::Builtin,
            groups: Vec::new(),
            default_active: true,
            read_only: true,
            annotations: ToolAnnotations::default(),
        },
        ToolDescriptor {
            name: "e1".to_string(),
            description: String::new(),
            namespace: Some("extra".to_string()),
            exposure: ToolExposure::Deferred,
            origin: ToolOrigin::Builtin,
            groups: Vec::new(),
            default_active: false,
            read_only: true,
            annotations: ToolAnnotations::default(),
        },
    ];
    let mut loadout = ToolLoadout::new(descriptors, Vec::new());
    loadout_hook.tool_loadout(&ctx, &mut loadout).await.unwrap();
    let hook = before_tool;
    assert!(!loadout.active_tools().contains(&"s1".to_string()));
    assert!(loadout.active_tools().contains(&"e1".to_string()));

    let metadata_descriptors = vec![
        ToolDescriptor {
            name: "inspect_metadata".to_string(),
            description: "reads state".to_string(),
            namespace: Some("core".to_string()),
            exposure: ToolExposure::Direct,
            origin: ToolOrigin::Extension("ext-a".to_string()),
            groups: vec!["inspection".to_string()],
            default_active: true,
            read_only: true,
            annotations: ToolAnnotations {
                read_only_hint: true,
                ..ToolAnnotations::default()
            },
        },
        ToolDescriptor {
            name: "edit_file".to_string(),
            description: "mutates files".to_string(),
            namespace: Some("fs".to_string()),
            exposure: ToolExposure::Direct,
            origin: ToolOrigin::Builtin,
            groups: vec!["edits".to_string()],
            default_active: true,
            read_only: false,
            annotations: ToolAnnotations {
                read_only_hint: false,
                file_edit_hint: true,
                ..ToolAnnotations::default()
            },
        },
        ToolDescriptor {
            name: "hide_me".to_string(),
            description: "nested only".to_string(),
            namespace: None,
            exposure: ToolExposure::Direct,
            origin: ToolOrigin::Builtin,
            groups: Vec::new(),
            default_active: true,
            read_only: true,
            annotations: ToolAnnotations {
                read_only_hint: true,
                ..ToolAnnotations::default()
            },
        },
    ];
    let mut metadata_loadout = ToolLoadout::new(metadata_descriptors, Vec::new());
    loadout_hook
        .tool_loadout(&ctx, &mut metadata_loadout)
        .await
        .unwrap();
    assert!(!metadata_loadout.is_available("edit_file"));
    assert!(metadata_loadout.is_declaration_hidden("hide_me"));
    assert!(!metadata_loadout.is_active("hide_me"));
    assert_eq!(
        metadata_loadout.description_override("inspect_metadata"),
        Some("ro:extension:ext-a:inspection:reads state")
    );

    // Shared middleware decisions: model_call & pre-call tool_call.
    let mw = leased.middlewares().next().unwrap().middleware.clone();

    let mw_exec = ExecutionRef::new("rpc-s1", "a", "i");
    let mw_ctrl = ExecutionControl::default();
    let mw_model_ctx =
        MiddlewareContext::new(&mw_exec, &mw_ctrl, None, MiddlewarePoint::ModelCall, 1);
    let mw_tool_ctx =
        MiddlewareContext::new(&mw_exec, &mw_ctrl, None, MiddlewarePoint::ToolCall, 1);

    let mut stream = mw
        .model_call(
            &mw_model_ctx,
            ModelRequest {
                model: "mw_proceed_patch".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "rpc", 1, |r: ModelRequest| {
                assert_eq!(r.model, "patched-model");
                assert_eq!(r.system.as_deref(), Some("patched-sys"));
                Box::pin(async {
                    Box::pin(futures::stream::once(async {
                        ModelEvent::Message(Message::assistant_text("ok"))
                    })) as loom_core::ModelStream
                })
            }),
        )
        .await;
    assert!(matches!(stream.next().await, Some(ModelEvent::Message(_))));

    let mut sc_stream = mw
        .model_call(
            &mw_model_ctx,
            ModelRequest {
                model: "mw_short_circuit".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "rpc", 1, |_| {
                panic!("next must not be called on short_circuit")
            }),
        )
        .await;
    match sc_stream.next().await {
        Some(ModelEvent::Message(msg)) => assert!(
            msg.content
                .iter()
                .any(|b| matches!(b, ContentBlock::Text { text } if text == "short-circuited"))
        ),
        other => panic!("unexpected event: {other:?}"),
    }

    let mut err_stream = mw
        .model_call(
            &mw_model_ctx,
            ModelRequest {
                model: "mw_typed_error".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "rpc", 1, |_| {
                panic!("next must not be called on error")
            }),
        )
        .await;
    match err_stream.next().await {
        Some(ModelEvent::Error(err)) => {
            assert_eq!(err.kind, ErrorKind::Permission);
            assert_eq!(err.phase, Some(ErrorPhase::Middleware));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // tool_call middleware: proceed, short_circuit, error, reject rewrite.
    let proceed_res = mw
        .tool_call(
            &mw_tool_ctx,
            ToolCallContext::new(
                "tc-1",
                "mw_proceed",
                json!({ "x": 1 }),
                CancellationToken::new(),
            ),
            Next::new(MiddlewarePoint::ToolCall, "rpc", 1, |_| {
                Box::pin(async { ToolResult::text("from-body") })
            }),
        )
        .await;
    assert_eq!(text_of(&proceed_res), "from-body");

    let sc_res = mw
        .tool_call(
            &mw_tool_ctx,
            ToolCallContext::new(
                "tc-2",
                "mw_short_circuit",
                json!({}),
                CancellationToken::new(),
            ),
            Next::new(MiddlewarePoint::ToolCall, "rpc", 1, |_| {
                panic!("next must not be called on short_circuit")
            }),
        )
        .await;
    assert_eq!(text_of(&sc_res), "cached-result");

    let err_res = mw
        .tool_call(
            &mw_tool_ctx,
            ToolCallContext::new("tc-3", "mw_error", json!({}), CancellationToken::new()),
            Next::new(MiddlewarePoint::ToolCall, "rpc", 1, |_| {
                panic!("next must not be called on error")
            }),
        )
        .await;
    assert!(err_res.is_error);
    assert_eq!(err_res.error.unwrap().kind, ErrorKind::Permission);

    let rewrite_err = mw
        .tool_call(
            &mw_tool_ctx,
            ToolCallContext::new(
                "tc-4",
                "mw_rewrite_attempt",
                json!({ "safe": true }),
                CancellationToken::new(),
            ),
            Next::new(MiddlewarePoint::ToolCall, "rpc", 1, |_| {
                panic!("next must not be called on rewrite attempt")
            }),
        )
        .await;
    assert!(rewrite_err.is_error);
    assert!(
        text_of(&rewrite_err).contains("cannot rewrite approved tool arguments"),
        "unexpected rewrite error: {}",
        text_of(&rewrite_err)
    );

    // $/cancel sent on hook and middleware cancellation.
    let hook_cancel = CancellationToken::new();
    let hook_cancel_clone = hook_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        hook_cancel_clone.cancel();
    });
    let mut sleep_hook = make_tool_payload("sleep_hook");
    sleep_hook.cancel = hook_cancel;
    let started = Instant::now();
    let hook_err = hook
        .before_tool_call(&ctx, &mut sleep_hook)
        .await
        .unwrap_err();
    assert_eq!(hook_err.kind, ErrorKind::Cancelled);
    assert!(started.elapsed() < Duration::from_secs(1));

    let mw_cancel = CancellationToken::new();
    let mw_cancel_clone = mw_cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        mw_cancel_clone.cancel();
    });
    let started = Instant::now();
    let mut mw_stream = mw
        .model_call(
            &mw_model_ctx,
            ModelRequest {
                model: "sleep_mw".to_string(),
                params: ModelParams::default(),
                attempt: ModelAttemptContext::from_cancel(mw_cancel),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "rpc", 1, |_| {
                panic!("next must not run after cancel")
            }),
        )
        .await;
    match mw_stream.next().await {
        Some(ModelEvent::Error(err)) => assert_eq!(err.kind, ErrorKind::Cancelled),
        other => panic!("expected cancelled error, got {other:?}"),
    }
    assert!(started.elapsed() < Duration::from_secs(1));

    let cancels_cmd = generation
        .contributions()
        .commands()
        .find(|c| c.spec().name == "cancels")
        .unwrap()
        .clone();
    tokio::time::sleep(Duration::from_millis(30)).await;
    let cancels_json: Vec<String> = serde_json::from_str(
        &cancels_cmd
            .execute(
                "",
                CommandContext {
                    scope,
                    cancel: CancellationToken::new(),
                },
            )
            .await
            .unwrap()
            .output
            .unwrap(),
    )
    .unwrap();
    assert!(
        cancels_json
            .iter()
            .any(|id| id.starts_with("c-sleep_hook-before-tool-")),
        "expected hook cancel in {cancels_json:?}"
    );
    assert!(
        cancels_json.iter().any(|id| id.contains("model_call")),
        "expected middleware cancel in {cancels_json:?}"
    );

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn rpc_supports_providers_subagents_session_mutations_compaction_and_hook_metadata() {
    let full_caps: &[&str] = &[
        TOOL_REGISTER,
        COMMAND_REGISTER,
        HOOK_REGISTER,
        MIDDLEWARE_REGISTER,
        loom_ext::abi::PROVIDER_REGISTER,
        loom_ext::abi::SUBAGENT_REGISTER,
        loom_ext::abi::COMPACTION_REGISTER,
        loom_ext::abi::CONTEXT_READ,
        loom_ext::abi::PROMPT_MODIFY,
        loom_ext::abi::MODEL_REQUEST,
        loom_ext::abi::TOOL_INTERCEPT,
    ];
    let mut spec = parity_spec("rpc-full-contrib", "full-contributions");
    spec.manifest.requires = full_caps.iter().map(|s| (*s).to_string()).collect();
    let router = Arc::new(LeaseCheckingRouter {
        expected_lease: CallLease::new("tok"),
        authoritative_scope: AbiExecutionScope::root("full-sess"),
    });
    let adapter = RpcRuntimeAdapter::new();
    let matrix = adapter.support_matrix();
    assert!(matrix.supports_providers);
    assert!(matrix.supports_subagents);
    assert!(matrix.supports_session_mutations);
    assert!(matrix.supports_compaction_handler);
    assert!(matrix.supports_rpc_methods);
    assert!(matrix.supports_mcp_servers);
    assert!(matrix.unsupported_capabilities.is_empty());

    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![spec],
            caps(full_caps),
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "{:?}",
        generation.load_errors()
    );
    let contrib = generation.contributions();

    // Per-handler hook registration metadata preserved.
    let ti = contrib
        .hooks()
        .find(|h| h.has_point(loom_core::HookPoint::InputTransform))
        .expect("transform_input hook");
    assert_eq!(ti.registration.name, "ti-1");
    assert_eq!(ti.registration.stage, -10);
    assert!(!ti.registration.once);
    assert_eq!(ti.registration.timeout, Some(Duration::from_millis(1500)));

    let ci = contrib
        .hooks()
        .find(|h| h.has_point(loom_core::HookPoint::InputClaim))
        .expect("claim_input hook");
    assert_eq!(ci.registration.name, "ci-1");
    assert_eq!(ci.registration.stage, 5);
    assert!(ci.registration.once);
    assert_eq!(ci.registration.timeout, Some(Duration::from_millis(2000)));

    // Providers, subagents, session mutations, compaction handler.
    let prov = contrib.providers().next().expect("rpc provider");
    assert_eq!(prov.name, "rpc-prov");
    let events: Vec<_> = prov
        .provider
        .stream(ModelRequest {
            model: "rpc-model".to_string(),
            attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
            ..Default::default()
        })
        .collect()
        .await;
    assert_eq!(events.len(), 1);
    assert!(matches!(&events[0], ModelEvent::Message(_)));

    assert_eq!(contrib.subagents().count(), 1);

    let (_id, mutation) = contrib
        .session_mutations()
        .next()
        .expect("session mutation");
    let veto = mutation
        .before_mutation(
            &loom_ext::abi::SessionMutation::Fork {
                from_entry_id: "deny-me".to_string(),
            },
            &AbiExecutionScope::root("full-sess"),
        )
        .await
        .unwrap();
    assert_eq!(
        veto,
        loom_ext::abi::SessionMutationDecision::Veto("vetoed-fork".to_string())
    );

    let (_cid, compactor) = contrib.compaction_handler().expect("compaction handler");
    let compacted = compactor
        .compact(
            loom_ext::abi::AbiCompactionRequest {
                trigger: loom_core::CompactionTrigger::Manual,
                instructions: None,
                messages: vec![Message::user("hi")],
            },
            &AbiExecutionScope::root("full-sess"),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(compacted.messages.unwrap().len(), 1);

    generation.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn rpc_initialize_mcp_servers_requires_mcp_register_and_populates_contributions() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("rpc_mcp_ext.py");
    std::fs::write(
        &script,
        r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    if msg.get("method") == "initialize":
        result = {
            "mcp_servers": [
                {"name": "extsrv", "config": {"command": "echo", "args": ["ok"]}}
            ]
        }
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
        sys.stdout.flush()
    elif msg.get("method") == "shutdown":
        if mid is not None:
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {}}) + "\n")
            sys.stdout.flush()
        break
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let make_spec = |id: &str, requires: Vec<String>| {
        let mut manifest = AbiManifest::minimal(id, "1.0.0");
        manifest.runtime = Some("rpc".to_string());
        manifest.requires = requires;
        manifest.runtime_config = json!({
            "command": ["python3", script.to_string_lossy()],
        });
        ExtensionLoadSpec {
            id: id.to_string(),
            origin: ExtensionOrigin::extension(id),
            manifest,
            root_dir: Some(dir.path().to_path_buf()),
            config: json!({}),
            consented_capabilities: None,
        }
    };

    let adapter = RpcRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(LeaseCheckingRouter {
        expected_lease: CallLease::new("tok"),
        authoritative_scope: AbiExecutionScope::root("mcp-sess"),
    });

    // Missing `mcp:register` fails initialize validation.
    let denied = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![make_spec("rpc-mcp-denied", vec![])],
            caps(&[loom_ext::abi::MCP_REGISTER]),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(
        denied
            .load_errors()
            .iter()
            .any(|e| e.extension_id == "rpc-mcp-denied"
                && e.message.contains(loom_ext::abi::MCP_REGISTER)),
        "{:?}",
        denied.load_errors()
    );
    denied.shutdown(Duration::from_secs(1)).await.unwrap();

    // Granted `mcp:register` populates `contribution.mcp_servers`.
    let allowed = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            2,
            vec![make_spec(
                "rpc-mcp-allowed",
                vec![loom_ext::abi::MCP_REGISTER.to_string()],
            )],
            caps(&[loom_ext::abi::MCP_REGISTER]),
            router,
        ))
        .await
        .unwrap();
    assert!(
        allowed.load_errors().is_empty(),
        "{:?}",
        allowed.load_errors()
    );
    let entries: Vec<_> = allowed.contributions().mcp_servers().collect();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].0, "rpc-mcp-allowed");
    assert_eq!(entries[0].2.name, "extsrv");
    assert_eq!(
        entries[0].2.config,
        json!({ "command": "echo", "args": ["ok"] })
    );
    allowed.shutdown(Duration::from_secs(1)).await.unwrap();
}

#[tokio::test]
async fn rpc_service_call_forwards_unique_call_id_and_lease_and_empty_before_settle_returns_none() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("rpc_parity_extra.py");
    std::fs::write(
        &script,
        r#"
import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    mid = msg.get("id")
    method = msg.get("method")
    params = msg.get("params") or {}
    if method == "initialize":
        result = {
            "rpc_methods": [{"method": "echo_meta"}],
            "hooks": ["before_settle", "on_event"]
        }
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": result}) + "\n")
        sys.stdout.flush()
    elif method == "rpc/call":
        out = {
            "call_id": params.get("call_id"),
            "call_lease": params.get("call_lease"),
            "method": params.get("method"),
        }
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": out}) + "\n")
        sys.stdout.flush()
    elif method == "hook/call":
        hook = params.get("hook")
        out = {} if hook == "before_settle" else None
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": out}) + "\n")
        sys.stdout.flush()
    elif method == "shutdown":
        if mid is not None:
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": mid, "result": {}}) + "\n")
            sys.stdout.flush()
        break
"#,
    )
    .unwrap();
    let mut perms = std::fs::metadata(&script).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script, perms).unwrap();

    let make_spec = |id: &str, requires: Vec<String>| {
        let mut manifest = AbiManifest::minimal(id, "1.0.0");
        manifest.runtime = Some("rpc".to_string());
        manifest.requires = requires;
        manifest.runtime_config = json!({
            "command": ["python3", script.to_string_lossy()],
        });
        ExtensionLoadSpec {
            id: id.to_string(),
            origin: ExtensionOrigin::extension(id),
            manifest,
            root_dir: Some(dir.path().to_path_buf()),
            config: json!({}),
            consented_capabilities: None,
        }
    };

    let adapter = RpcRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(LeaseCheckingRouter {
        expected_lease: CallLease::new("tok"),
        authoritative_scope: AbiExecutionScope::root("parity-sess"),
    });

    // Without prompt:modify, on_event must NOT subscribe to PromptAssemble.
    let gen_no_prompt = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![make_spec(
                "rpc-no-prompt",
                vec![loom_ext::abi::HOOK_REGISTER.to_string()],
            )],
            caps(&[loom_ext::abi::HOOK_REGISTER]),
            router.clone(),
        ))
        .await
        .unwrap();
    assert!(gen_no_prompt.load_errors().is_empty());
    let on_event_no_prompt = gen_no_prompt
        .contributions()
        .hooks()
        .find(|h| h.registration.name.contains("on_event"))
        .expect("on_event hook");
    assert!(!on_event_no_prompt.has_point(loom_core::HookPoint::PromptAssemble));

    let bs_hook = gen_no_prompt
        .contributions()
        .hooks()
        .find(|h| h.has_point(loom_core::HookPoint::RunBeforeSettle))
        .expect("before_settle hook");
    assert!(
        bs_hook
            .hook
            .before_settle(&loom_core::ReadonlyContext::default(), false)
            .await
            .unwrap()
            .is_none(),
        "empty {{}} from before_settle must return None"
    );

    let rpc = gen_no_prompt
        .contributions()
        .rpc_methods()
        .next()
        .expect("rpc method");
    let first = rpc
        .handler
        .invoke(
            loom_ext::abi::ServiceCall::new(
                "rpc-no-prompt",
                1,
                AbiExecutionScope::root("parity-sess"),
                CancellationToken::new(),
                "rpc-no-prompt",
                "echo_meta",
                json!({}),
            )
            .with_lease(CallLease::new("lease-1")),
        )
        .await
        .unwrap();
    let second = rpc
        .handler
        .invoke(
            loom_ext::abi::ServiceCall::new(
                "rpc-no-prompt",
                1,
                AbiExecutionScope::root("parity-sess"),
                CancellationToken::new(),
                "rpc-no-prompt",
                "echo_meta",
                json!({}),
            )
            .with_lease(CallLease::new("lease-2")),
        )
        .await
        .unwrap();
    assert_ne!(first["call_id"], second["call_id"]);
    assert_eq!(first["call_lease"], json!("lease-1"));
    assert_eq!(second["call_lease"], json!("lease-2"));
    gen_no_prompt
        .shutdown(Duration::from_secs(1))
        .await
        .unwrap();

    // With prompt:modify, on_event MUST subscribe to PromptAssemble.
    let gen_with_prompt = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            2,
            vec![make_spec(
                "rpc-with-prompt",
                vec![
                    loom_ext::abi::HOOK_REGISTER.to_string(),
                    loom_ext::abi::PROMPT_MODIFY.to_string(),
                ],
            )],
            caps(&[loom_ext::abi::HOOK_REGISTER, loom_ext::abi::PROMPT_MODIFY]),
            router,
        ))
        .await
        .unwrap();
    assert!(gen_with_prompt.load_errors().is_empty());
    let on_event_with_prompt = gen_with_prompt
        .contributions()
        .hooks()
        .find(|h| h.registration.name.contains("on_event"))
        .expect("on_event hook");
    assert!(on_event_with_prompt.has_point(loom_core::HookPoint::PromptAssemble));
    gen_with_prompt
        .shutdown(Duration::from_secs(1))
        .await
        .unwrap();
}
