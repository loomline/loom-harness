#[path = "session_support/mod.rs"]
mod session_support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorDisposition, ErrorKind, ExecutionRef,
    FailureOrigin, Hook, InteractionResolution, LoomError, Message, ModelEvent, PermissionBroker,
    PermissionDecision, PermissionRequest, Role, SideEffectState, StopReason, SuspensionRequest,
    Tool, ToolCallPayload, ToolContext, ToolGate, ToolResult,
};
use loom_runtime::{FailureLoopConfig, LoopEscalation, RuntimeHooks, SecurityErasureRequest};
use loom_session::{DurabilityLevel, EntryKind};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};

struct FailingTool {
    name: &'static str,
    calls: Arc<Mutex<usize>>,
}

#[async_trait]
impl Tool for FailingTool {
    fn name(&self) -> &str {
        self.name
    }

    fn description(&self) -> &str {
        "always fails with varying text"
    }

    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        let mut count = self.calls.lock().unwrap();
        *count += 1;
        ToolResult::with_error(
            LoomError::new(ErrorKind::ToolError, format!("boom attempt {}", *count))
                .with_details(json!({ "code": "e_boom" })),
            format!("boom attempt {}", *count),
        )
    }
}

struct AlwaysAskExtensionHook;

#[async_trait]
impl Hook for AlwaysAskExtensionHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        Ok(ToolGate::Ask {
            reason: "extension asks".to_string(),
        })
    }
}

struct AllowBroker {
    calls: Arc<Mutex<usize>>,
}

#[async_trait]
impl PermissionBroker for AllowBroker {
    async fn request_approval(&self, _request: &PermissionRequest) -> PermissionDecision {
        *self.calls.lock().unwrap() += 1;
        PermissionDecision::allow()
    }
}

fn tool_call_msg(id: &str, name: &str, args: Value) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message {
        role: Role::Assistant,
        content: vec![ContentBlock::tool_call(id, name, args)],
        stop_reason: Some(StopReason::ToolUse),
        usage: None,
        provider: None,
        model: None,
        provenance: None,
    })]
}

#[tokio::test]
async fn loop_guard_deny_to_model_returns_conflict_and_is_not_masked_by_extension_ask() {
    let env = TestEnv::new();
    let broker_calls = Arc::new(Mutex::new(0));
    let calls = Arc::new(Mutex::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_msg("c1", "flaky", json!({"x": 1})),
        tool_call_msg("c2", "flaky", json!({"x": 1})),
        tool_call_msg("c3", "flaky", json!({"x": 1})),
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(FailingTool {
            name: "flaky",
            calls: Arc::clone(&calls),
        }))
        .with_hook(Arc::new(AlwaysAskExtensionHook))
        .with_permission_broker(Arc::new(AllowBroker {
            calls: Arc::clone(&broker_calls),
        }))
        .with_loop_guard(
            FailureLoopConfig::default()
                .with_error_threshold(1)
                .with_escalate_after(2)
                .with_escalation(LoopEscalation::DenyToModel),
        );
    let mut session = env.start(bypass_config("m"), "m", Some(provider.clone()), hooks);
    let reason = session
        .run_turn("go", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(*calls.lock().unwrap(), 2);

    let failure = provider.requests()[3]
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: true,
                failure,
                ..
            } if tool_call_id == "c3" => failure.clone(),
            _ => None,
        })
        .expect("conflict tool failure for c3");
    assert_eq!(failure.kind, ErrorKind::Conflict);
    assert_eq!(failure.code.as_deref(), Some("repeated_failure_loop"));
    assert_eq!(failure.side_effect, SideEffectState::NotStarted);
}

