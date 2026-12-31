//! Adapter-agnostic hook, middleware, and RPC conformance runner shared across
//! Native (`StaticRustAdapter`), Lua (`LuaRuntimeAdapter`), and RPC
//! (`RpcRuntimeAdapter`) extension runtimes.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use loom_core::{
    AgentInput, CancellationToken, ContentBlock, ErrorKind, ExecutionControl, ExecutionMode,
    ExecutionRef, Hook, HookPoint, Message, MiddlewareContext, MiddlewarePoint,
    ModelAttemptContext, ModelEvent, ModelParams, ModelRequest, ModelSelectionContext, ModelStream,
    Next, ToolAnnotations, ToolCallContext, ToolCallPayload, ToolDescriptor, ToolExposure,
    ToolLoadout, ToolOrigin, ToolResult, ToolSpec,
};
use loom_ext::abi::{AbiExecutionScope, AdapterGeneration, ServiceCall};
use serde_json::{Value, json};

/// Canonicalized decision matrix captured for a single extension runtime.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionConformanceReport {
    pub runtime_kind: String,
    pub tool_before: BTreeMap<String, Value>,
    pub tool_after: BTreeMap<String, Value>,
    pub model_request: BTreeMap<String, Value>,
    pub claim_input: BTreeMap<String, Value>,
    pub turn_end: BTreeMap<String, Value>,
    pub before_settle: BTreeMap<String, Value>,
    pub compact_before: BTreeMap<String, Value>,
    pub compact_summary: BTreeMap<String, Value>,
    pub model_select: BTreeMap<String, Value>,
    pub tool_loadout: Value,
    pub model_call: BTreeMap<String, Value>,
    pub tool_call: BTreeMap<String, Value>,
    pub rpc_method: Value,
    pub malformed_failures: BTreeMap<String, String>,
    pub hook_metadata: BTreeMap<String, Value>,
    pub hook_cancelled_kind: String,
    pub middleware_cancelled_kind: String,
}

impl ExtensionConformanceReport {
    /// Serializes only the runtime-agnostic decision fields for byte-for-byte
    /// comparison across Native, Lua, and RPC runtimes.
    pub fn canonical_decisions_json(&self) -> String {
        let comparable = json!({
            "tool_before": self.tool_before,
            "tool_after": self.tool_after,
            "model_request": self.model_request,
            "claim_input": self.claim_input,
            "turn_end": self.turn_end,
            "before_settle": self.before_settle,
            "compact_before": self.compact_before,
            "compact_summary": self.compact_summary,
            "model_select": self.model_select,
            "tool_loadout": self.tool_loadout,
            "model_call": self.model_call,
            "tool_call": self.tool_call,
            "rpc_method": self.rpc_method,
            "malformed_failures": self.malformed_failures,
            "hook_metadata": self.hook_metadata,
            "hook_cancelled_kind": self.hook_cancelled_kind,
            "middleware_cancelled_kind": self.middleware_cancelled_kind,
        });
        serde_json::to_string(&comparable).expect("conformance report must serialize")
    }
}

