use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_artifacts::apply_output_budget;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, ErrorPhase, Hook, LoomError,
    ModelEvent, SideEffectState, Tool, ToolAnnotations, ToolCallPayload, ToolContext, ToolFailure,
    ToolGate, ToolResult,
};
use loom_evals::{
    EvalTranscript, Expect, evaluate_request_assertions, evaluate_transcript_assertions,
};
use loom_runtime::{
    ErrorEvidenceConfig, FailureLoopConfig, LoopEscalation, RuntimeHooks, sha256_hex,
    tool_definition_digest,
};
use loom_testing::{MemoryBlobStore, ScriptedProvider};
use serde_json::{Value, json};

use crate::context_bench_support::{
    BenchEnv, RecordingObserver, assistant_text_event, bench_config, ensure_ok_reason, s3_text,
    tool_call_event, tool_result_text,
};

struct VaryingErrorBenchTool {
    name: &'static str,
    code: &'static str,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for VaryingErrorBenchTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "fails with stable structured code and varying detail"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"id": {"type": "string"}}})
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        let n = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let err = LoomError::new(
            ErrorKind::ToolError,
            format!("attempt {n} detail: checksum mismatch"),
        )
        .with_retryable(false)
        .with_phase(ErrorPhase::Tool)
        .with_details(json!({ "code": self.code }));
        let msg = err.message.clone();
        ToolResult::with_error(err, msg)
    }
}

struct ReadOnlyBenchTool;

#[async_trait]
impl Tool for ReadOnlyBenchTool {
    fn name(&self) -> &str {
        "read_state"
    }

    fn description(&self) -> &str {
        "read-only bench tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: true,
            destructive_hint: false,
            ..ToolAnnotations::default()
        }
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("state snapshot")
    }
}

struct WriteBenchTool {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for WriteBenchTool {
    fn name(&self) -> &str {
        "write_state"
    }

    fn description(&self) -> &str {
        "mutating bench tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn is_read_only(&self) -> bool {
        false
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only_hint: false,
            destructive_hint: true,
            ..ToolAnnotations::default()
        }
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        ToolResult::text("state updated")
    }
}

struct ToggleStateGateHook {
    restricted: Arc<AtomicBool>,
}

#[async_trait]
impl Hook for ToggleStateGateHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        if self.restricted.load(Ordering::SeqCst)
            && !(call.read_only
                && call.annotations.read_only_hint
                && !call.annotations.destructive_hint)
        {
            return Ok(ToolGate::Unavailable {
                state: "read_only_review".to_string(),
                reason: "mutating operations are paused during read_only_review".to_string(),
            });
        }
        Ok(ToolGate::Allow)
    }
}

#[tokio::test]
async fn cross_turn_provider_error_recovery_uses_runtime_error_evidence_hook() {
    let env = BenchEnv::new();
    let observer = RecordingObserver::new();
    let hooks = RuntimeHooks::new().with_error_evidence(ErrorEvidenceConfig::default());

    let failing_provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        LoomError::new(ErrorKind::Upstream, "gateway timeout from upstream edge")
            .with_retryable(false)
            .with_phase(ErrorPhase::Transport),
    )]]));
    let mut session = env.start_with_options(
        bench_config(),
        failing_provider,
        env.options().with_context_report_observer(observer.clone()),
        hooks.clone(),
    );
    let session_id = session.session_id().to_string();
    let first_turn = session
        .run_turn("fetch report", CancellationToken::new(), &mut |_| {})
        .await
        .expect("turn returns terminal AgentEndReason");
    assert_eq!(first_turn, AgentEndReason::Error);
    drop(session);

    let recovery_provider = Arc::new(ScriptedProvider::new(vec![assistant_text_event(
        "recovered from prior upstream error",
    )]));
    let mut resumed = env.resume_with_options(
        bench_config(),
        &session_id,
        recovery_provider.clone(),
        env.options().with_context_report_observer(observer.clone()),
        hooks,
    );
    let second_turn = ensure_ok_reason(
        resumed
            .run_turn("continue report", CancellationToken::new(), &mut |_| {})
            .await,
    );
    assert_eq!(second_turn, AgentEndReason::Completed);

    let reqs = recovery_provider.requests();
    assert_eq!(reqs.len(), 1);
    let s3 = s3_text(&reqs[0]);
    assert!(
        s3.contains("runtime:error_evidence")
            && s3.contains("upstream")
            && s3.contains("gateway timeout from upstream edge"),
        "expected production RuntimeErrorEvidenceHook S3 summary: {s3}"
    );
    let transcript = EvalTranscript {
        requests: reqs,
        reports: observer.reports(),
    };
    let failures = evaluate_transcript_assertions(
        &transcript,
        &Expect {
            require_s3_source: vec!["runtime:error_evidence".to_string()],
            require_s3_contains: vec!["gateway timeout from upstream edge".to_string()],
            require_wire_provenance: Some(true),
            ..Expect::default()
        },
    );
    assert!(
        failures.is_empty(),
        "expected clean transcript assertions: {failures:?}"
    );
}