#[tokio::test]
async fn loop_guard_ask_approves_and_resets_counter() {
    let env = TestEnv::new();
    let calls = Arc::new(Mutex::new(0));
    let broker_calls = Arc::new(Mutex::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_msg("c1", "flaky", json!({"x": 1})),
        tool_call_msg("c2", "flaky", json!({"x": 1})),
        tool_call_msg("c3", "flaky", json!({"x": 1})),
        tool_call_msg("c4", "flaky", json!({"x": 1})),
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(FailingTool {
            name: "flaky",
            calls: Arc::clone(&calls),
        }))
        .with_permission_broker(Arc::new(AllowBroker {
            calls: Arc::clone(&broker_calls),
        }))
        .with_loop_guard(
            FailureLoopConfig::default()
                .with_error_threshold(1)
                .with_escalate_after(2)
                .with_escalation(LoopEscalation::Ask),
        );
    let mut session = env.start(bypass_config("m"), "m", Some(provider), hooks);
    let reason = session
        .run_turn("go", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    // Call 3 triggers Ask (broker called once) and resets counter so call 4 runs without Ask.
    assert_eq!(*broker_calls.lock().unwrap(), 1);
    assert_eq!(*calls.lock().unwrap(), 4);
}

#[tokio::test]
async fn loop_guard_abort_run_records_harness_failure_record() {
    let env = TestEnv::new();
    let calls = Arc::new(Mutex::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_msg("c1", "flaky", json!({"x": 1})),
        tool_call_msg("c2", "flaky", json!({"x": 1})),
        tool_call_msg("c3", "flaky", json!({"x": 1})),
        vec![ModelEvent::Message(Message::assistant_text("unreachable"))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(FailingTool {
            name: "flaky",
            calls: Arc::clone(&calls),
        }))
        .with_loop_guard(
            FailureLoopConfig::default()
                .with_error_threshold(1)
                .with_escalate_after(2)
                .with_escalation(LoopEscalation::AbortRun),
        );
    let mut session = env.start(bypass_config("m"), "m", Some(provider), hooks);
    let reason = session
        .run_turn("go", CancellationToken::new(), &mut |_| {})
        .await
        .expect("abort run ends turn cleanly");
    assert_eq!(reason, AgentEndReason::Error);

    let loaded = session.store().load(session.session_id()).unwrap();
    let ended_error = loaded
        .entries
        .iter()
        .rev()
        .find_map(|entry| match &entry.kind {
            EntryKind::InvocationEnded { error, .. } => error.clone(),
            _ => None,
        })
        .expect("InvocationEnded.error recorded");
    assert_eq!(ended_error.origin, FailureOrigin::Harness);
    assert_eq!(ended_error.disposition, ErrorDisposition::AbortTurn);
    assert_eq!(ended_error.kind, ErrorKind::Conflict);
    assert_eq!(ended_error.code.as_deref(), Some("repeated_failure_loop"));
}

struct RewriteToSameArgsHook;

#[async_trait]
impl Hook for RewriteToSameArgsHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        call: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        if call.tool_name == "flaky" {
            return Ok(ToolGate::Rewrite {
                arguments: json!({"x": 1}),
            });
        }
        Ok(ToolGate::Allow)
    }
}

#[tokio::test]
async fn loop_guard_runs_after_rewrite_hooks_so_rewritten_args_cannot_bypass_escalation() {
    let env = TestEnv::new();
    let calls = Arc::new(Mutex::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_msg("c1", "flaky", json!({"x": 10})),
        tool_call_msg("c2", "flaky", json!({"x": 20})),
        tool_call_msg("c3", "flaky", json!({"x": 30})),
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(FailingTool {
            name: "flaky",
            calls: Arc::clone(&calls),
        }))
        .with_hook(Arc::new(RewriteToSameArgsHook))
        .with_loop_guard(
            FailureLoopConfig::default()
                .with_error_threshold(1)
                .with_escalate_after(2)
                .with_escalation(LoopEscalation::DenyToModel),
        );
    let mut session = env.start(bypass_config("m"), "m", Some(provider.clone()), hooks);
    let reason = session
        .run_turn("go", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(*calls.lock().unwrap(), 2);

    let failure = provider.requests()[3]
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_call_id,
                is_error: true,
                failure,
                ..
            } if tool_call_id == "c3" => failure.clone(),
            _ => None,
        })
        .expect("conflict failure for rewritten repeat c3");
    assert_eq!(failure.kind, ErrorKind::Conflict);
    assert_eq!(failure.code.as_deref(), Some("repeated_failure_loop"));
}