fn make_tool_payload(name: &str, cancel: CancellationToken) -> ToolCallPayload {
    ToolCallPayload {
        call_id: format!("conf-{name}"),
        tool_name: name.to_string(),
        arguments: json!({ "a": 1 }),
        cancel,
        spec: ToolSpec {
            name: name.to_string(),
            description: "conformance tool".to_string(),
            parameters: json!({ "type": "object" }),
            timeout: Some(Duration::from_millis(500)),
            execution_mode: ExecutionMode::Parallel,
            exposure: ToolExposure::Direct,
            namespace: Some("conf".to_string()),
            default_active: true,
            annotations: ToolAnnotations::default(),
            result_compactability: loom_core::ResultCompactability::Default,
        },
        origin: Some(ToolOrigin::extension("conformance")),
        namespace: Some("conf".to_string()),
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

fn error_kind_str(kind: ErrorKind) -> String {
    serde_json::to_value(kind)
        .ok()
        .and_then(|v| v.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

fn hook_for(
    runtime_kind: &str,
    generation: &dyn AdapterGeneration,
    point: HookPoint,
) -> Arc<dyn Hook> {
    generation
        .contributions()
        .hooks()
        .find(|h| h.has_point(point))
        .unwrap_or_else(|| panic!("{runtime_kind}: expected hook for point {point:?}"))
        .hook
        .clone()
}

fn model_selection_json(action: &loom_core::ModelSelectionAction) -> Value {
    match action {
        loom_core::ModelSelectionAction::Continue => json!({ "action": "continue" }),
        loom_core::ModelSelectionAction::Replace {
            provider,
            model,
            params,
        } => json!({
            "action": "replace",
            "provider": provider,
            "model": model,
            "params": params,
        }),
        loom_core::ModelSelectionAction::Reject(reason) => {
            json!({ "action": "reject", "reason": reason })
        }
    }
}

/// Runs the shared hook, middleware, RPC method, metadata, malformed-payload,
/// and cancellation conformance matrix against one loaded [`AdapterGeneration`].
pub async fn run_hook_and_middleware_conformance(
    runtime_kind: &str,
    generation: &dyn AdapterGeneration,
) -> ExtensionConformanceReport {
    let contributions = generation.contributions();
    let mw = contributions
        .middlewares()
        .next()
        .unwrap_or_else(|| panic!("{runtime_kind}: expected at least one middleware"))
        .middleware
        .clone();

    let before_tool = hook_for(runtime_kind, generation, HookPoint::ToolBefore);
    let after_tool = hook_for(runtime_kind, generation, HookPoint::ToolAfter);
    let model_req = hook_for(runtime_kind, generation, HookPoint::ModelRequest);
    let claim_hook = hook_for(runtime_kind, generation, HookPoint::InputClaim);
    let turn_end_hook = hook_for(runtime_kind, generation, HookPoint::TurnEnd);
    let settle_hook = hook_for(runtime_kind, generation, HookPoint::RunBeforeSettle);
    let compact_before_hook = hook_for(runtime_kind, generation, HookPoint::CompactBefore);
    let compact_summary_hook = hook_for(runtime_kind, generation, HookPoint::CompactSummary);
    let model_select_hook = hook_for(runtime_kind, generation, HookPoint::ModelSelect);
    let loadout_hook = hook_for(runtime_kind, generation, HookPoint::ToolLoadout);

    // 1. Per-handler registration metadata preservation.
    let mut hook_metadata = BTreeMap::new();
    for (label, point) in [
        ("tool.before", HookPoint::ToolBefore),
        ("tool.after", HookPoint::ToolAfter),
    ] {
        let entry = contributions
            .hooks()
            .find(|h| h.has_point(point))
            .unwrap_or_else(|| panic!("{runtime_kind}: missing hook metadata for {label}"));
        hook_metadata.insert(
            label.to_string(),
            json!({
                "stage": entry.registration.stage,
                "once": entry.registration.once,
                "timeout_ms": entry.registration.timeout.map(|d| d.as_millis() as u64),
                "point": entry.registration.point.map(|p| p.as_str()),
            }),
        );
    }

    // 2. Core hook decision matrix.
    let mut tool_before = BTreeMap::new();
    for tool_name in [
        "typed_allow",
        "conformance_rewrite",
        "typed_deny",
        "typed_ask",
        "typed_unavailable",
        "abort_me",
    ] {
        let mut payload = make_tool_payload(tool_name, CancellationToken::new());
        let gate = before_tool
            .before_tool_call(&loom_core::ReadonlyContext::default(), &mut payload)
            .await
            .unwrap_or_else(|e| panic!("{runtime_kind} before_tool_call({tool_name}): {e}"));
        tool_before.insert(
            tool_name.to_string(),
            serde_json::to_value(&gate).expect("ToolGate must serialize"),
        );
    }

    let mut tool_after = BTreeMap::new();
    for tool_name in ["continue_result", "replace_result", "block_result"] {
        let payload = make_tool_payload(tool_name, CancellationToken::new());
        let mut result = ToolResult::text("raw");
        let action = after_tool
            .after_tool_call(
                &loom_core::ReadonlyContext::default(),
                &payload,
                &mut result,
            )
            .await
            .unwrap_or_else(|e| panic!("{runtime_kind} after_tool_call({tool_name}): {e}"));
        tool_after.insert(
            tool_name.to_string(),
            json!({
                "decision": serde_json::to_value(&action).expect("ToolResultAction must serialize"),
                "result_text": text_of(&result),
                "is_error": result.is_error,
            }),
        );
    }

    let mut model_request = BTreeMap::new();
    for model_name in ["verdict_continue", "verdict_deny", "verdict_ask"] {
        let mut req = ModelRequest {
            model: model_name.to_string(),
            attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
            ..Default::default()
        };
        let verdict = model_req
            .before_provider_request(&loom_core::ReadonlyContext::default(), &mut req)
            .await
            .unwrap_or_else(|e| {
                panic!("{runtime_kind} before_provider_request({model_name}): {e}")
            });
        model_request.insert(
            model_name.to_string(),
            serde_json::to_value(&verdict).expect("Verdict must serialize"),
        );
    }

    let mut claim_input = BTreeMap::new();
    for text in ["claim_handled", "claim_unclaimed"] {
        let outcome = claim_hook
            .claim_input(
                &loom_core::ReadonlyContext::default(),
                &AgentInput::text(text),
            )
            .await
            .unwrap_or_else(|e| panic!("{runtime_kind} claim_input({text}): {e}"));
        claim_input.insert(text.to_string(), serde_json::to_value(&outcome).unwrap());
    }

    let mut turn_end = BTreeMap::new();
    for (turn, active) in [(1usize, false), (2usize, true)] {
        let action = turn_end_hook
            .on_turn_end(&loom_core::ReadonlyContext::default(), turn, active)
            .await
            .unwrap_or_else(|e| panic!("{runtime_kind} on_turn_end({turn}): {e}"));
        turn_end.insert(
            turn.to_string(),
            serde_json::to_value(&action).expect("TurnEndAction must serialize"),
        );
    }

    let mut before_settle = BTreeMap::new();
    for active in [false, true] {
        let action = settle_hook
            .before_settle(&loom_core::ReadonlyContext::default(), active)
            .await
            .unwrap_or_else(|e| panic!("{runtime_kind} before_settle({active}): {e}"));
        before_settle.insert(
            active.to_string(),
            serde_json::to_value(&action).expect("TurnEndAction option must serialize"),
        );
    }

    let mut compact_before = BTreeMap::new();
    for text in ["ok_compact", "deny_compact"] {
        let verdict = compact_before_hook
            .compact_before(
                &loom_core::ReadonlyContext::default(),
                &[Message::user(text)],
            )
            .await
            .unwrap_or_else(|e| panic!("{runtime_kind} compact_before({text}): {e}"));
        compact_before.insert(
            text.to_string(),
            serde_json::to_value(&verdict).expect("Verdict must serialize"),
        );
    }

    let mut compact_summary = BTreeMap::new();
    for text in ["summarize_me", "skip_summary"] {
        let summary = compact_summary_hook
            .compact_summary(
                &loom_core::ReadonlyContext::default(),
                &[Message::user(text)],
            )
            .await
            .unwrap_or_else(|e| panic!("{runtime_kind} compact_summary({text}): {e}"));
        compact_summary.insert(text.to_string(), json!(summary));
    }

    let mut model_select = BTreeMap::new();
    for model_name in ["select_continue", "select_replace", "select_reject"] {
        let mut ctx = ModelSelectionContext {
            provider: "orig".to_string(),
            model: model_name.to_string(),
            params: ModelParams::default(),
            trigger: Some("turn".to_string()),
        };
        let action = model_select_hook
            .model_select(&loom_core::ReadonlyContext::default(), &mut ctx)
            .await
            .unwrap_or_else(|e| panic!("{runtime_kind} model_select({model_name}): {e}"));
        model_select.insert(model_name.to_string(), model_selection_json(&action));
    }

    let mut loadout = ToolLoadout::new(
        vec![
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
        ],
        Vec::new(),
    );
    loadout_hook
        .tool_loadout(&loom_core::ReadonlyContext::default(), &mut loadout)
        .await
        .unwrap_or_else(|e| panic!("{runtime_kind} tool_loadout: {e}"));
    let mut active_tools = loadout.active_tools();
    active_tools.sort();
    let tool_loadout = json!({ "active": active_tools });

    // 3. Middleware matrix (`model_call`, `tool_call`).
    // `compaction` and `system_prompt` middleware are strictly host-only (in-process Rust).
    let model_call = run_model_call_matrix(runtime_kind, &mw).await;
    let tool_call = run_tool_call_matrix(runtime_kind, &mw).await;

    // 4. Namespaced RPC method (`ext/<id>/echo_rpc`).
    let rpc_entry = contributions
        .rpc_methods()
        .find(|r| r.method == "echo_rpc")
        .unwrap_or_else(|| panic!("{runtime_kind}: expected rpc method `echo_rpc`"));
    let rpc_method = rpc_entry
        .handler
        .invoke(ServiceCall {
            extension_id: "conformance-caller".to_string(),
            generation: generation.generation(),
            scope: AbiExecutionScope::root("conf-rpc"),
            cancel: CancellationToken::new(),
            service: rpc_entry.extension_id.clone(),
            method: "echo_rpc".to_string(),
            params: json!({ "ping": 123 }),
            lease: None,
        })
        .await
        .unwrap_or_else(|e| panic!("{runtime_kind} rpc echo_rpc: {e}"));

    // 5. Malformed payloads must fail closed with identical error kind.
    let malformed_failures = run_malformed_matrix(
        runtime_kind,
        MalformedMatrixTargets {
            before_tool: &before_tool,
            after_tool: &after_tool,
            model_req: &model_req,
            claim_hook: &claim_hook,
            turn_end_hook: &turn_end_hook,
            compact_before_hook: &compact_before_hook,
            model_select_hook: &model_select_hook,
            loadout_hook: &loadout_hook,
            mw: &mw,
        },
    )
    .await;

    // 6. Cancellation matrix.
    let hook_cancel = CancellationToken::new();
    let hook_cancel_trigger = hook_cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        hook_cancel_trigger.cancel();
    });
    let mut sleep_hook = make_tool_payload("sleep_hook", hook_cancel);
    let started = Instant::now();
    let hook_err = before_tool
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut sleep_hook)
        .await
        .expect_err("sleep_hook must fail when cancelled");
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{runtime_kind}: hook cancellation took {:?}",
        started.elapsed()
    );
    let hook_cancelled_kind = error_kind_str(hook_err.kind);

    let mw_cancel = CancellationToken::new();
    let mw_cancel_trigger = mw_cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        mw_cancel_trigger.cancel();
    });
    let started = Instant::now();
    let mw_exec = ExecutionRef::new("conf", "conf", "conf");
    let mw_ctrl = ExecutionControl::new(mw_cancel.clone());
    let mw_ctx = MiddlewareContext::new(&mw_exec, &mw_ctrl, None, MiddlewarePoint::ModelCall, 1);
    let mut mw_stream = mw
        .model_call(
            &mw_ctx,
            ModelRequest {
                model: "sleep_mw".to_string(),
                params: ModelParams::default(),
                attempt: ModelAttemptContext::from_cancel(mw_cancel),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "conf", 1, |_| {
                panic!("next must not run after cancel")
            }),
        )
        .await;
    let middleware_cancelled_kind = match mw_stream.next().await {
        Some(ModelEvent::Error(err)) => error_kind_str(err.kind),
        other => panic!("{runtime_kind}: sleep_mw expected cancelled error, got {other:?}"),
    };
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{runtime_kind}: middleware cancellation took {:?}",
        started.elapsed()
    );

    // 7. Fault isolation: generation must stay usable after malformed payloads,
    // errors, and cancellations.
    let mut post_payload = make_tool_payload("typed_allow", CancellationToken::new());
    let post_gate = before_tool
        .before_tool_call(&loom_core::ReadonlyContext::default(), &mut post_payload)
        .await
        .unwrap_or_else(|e| panic!("{runtime_kind}: generation unusable after errors: {e}"));
    assert_eq!(
        serde_json::to_value(&post_gate).unwrap(),
        json!({ "action": "allow" })
    );

    ExtensionConformanceReport {
        runtime_kind: runtime_kind.to_string(),
        tool_before,
        tool_after,
        model_request,
        claim_input,
        turn_end,
        before_settle,
        compact_before,
        compact_summary,
        model_select,
        tool_loadout,
        model_call,
        tool_call,
        rpc_method,
        malformed_failures,
        hook_metadata,
        hook_cancelled_kind,
        middleware_cancelled_kind,
    }
}