#[tokio::test]
async fn require_error_tail_contains_distinguishes_synthetic_and_real_tool_errors() {
    let make_req = |synthetic: bool, text: &str| loom_core::ModelRequest {
        model: "eval-model".to_string(),
        messages: vec![loom_core::Message {
            role: loom_core::Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_call_id: "c1".to_string(),
                tool_name: Some("probe".to_string()),
                content: vec![ContentBlock::text(text)],
                is_error: true,
                synthetic,
                failure: None,
            }],
            stop_reason: None,
            usage: None,
            provider: None,
            model: None,
            provenance: None,
        }],
        ..Default::default()
    };

    let synthetic_only = vec![make_req(true, "SYNTHETIC_CANCEL_PLACEHOLDER")];
    let syn_failures = evaluate_request_assertions(
        &synthetic_only,
        &Expect {
            require_error_tail_contains: vec!["SYNTHETIC_CANCEL_PLACEHOLDER".to_string()],
            ..Expect::default()
        },
    );
    assert!(
        syn_failures
            .iter()
            .any(|f| f.starts_with("require_error_tail_contains:")),
        "synthetic placeholder must not satisfy require_error_tail_contains: {syn_failures:?}"
    );

    let real_error = vec![make_req(false, "REAL_ROOT_CAUSE: EACCES")];
    let real_failures = evaluate_request_assertions(
        &real_error,
        &Expect {
            require_error_tail_contains: vec!["REAL_ROOT_CAUSE: EACCES".to_string()],
            ..Expect::default()
        },
    );
    assert!(
        real_failures.is_empty(),
        "real tool error must satisfy require_error_tail_contains: {real_failures:?}"
    );
}