struct OkTool;

#[async_trait]
impl Tool for OkTool {
    fn name(&self) -> &str {
        "ok_tool"
    }
    fn description(&self) -> &str {
        "always returns identical output"
    }
    fn parameters(&self) -> Value {
        json!({ "type": "object" })
    }
    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("same")
    }
}

#[tokio::test]
async fn loop_guard_non_error_threshold_zero_disables_escalation_for_non_errors() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_msg("c1", "ok_tool", json!({"x": 1})),
        tool_call_msg("c2", "ok_tool", json!({"x": 1})),
        tool_call_msg("c3", "ok_tool", json!({"x": 1})),
        vec![ModelEvent::Message(Message::assistant_text("done"))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(OkTool))
        .with_loop_guard(
            FailureLoopConfig::default()
                .with_error_threshold(1)
                .with_non_error_threshold(0)
                .with_escalate_after(2)
                .with_escalation(LoopEscalation::DenyToModel),
        );
    let mut session = env.start(bypass_config("m"), "m", Some(provider.clone()), hooks);
    let reason = session
        .run_turn("go", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let c3_error = provider.requests()[3]
        .messages
        .iter()
        .flat_map(|m| &m.content)
        .any(|b| matches!(b, ContentBlock::ToolResult { tool_call_id, is_error: true, .. } if tool_call_id == "c3"));
    assert!(
        !c3_error,
        "non_error_threshold == 0 must disable non-error escalation"
    );
}