async fn run_model_call_matrix(
    runtime_kind: &str,
    mw: &Arc<dyn loom_core::Middleware>,
) -> BTreeMap<String, Value> {
    let mut model_call = BTreeMap::new();
    let mw_exec = ExecutionRef::new("conf", "conf", "conf");
    let mw_ctrl = ExecutionControl::default();
    let mw_ctx = MiddlewareContext::new(&mw_exec, &mw_ctrl, None, MiddlewarePoint::ModelCall, 1);
    let seen_req = Arc::new(Mutex::new(None));
    let seen_req_cb = Arc::clone(&seen_req);
    let mut proceed_stream = mw
        .model_call(
            &mw_ctx,
            ModelRequest {
                model: "mw_proceed_patch".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Next::new(
                MiddlewarePoint::ModelCall,
                "conf",
                1,
                move |r: ModelRequest| {
                    *seen_req_cb.lock().unwrap() = Some((r.model.clone(), r.system.clone()));
                    Box::pin(async {
                        Box::pin(futures::stream::once(async {
                            ModelEvent::Message(Message::assistant_text("inner-ok"))
                        })) as ModelStream
                    })
                },
            ),
        )
        .await;
    let proceed_event = proceed_stream
        .next()
        .await
        .unwrap_or_else(|| panic!("{runtime_kind} mw_proceed_patch yielded no event"));
    assert!(matches!(proceed_event, ModelEvent::Message(_)));
    let (patched_model, patched_system) = seen_req
        .lock()
        .unwrap()
        .clone()
        .unwrap_or_else(|| panic!("{runtime_kind} mw_proceed_patch did not call next"));
    model_call.insert(
        "mw_proceed_patch".to_string(),
        json!({
            "action": "proceed",
            "model": patched_model,
            "system": patched_system,
        }),
    );

    let mut sc_stream = mw
        .model_call(
            &mw_ctx,
            ModelRequest {
                model: "mw_short_circuit".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "conf", 1, |_| {
                panic!("next must not be called on short_circuit")
            }),
        )
        .await;
    let sc_text = match sc_stream.next().await {
        Some(ModelEvent::Message(msg)) => msg
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>(),
        other => panic!("{runtime_kind} mw_short_circuit expected Message, got {other:?}"),
    };
    model_call.insert(
        "mw_short_circuit".to_string(),
        json!({ "action": "short_circuit", "text": sc_text }),
    );

    let mut err_stream = mw
        .model_call(
            &mw_ctx,
            ModelRequest {
                model: "mw_typed_error".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "conf", 1, |_| {
                panic!("next must not be called on error")
            }),
        )
        .await;
    let err_json = match err_stream.next().await {
        Some(ModelEvent::Error(err)) => json!({
            "action": "error",
            "kind": error_kind_str(err.kind),
            "message": err.message,
            "phase": err.phase,
            "retryable": err.retryable,
        }),
        other => panic!("{runtime_kind} mw_typed_error expected Error, got {other:?}"),
    };
    model_call.insert("mw_typed_error".to_string(), err_json);
    model_call
}

async fn run_tool_call_matrix(
    runtime_kind: &str,
    mw: &Arc<dyn loom_core::Middleware>,
) -> BTreeMap<String, Value> {
    let mut tool_call = BTreeMap::new();
    let mw_exec = ExecutionRef::new("conf", "conf", "conf");
    let mw_ctrl = ExecutionControl::default();
    let mw_ctx = MiddlewareContext::new(&mw_exec, &mw_ctrl, None, MiddlewarePoint::ToolCall, 1);
    let proceed_res = mw
        .tool_call(
            &mw_ctx,
            ToolCallContext::new(
                "conf-tc-1",
                "mw_proceed",
                json!({ "x": 1 }),
                CancellationToken::new(),
            ),
            Next::new(MiddlewarePoint::ToolCall, "conf", 1, |_| {
                Box::pin(async { ToolResult::text("from-body") })
            }),
        )
        .await;
    tool_call.insert(
        "mw_proceed".to_string(),
        json!({
            "action": "proceed",
            "is_error": proceed_res.is_error,
            "text": text_of(&proceed_res),
        }),
    );

    let sc_res = mw
        .tool_call(
            &mw_ctx,
            ToolCallContext::new(
                "conf-tc-2",
                "mw_short_circuit",
                json!({}),
                CancellationToken::new(),
            ),
            Next::new(MiddlewarePoint::ToolCall, "conf", 1, |_| {
                panic!("next must not be called on tool short_circuit")
            }),
        )
        .await;
    tool_call.insert(
        "mw_short_circuit".to_string(),
        json!({
            "action": "short_circuit",
            "is_error": sc_res.is_error,
            "text": text_of(&sc_res),
        }),
    );

    let err_res = mw
        .tool_call(
            &mw_ctx,
            ToolCallContext::new("conf-tc-3", "mw_error", json!({}), CancellationToken::new()),
            Next::new(MiddlewarePoint::ToolCall, "conf", 1, |_| {
                panic!("next must not be called on tool error")
            }),
        )
        .await;
    let err = err_res
        .error
        .as_ref()
        .unwrap_or_else(|| panic!("{runtime_kind} mw_error expected structured error"));
    tool_call.insert(
        "mw_error".to_string(),
        json!({
            "action": "error",
            "is_error": err_res.is_error,
            "kind": error_kind_str(err.kind),
            "message": err.message,
            "phase": err.phase,
            "retryable": err.retryable,
        }),
    );

    let rewrite_res = mw
        .tool_call(
            &mw_ctx,
            ToolCallContext::new(
                "conf-tc-4",
                "mw_rewrite_attempt",
                json!({ "safe": true }),
                CancellationToken::new(),
            ),
            Next::new(MiddlewarePoint::ToolCall, "conf", 1, |_| {
                panic!("next must not be called on rewrite attempt")
            }),
        )
        .await;
    assert!(
        rewrite_res.is_error,
        "{runtime_kind}: tool_call argument rewrite must fail closed"
    );
    assert!(
        text_of(&rewrite_res).contains("cannot rewrite approved tool arguments"),
        "{runtime_kind}: unexpected rewrite rejection text: {}",
        text_of(&rewrite_res)
    );
    tool_call.insert(
        "mw_rewrite_attempt".to_string(),
        json!({ "is_error": true, "rejected_rewrite": true }),
    );
    tool_call
}

struct MalformedMatrixTargets<'a> {
    before_tool: &'a Arc<dyn Hook>,
    after_tool: &'a Arc<dyn Hook>,
    model_req: &'a Arc<dyn Hook>,
    claim_hook: &'a Arc<dyn Hook>,
    turn_end_hook: &'a Arc<dyn Hook>,
    compact_before_hook: &'a Arc<dyn Hook>,
    model_select_hook: &'a Arc<dyn Hook>,
    loadout_hook: &'a Arc<dyn Hook>,
    mw: &'a Arc<dyn loom_core::Middleware>,
}

