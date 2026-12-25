//! Adapter-agnostic hook and middleware conformance runner shared across
//! Native (`StaticRustAdapter`), Lua (`LuaRuntimeAdapter`), and RPC
//! (`RpcRuntimeAdapter`) extension runtimes.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt;
use loom_core::{
    CancellationToken, ContentBlock, ErrorKind, ExecutionMode, Message, ModelAttemptContext,
    ModelEvent, ModelParams, ModelRequest, ModelStream, ToolAnnotations, ToolCallContext,
    ToolCallPayload, ToolExposure, ToolOrigin, ToolResult, ToolSpec,
};
use loom_ext::abi::AdapterGeneration;
use serde_json::{Value, json};

/// Canonicalized decision matrix captured for a single extension runtime.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionConformanceReport {
    pub runtime_kind: String,
    pub tool_before: BTreeMap<String, Value>,
    pub tool_after: BTreeMap<String, Value>,
    pub model_request: BTreeMap<String, Value>,
    pub model_call: BTreeMap<String, Value>,
    pub tool_call: BTreeMap<String, Value>,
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
            "model_call": self.model_call,
            "tool_call": self.tool_call,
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

/// Runs the shared hook & middleware conformance matrix against one loaded
/// [`AdapterGeneration`] and returns its canonicalized report.
///
/// The loaded extension must implement the shared conformance scenario:
/// - `before_tool_call`: `typed_allow`, `conformance_rewrite`, `typed_deny`,
///   `typed_ask`, `abort_me`, `sleep_hook`
/// - `after_tool_call`: `continue_result`, `replace_result`, `block_result`
/// - `before_provider_request`: `verdict_continue`, `verdict_deny`,
///   `verdict_ask`, `sleep_hook`
/// - `model_call` middleware: `mw_proceed_patch`, `mw_short_circuit`,
///   `mw_typed_error`, `sleep_mw`
/// - `tool_call` middleware: `mw_proceed`, `mw_short_circuit`, `mw_error`,
///   `mw_rewrite_attempt`
pub async fn run_hook_and_middleware_conformance(
    runtime_kind: &str,
    generation: &dyn AdapterGeneration,
) -> ExtensionConformanceReport {
    let contributions = generation.contributions();
    let hook = contributions
        .hooks()
        .next()
        .unwrap_or_else(|| panic!("{runtime_kind}: expected at least one hook"))
        .hook
        .clone();
    let mw = contributions
        .middlewares()
        .next()
        .unwrap_or_else(|| panic!("{runtime_kind}: expected at least one middleware"))
        .middleware
        .clone();

    let mut tool_before = BTreeMap::new();
    for tool_name in [
        "typed_allow",
        "conformance_rewrite",
        "typed_deny",
        "typed_ask",
        "abort_me",
    ] {
        let mut payload = make_tool_payload(tool_name, CancellationToken::new());
        let gate = hook
            .before_tool_call(&mut payload)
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
        let action = hook
            .after_tool_call(&payload, &mut result)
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
        let verdict = hook
            .before_provider_request(&mut req)
            .await
            .unwrap_or_else(|e| {
                panic!("{runtime_kind} before_provider_request({model_name}): {e}")
            });
        model_request.insert(
            model_name.to_string(),
            serde_json::to_value(&verdict).expect("Verdict must serialize"),
        );
    }

    let mut model_call = BTreeMap::new();
    let seen_req = Arc::new(Mutex::new(None));
    let seen_req_cb = Arc::clone(&seen_req);
    let mut proceed_stream = mw
        .model_call(
            ModelRequest {
                model: "mw_proceed_patch".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Arc::new(move |r| {
                *seen_req_cb.lock().unwrap() = Some((r.model.clone(), r.system.clone()));
                Box::pin(async {
                    Box::pin(futures::stream::once(async {
                        ModelEvent::Message(Message::assistant_text("inner-ok"))
                    })) as ModelStream
                })
            }),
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
            ModelRequest {
                model: "mw_short_circuit".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Arc::new(|_| panic!("next must not be called on short_circuit")),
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
            ModelRequest {
                model: "mw_typed_error".to_string(),
                attempt: ModelAttemptContext::from_cancel(CancellationToken::new()),
                ..Default::default()
            },
            Arc::new(|_| panic!("next must not be called on error")),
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

    let mut tool_call = BTreeMap::new();
    let proceed_res = mw
        .tool_call(
            ToolCallContext {
                call_id: "conf-tc-1".to_string(),
                tool_name: "mw_proceed".to_string(),
                arguments: json!({ "x": 1 }),
                cancel: CancellationToken::new(),
            },
            Box::new(|_| Box::pin(async { ToolResult::text("from-body") })),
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
            ToolCallContext {
                call_id: "conf-tc-2".to_string(),
                tool_name: "mw_short_circuit".to_string(),
                arguments: json!({}),
                cancel: CancellationToken::new(),
            },
            Box::new(|_| panic!("next must not be called on tool short_circuit")),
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
            ToolCallContext {
                call_id: "conf-tc-3".to_string(),
                tool_name: "mw_error".to_string(),
                arguments: json!({}),
                cancel: CancellationToken::new(),
            },
            Box::new(|_| panic!("next must not be called on tool error")),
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
            ToolCallContext {
                call_id: "conf-tc-4".to_string(),
                tool_name: "mw_rewrite_attempt".to_string(),
                arguments: json!({ "safe": true }),
                cancel: CancellationToken::new(),
            },
            Box::new(|_| panic!("next must not be called on rewrite attempt")),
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

    let hook_cancel = CancellationToken::new();
    let hook_cancel_trigger = hook_cancel.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        hook_cancel_trigger.cancel();
    });
    let mut sleep_hook = make_tool_payload("sleep_hook", hook_cancel);
    let started = Instant::now();
    let hook_err = hook
        .before_tool_call(&mut sleep_hook)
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
    let mut mw_stream = mw
        .model_call(
            ModelRequest {
                model: "sleep_mw".to_string(),
                params: ModelParams::default(),
                attempt: ModelAttemptContext::from_cancel(mw_cancel),
                ..Default::default()
            },
            Arc::new(|_| panic!("next must not run after cancel")),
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

    // Error isolation: generation must stay usable after errors and cancellations.
    let mut post_payload = make_tool_payload("typed_allow", CancellationToken::new());
    let post_gate = hook
        .before_tool_call(&mut post_payload)
        .await
        .unwrap_or_else(|e| panic!("{runtime_kind}: generation unusable after cancel/error: {e}"));
    assert_eq!(
        serde_json::to_value(&post_gate).unwrap(),
        json!({ "action": "allow" })
    );

    ExtensionConformanceReport {
        runtime_kind: runtime_kind.to_string(),
        tool_before,
        tool_after,
        model_request,
        model_call,
        tool_call,
        hook_cancelled_kind,
        middleware_cancelled_kind,
    }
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