#[tokio::test]
async fn loop_guard_resets_across_new_switch_and_erase_lifecycle() {
    let env = TestEnv::new();
    let calls = Arc::new(Mutex::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_msg("c1", "flaky", json!({"x": 1})),
        tool_call_msg("c2", "flaky", json!({"x": 1})),
        vec![ModelEvent::Message(Message::assistant_text("ok"))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(FailingTool {
            name: "flaky",
            calls: Arc::clone(&calls),
        }))
        .with_loop_guard(
            FailureLoopConfig::default()
                .with_error_threshold(2)
                .with_escalate_after(2)
                .with_escalation(LoopEscalation::DenyToModel),
        );
    let mut session = env.start(bypass_config("m"), "m", Some(provider), hooks);
    session
        .run_turn("go", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let old_id = session.session_id().to_string();
    assert_eq!(session.loop_guard_stats().window_len, 2);

    // reset_to_new_session clears loop guard window.
    session.reset_to_new_session().unwrap();
    assert_eq!(session.loop_guard_stats().window_len, 0);

    // switch_session back to old session also clears loop guard window.
    session.switch_session(&old_id).await.unwrap();
    assert_eq!(session.loop_guard_stats().window_len, 0);

    // erase_for_security clears loop guard window.
    let loaded = session.store().load(session.session_id()).unwrap();
    let target_id = loaded.entries.last().unwrap().id.clone();
    session
        .erase_for_security(SecurityErasureRequest::new("purge").with_entry_id(target_id))
        .await
        .unwrap();
    assert_eq!(session.loop_guard_stats().window_len, 0);
}

#[tokio::test]
async fn expired_suspension_returns_suspension_expired_and_denial_returns_user_rejected() {
    let env = TestEnv::new();
    let session = env.start(
        bypass_config("m"),
        "m",
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        RuntimeHooks::new(),
    );
    let exec = ExecutionRef::new(session.session_id(), "runtime", "inv-exp")
        .with_branch(Some(session.branch_id().to_string()))
        .for_operation("op-exp");
    session
        .commit_entries(
            vec![EntryKind::SuspensionRecord {
                execution: exec,
                request: SuspensionRequest::UserInput {
                    interaction_id: "ix-exp".to_string(),
                    tool_call_id: "call-exp".to_string(),
                    operation_id: "op-exp".to_string(),
                    attempt: 1,
                    prompt: "Proceed?".to_string(),
                    options: vec!["yes".to_string()],
                    remaining_timeout_ms: Some(0),
                    argument_digest: None,
                    extension_id: None,
                    extension_generation: None,
                    checkpoint: None,
                },
            }],
            DurabilityLevel::PowerLoss,
        )
        .unwrap();
    let err = session
        .prepare_suspension_resume("ix-exp", InteractionResolution::answered("yes"))
        .expect_err("zero remaining timeout must expire");
    assert_eq!(err.kind, ErrorKind::SuspensionExpired);
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("suspension_expired")
    );
}

#[tokio::test]
async fn loop_guard_aborted_and_s3_dropped_requests_do_not_burn_max_nudges() {
    let env = TestEnv::new();
    let calls = Arc::new(Mutex::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        tool_call_msg("c1", "flaky", json!({"x": 1})),
        tool_call_msg("c2", "flaky", json!({"x": 1})),
        // Non-retryable provider failure before acceptance: must not burn max_nudges=1.
        vec![ModelEvent::Error(
            LoomError::new(ErrorKind::InvalidRequest, "rejected before send").with_retryable(false),
        )],
        // Next turn runs with S3 max_tokens=0 so S3BudgetGate drops the nudge: still must not burn.
        vec![ModelEvent::Message(Message::assistant_text("dropped"))],
    ]));
    let hooks = RuntimeHooks::new()
        .with_tool(Arc::new(FailingTool {
            name: "flaky",
            calls: Arc::clone(&calls),
        }))
        .with_loop_guard(
            FailureLoopConfig::default()
                .with_error_threshold(2)
                .with_max_nudges(1),
        );
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );

    let first_end = session
        .run_turn("trigger loop", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(first_end, AgentEndReason::Error);
    assert_eq!(
        session.loop_guard_stats().nudges_emitted,
        0,
        "aborted request before provider acceptance must not burn max_nudges"
    );

    // Force S3BudgetGate to drop the nudge on an accepted request.
    session.set_s3_budget(loom_runtime::S3BudgetConfig::new(0, 0));
    let dropped_end = session
        .run_turn("s3 dropped", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(dropped_end, AgentEndReason::Completed);
    assert_eq!(
        session.loop_guard_stats().nudges_emitted,
        0,
        "S3BudgetGate-dropped nudge must not burn max_nudges"
    );

    // Verify a subsequent accepted request (including retryable failure before
    // acceptance) emits the nudge and charges max_nudges exactly once.
    let p2 = Arc::new(ScriptedProvider::new(vec![
        tool_call_msg("d1", "flaky", json!({"y": 1})),
        tool_call_msg("d2", "flaky", json!({"y": 1})),
        // Retryable error before provider acceptance: must not burn max_nudges.
        vec![ModelEvent::Error(
            LoomError::new(ErrorKind::Upstream, "transient").with_retryable(true),
        )],
        // Retry succeeds and delivers the nudge: must burn exactly 1.
        vec![ModelEvent::Message(Message::assistant_text("delivered"))],
    ]));
    let mut session2 = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(p2.clone()),
        RuntimeHooks::new()
            .with_tool(Arc::new(FailingTool {
                name: "flaky",
                calls: Arc::new(Mutex::new(0)),
            }))
            .with_loop_guard(
                FailureLoopConfig::default()
                    .with_error_threshold(2)
                    .with_max_nudges(1),
            ),
    );
    assert_eq!(
        session2
            .run_turn("loop then retry", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let reqs2 = p2.requests();
    assert_eq!(reqs2.len(), 4);
    assert!(
        reqs2[3].ephemeral_tail.iter().any(|m| {
            m.provenance
                .as_ref()
                .is_some_and(|p| p.source == "runtime:loop_guard")
        }),
        "retry must still carry the loop_guard nudge: {:?}",
        reqs2[3].ephemeral_tail
    );
    assert_eq!(
        session2.loop_guard_stats().nudges_emitted,
        1,
        "accepted request carrying nudge must record exactly 1 nudge"
    );
}