async fn run_malformed_matrix(
    runtime_kind: &str,
    targets: MalformedMatrixTargets<'_>,
) -> BTreeMap<String, String> {
    let MalformedMatrixTargets {
        before_tool,
        after_tool,
        model_req,
        claim_hook,
        turn_end_hook,
        compact_before_hook,
        model_select_hook,
        loadout_hook,
        mw,
    } = targets;
    let mut failures = BTreeMap::new();

    let ctx = loom_core::ReadonlyContext::default();
    let err = before_tool
        .before_tool_call(
            &ctx,
            &mut make_tool_payload("malformed_tool_before", CancellationToken::new()),
        )
        .await
        .unwrap_err();
    failures.insert("tool_before".to_string(), error_kind_str(err.kind));

    let mut res = ToolResult::text("raw");
    let err = after_tool
        .after_tool_call(
            &ctx,
            &make_tool_payload("malformed_tool_after", CancellationToken::new()),
            &mut res,
        )
        .await
        .unwrap_err();
    failures.insert("tool_after".to_string(), error_kind_str(err.kind));

    let mut req = ModelRequest {
        model: "malformed_model_request".to_string(),
        attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
        ..Default::default()
    };
    let err = model_req
        .before_provider_request(&ctx, &mut req)
        .await
        .unwrap_err();
    failures.insert("model_request".to_string(), error_kind_str(err.kind));

    let err = claim_hook
        .claim_input(&ctx, &AgentInput::text("malformed_claim_input"))
        .await
        .unwrap_err();
    failures.insert("claim_input".to_string(), error_kind_str(err.kind));

    let err = turn_end_hook
        .on_turn_end(&ctx, 999, false)
        .await
        .unwrap_err();
    failures.insert("turn_end".to_string(), error_kind_str(err.kind));

    let err = compact_before_hook
        .compact_before(&ctx, &[Message::user("malformed_compact_before")])
        .await
        .unwrap_err();
    failures.insert("compact_before".to_string(), error_kind_str(err.kind));

    let mut sel = ModelSelectionContext {
        provider: "orig".to_string(),
        model: "malformed_model_select".to_string(),
        params: ModelParams::default(),
        trigger: None,
    };
    let err = model_select_hook
        .model_select(&ctx, &mut sel)
        .await
        .unwrap_err();
    failures.insert("model_select".to_string(), error_kind_str(err.kind));

    let mut bad_loadout = ToolLoadout::new(
        vec![ToolDescriptor {
            name: "malformed_tool_loadout".to_string(),
            description: String::new(),
            namespace: None,
            exposure: ToolExposure::Direct,
            origin: ToolOrigin::Builtin,
            groups: Vec::new(),
            default_active: true,
            read_only: true,
            annotations: ToolAnnotations::default(),
        }],
        Vec::new(),
    );
    let err = loadout_hook
        .tool_loadout(&ctx, &mut bad_loadout)
        .await
        .unwrap_err();
    failures.insert("tool_loadout".to_string(), error_kind_str(err.kind));

    let mw_exec = ExecutionRef::new("conf", "conf", "conf");
    let mw_ctrl = ExecutionControl::default();
    let mw_model_ctx =
        MiddlewareContext::new(&mw_exec, &mw_ctrl, None, MiddlewarePoint::ModelCall, 1);
    let mw_tool_ctx =
        MiddlewareContext::new(&mw_exec, &mw_ctrl, None, MiddlewarePoint::ToolCall, 1);
    let mut bad_model_mw = mw
        .model_call(
            &mw_model_ctx,
            ModelRequest {
                model: "malformed_model_mw".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Next::new(MiddlewarePoint::ModelCall, "conf", 1, |_| {
                panic!("next must not run on malformed model_call")
            }),
        )
        .await;
    let err = match bad_model_mw.next().await {
        Some(ModelEvent::Error(e)) => e,
        other => panic!("{runtime_kind}: malformed_model_mw expected Error, got {other:?}"),
    };
    failures.insert("model_call_mw".to_string(), error_kind_str(err.kind));

    let bad_tool_mw = mw
        .tool_call(
            &mw_tool_ctx,
            ToolCallContext::new(
                "bad-tc",
                "malformed_tool_mw",
                json!({}),
                CancellationToken::new(),
            ),
            Next::new(MiddlewarePoint::ToolCall, "conf", 1, |_| {
                panic!("next must not run on malformed tool_call")
            }),
        )
        .await;
    assert!(bad_tool_mw.is_error);
    failures.insert(
        "tool_call_mw".to_string(),
        error_kind_str(
            bad_tool_mw
                .error
                .unwrap_or_else(|| panic!("{runtime_kind}: malformed_tool_mw missing error"))
                .kind,
        ),
    );

    failures
}

/// Asserts that every conformance report produces byte-identical canonical
/// decisions regardless of runtime adapter.
pub fn assert_conformance_byte_identical(reports: &[&ExtensionConformanceReport]) {
    let Some((baseline, rest)) = reports.split_first() else {
        return;
    };
    let expected = baseline.canonical_decisions_json();
    for report in rest {
        let actual = report.canonical_decisions_json();
        assert_eq!(
            actual, expected,
            "conformance drift between `{}` and `{}`",
            baseline.runtime_kind, report.runtime_kind
        );
    }
}