#[tokio::test]
async fn interleaved_failure_loop_nudges_and_escalates_with_deny_to_model() {
    let env = BenchEnv::new();
    let calls_a = Arc::new(AtomicUsize::new(0));
    let calls_b = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_event("a1", "probe_a", json!({"id": "same"})),
        tool_call_event("b1", "probe_b", json!({"id": "same"})),
        tool_call_event("a2", "probe_a", json!({"id": "same"})),
        tool_call_event("b2", "probe_b", json!({"id": "same"})),
        tool_call_event("a3", "probe_a", json!({"id": "same"})),
        assistant_text_event("halted loop"),
    ]));

    let mut session = env.start(
        bench_config(),
        provider.clone(),
        RuntimeHooks::new()
            .with_tool(Arc::new(VaryingErrorBenchTool {
                name: "probe_a",
                code: "bad_checksum",
                calls: calls_a.clone(),
            }))
            .with_tool(Arc::new(VaryingErrorBenchTool {
                name: "probe_b",
                code: "bad_checksum",
                calls: calls_b.clone(),
            }))
            .with_loop_guard(
                FailureLoopConfig::default()
                    .with_error_threshold(2)
                    .with_escalate_after(2)
                    .with_escalation(LoopEscalation::DenyToModel),
            ),
    );
    let reason = ensure_ok_reason(
        session
            .run_turn("probe until halted", CancellationToken::new(), &mut |_| {})
            .await,
    );
    assert_eq!(reason, AgentEndReason::Completed);

    let reqs = provider.requests();
    let s3_after_a2 = s3_text(&reqs[3]);
    assert!(
        s3_after_a2.contains("source=\"runtime:loop_guard\"")
            && s3_after_a2.contains("repeated 2 times"),
        "expected interleaved A-B-A-B nudge: {s3_after_a2}"
    );
    let (a3_text, a3_err, _) = tool_result_text(&reqs[5], "a3").expect("a3 result");
    assert!(
        a3_err && a3_text.contains("repeated failure loop"),
        "expected DenyToModel denial for a3: {a3_text}"
    );
    assert_eq!(calls_a.load(Ordering::SeqCst), 2, "a3 must not execute");
    assert_eq!(calls_b.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn tool_gate_unavailable_keeps_s0_byte_stable_across_state_toggle() {
    let env = BenchEnv::new();
    let restricted = Arc::new(AtomicBool::new(true));
    let write_calls = Arc::new(AtomicUsize::new(0));
    let observer = RecordingObserver::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_event("w1", "write_state", json!({})),
        tool_call_event("r1", "read_state", json!({})),
        assistant_text_event("reviewed"),
        tool_call_event("w2", "write_state", json!({})),
        assistant_text_event("written"),
    ]));

    let mut session = env.start_with_options(
        bench_config(),
        provider.clone(),
        env.options().with_context_report_observer(observer.clone()),
        RuntimeHooks::new()
            .with_tool(Arc::new(WriteBenchTool {
                calls: write_calls.clone(),
            }))
            .with_tool(Arc::new(ReadOnlyBenchTool))
            .with_hook(Arc::new(ToggleStateGateHook {
                restricted: restricted.clone(),
            })),
    );

    assert_eq!(
        ensure_ok_reason(
            session
                .run_turn("restricted turn", CancellationToken::new(), &mut |_| {})
                .await
        ),
        AgentEndReason::Completed
    );
    restricted.store(false, Ordering::SeqCst);
    assert_eq!(
        ensure_ok_reason(
            session
                .run_turn("unrestricted turn", CancellationToken::new(), &mut |_| {})
                .await
        ),
        AgentEndReason::Completed
    );

    let reqs = provider.requests();
    let (w1_text, w1_err, _) = tool_result_text(&reqs[1], "w1").expect("w1 result");
    assert!(
        w1_err && w1_text.contains("tool unavailable in state `read_only_review`"),
        "{w1_text}"
    );
    let (w2_text, w2_err, _) = tool_result_text(&reqs[4], "w2").expect("w2 result");
    assert!(!w2_err && w2_text.contains("state updated"), "{w2_text}");
    assert_eq!(write_calls.load(Ordering::SeqCst), 1);

    let base_sys = sha256_hex(reqs[0].system.as_deref().unwrap_or("").as_bytes());
    let base_tools: Vec<String> = reqs[0].tools.iter().map(tool_definition_digest).collect();
    for req in &reqs[1..] {
        assert_eq!(
            sha256_hex(req.system.as_deref().unwrap_or("").as_bytes()),
            base_sys
        );
        let tools: Vec<String> = req.tools.iter().map(tool_definition_digest).collect();
        assert_eq!(tools, base_tools);
    }

    let failures = evaluate_transcript_assertions(
        &EvalTranscript {
            requests: reqs,
            reports: observer.reports(),
        },
        &Expect {
            min_context_epoch: Some(1),
            max_context_epoch: Some(1),
            max_non_epoch_prefix_divergences: Some(0),
            max_unexpected_divergences: Some(0),
            ..Expect::default()
        },
    );
    assert!(failures.is_empty(), "S0 stability failed: {failures:?}");
}

#[tokio::test]
async fn nested_error_output_budget_preserves_structure_and_root_cause() {
    let store = MemoryBlobStore::new();
    let nested_failure = ToolFailure::new(
        loom_core::FailureOrigin::Tool,
        ErrorKind::ToolError,
        false,
        SideEffectState::Unknown,
    )
    .with_code("child_exec_failed");
    let oversized_nested = format!(
        "{}\nFINAL_ROOT_CAUSE: invalid manifest checksum",
        "verbose trace line\n".repeat(120)
    );
    let result = ToolResult {
        content: vec![ContentBlock::ToolResult {
            tool_call_id: "nested-call-1".to_string(),
            tool_name: Some("nested_runner".to_string()),
            content: vec![ContentBlock::text(oversized_nested)],
            is_error: true,
            synthetic: true,
            failure: Some(nested_failure.clone()),
        }],
        is_error: true,
        synthetic: false,
        structured_output: None,
        error: None,
        failure: None,
    };

    let bounded =
        apply_output_budget(result, "parent-call-1", "parent_runner", 220, Some(&store)).await;
    assert!(bounded.is_error);

    let nested = bounded
        .content
        .iter()
        .find_map(|block| match block {
            ContentBlock::ToolResult {
                tool_call_id,
                tool_name,
                content,
                is_error,
                synthetic,
                failure,
            } => Some((
                tool_call_id,
                tool_name,
                content,
                *is_error,
                *synthetic,
                failure,
            )),
            _ => None,
        })
        .expect("nested ToolResult must be preserved instead of flattened");

    assert_eq!(nested.0, "nested-call-1");
    assert_eq!(nested.1.as_deref(), Some("nested_runner"));
    assert!(nested.3, "nested is_error must remain true");
    assert!(nested.4, "nested synthetic flag must remain true");
    assert_eq!(nested.5.as_ref(), Some(&nested_failure));

    let text = nested
        .2
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("FINAL_ROOT_CAUSE: invalid manifest checksum"),
        "trailing root cause must survive nested truncation: {text}"
    );
}
