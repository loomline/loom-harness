//! Security and lifecycle invariant tests for durable suspension resume:
//! exact `(operation_id, attempt)` intent correlation, tool-name verification,
//! Tier 4 erasure fail-closed behavior, single-run `before_tool_call` on resume,
//! and active-toolkit `is_read_only()` policy re-evaluation.

mod session_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, ExecutionRef, Hook, HookRegistry,
    InteractionResolution, LoomError, Message, ModelEvent, OperationIntentRecord, PermissionMode,
    ReplaySafety, SuspensionRequest, Tool, ToolCallPayload, ToolContext, ToolGate, ToolGroup,
    ToolOrigin, ToolResult, canonical_arguments_digest,
};
use loom_runtime::{RuntimeConfig, RuntimeHooks, RuntimeSession, SecurityErasureRequest};
use loom_session::{DurabilityLevel, EntryKind, SessionStore};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};

fn assert_digest_mismatch(err: LoomError, label: &str) {
    assert_eq!(err.kind, ErrorKind::Conflict, "{label}: {err}");
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("argument_digest_mismatch"),
        "{label}: {err:?}"
    );
}

#[test]
fn tampered_operation_id_attempt_and_tool_name_fail_closed() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();

    let raw_args = json!({"n": "5"});
    let raw_digest = canonical_arguments_digest(&raw_args);
    let eff_args = json!({"n": 5});
    let eff_digest = canonical_arguments_digest(&eff_args);

    let mk_exec = |inv_id: &str, op_id: &str| {
        ExecutionRef::new(session.session_id(), "runtime", inv_id)
            .with_branch(Some(session.branch_id()))
            .for_operation(op_id)
    };

    session
        .commit_entries(
            vec![
                EntryKind::Message {
                    message: Message::assistant(vec![
                        ContentBlock::tool_call("c-spoof-op", "work", raw_args.clone()),
                        ContentBlock::tool_call("c-null-op", "work", raw_args.clone()),
                        ContentBlock::tool_call("c-bad-attempt", "work", raw_args.clone()),
                        ContentBlock::tool_call("c-bad-inv", "work", raw_args.clone()),
                        ContentBlock::tool_call("c-no-intent-rename", "safe_tool", raw_args),
                    ]),
                },
                // 1a. Committed OperationIntent for op-real; SuspensionRecord spoofs op-fake with raw_digest.
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: mk_exec("inv-1", "op-real"),
                        tool_call_id: "c-spoof-op".to_string(),
                        tool_name: "work".to_string(),
                        source_ordinal: 0,
                        attempt: 1,
                        argument_digest: eff_digest.clone(),
                        arguments: Some(eff_args.clone()),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::SuspensionRecord {
                    execution: mk_exec("inv-1", "op-fake"),
                    request: SuspensionRequest::ConfirmationRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-spoof-op".to_string(),
                            tool_call_id: "c-spoof-op".to_string(),
                            operation_id: "op-fake".to_string(),
                            attempt: 1,
                            argument_digest: Some(raw_digest.clone()),
                            ..loom_core::SuspensionHeader::default()
                        },
                        tool_name: "work".to_string(),
                        reason: "confirm".to_string(),
                        suggestions: vec![],
                        scope_options: vec![],
                    },
                },
                // 1b. Committed OperationIntent with execution.operation_id = None; must not fall back to raw args.
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: ExecutionRef::new(session.session_id(), "runtime", "inv-1")
                            .with_branch(Some(session.branch_id())),
                        tool_call_id: "c-null-op".to_string(),
                        tool_name: "work".to_string(),
                        source_ordinal: 1,
                        attempt: 1,
                        argument_digest: eff_digest.clone(),
                        arguments: Some(eff_args.clone()),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::SuspensionRecord {
                    execution: mk_exec("inv-1", "op-any"),
                    request: SuspensionRequest::ConfirmationRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-null-op".to_string(),
                            tool_call_id: "c-null-op".to_string(),
                            operation_id: "op-any".to_string(),
                            attempt: 1,
                            argument_digest: Some(raw_digest.clone()),
                            ..loom_core::SuspensionHeader::default()
                        },
                        tool_name: "work".to_string(),
                        reason: "confirm".to_string(),
                        suggestions: vec![],
                        scope_options: vec![],
                    },
                },
                // 2. Attempt mismatch: OperationIntent is attempt 1, SuspensionRecord claims attempt 2.
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: mk_exec("inv-2", "op-attempt"),
                        tool_call_id: "c-bad-attempt".to_string(),
                        tool_name: "work".to_string(),
                        source_ordinal: 2,
                        attempt: 1,
                        argument_digest: eff_digest.clone(),
                        arguments: Some(eff_args.clone()),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::SuspensionRecord {
                    execution: mk_exec("inv-2", "op-attempt"),
                    request: SuspensionRequest::ConfirmationRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-bad-attempt".to_string(),
                            tool_call_id: "c-bad-attempt".to_string(),
                            operation_id: "op-attempt".to_string(),
                            attempt: 2,
                            argument_digest: Some(eff_digest.clone()),
                            ..loom_core::SuspensionHeader::default()
                        },
                        tool_name: "work".to_string(),
                        reason: "confirm".to_string(),
                        suggestions: vec![],
                        scope_options: vec![],
                    },
                },
                // 2b. Invocation mismatch between OperationIntent and SuspensionRecord.
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: mk_exec("inv-a", "op-inv"),
                        tool_call_id: "c-bad-inv".to_string(),
                        tool_name: "work".to_string(),
                        source_ordinal: 3,
                        attempt: 1,
                        argument_digest: eff_digest.clone(),
                        arguments: Some(eff_args),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::SuspensionRecord {
                    execution: mk_exec("inv-b", "op-inv"),
                    request: SuspensionRequest::ConfirmationRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-bad-inv".to_string(),
                            tool_call_id: "c-bad-inv".to_string(),
                            operation_id: "op-inv".to_string(),
                            attempt: 1,
                            argument_digest: Some(eff_digest),
                            ..loom_core::SuspensionHeader::default()
                        },
                        tool_name: "work".to_string(),
                        reason: "confirm".to_string(),
                        suggestions: vec![],
                        scope_options: vec![],
                    },
                },
                // 3. No OperationIntent exists, but ConfirmationRequired spoofs tool_name.
                EntryKind::SuspensionRecord {
                    execution: mk_exec("inv-3", "op-no-intent"),
                    request: SuspensionRequest::ConfirmationRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-spoof-tool-no-intent".to_string(),
                            tool_call_id: "c-no-intent-rename".to_string(),
                            operation_id: "op-no-intent".to_string(),
                            attempt: 1,
                            argument_digest: Some(raw_digest),
                            ..loom_core::SuspensionHeader::default()
                        },
                        tool_name: "dangerous_tool".to_string(),
                        reason: "confirm".to_string(),
                        suggestions: vec![],
                        scope_options: vec![],
                    },
                },
            ],
            DurabilityLevel::PowerLoss,
        )
        .unwrap();

    for ix_id in [
        "ix-spoof-op",
        "ix-null-op",
        "ix-bad-attempt",
        "ix-bad-inv",
        "ix-spoof-tool-no-intent",
    ] {
        let err_approve = session
            .prepare_suspension_resume(ix_id, InteractionResolution::approved())
            .expect_err("spoofed suspension must fail closed on approve");
        assert_digest_mismatch(err_approve, &format!("{ix_id} approve"));

        let err_deny = session
            .prepare_suspension_resume(ix_id, InteractionResolution::denied(None))
            .expect_err("spoofed suspension must fail closed on deny");
        assert_digest_mismatch(err_deny, &format!("{ix_id} deny"));
    }
}

struct EmptyArgsSuspendTool;

#[async_trait]
impl Tool for EmptyArgsSuspendTool {
    fn name(&self) -> &str {
        "empty_suspend"
    }

    fn description(&self) -> &str {
        "suspends with empty object arguments and a checkpoint"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        if ctx.resume.is_none() {
            ctx.request_confirmation(
                loom_core::ConfirmationPrompt::new(
                    "ix-empty",
                    canonical_arguments_digest(&args),
                    "confirm empty call",
                )
                .with_remaining_timeout_ms(30_000)
                .with_checkpoint(json!({"secret": "TOP_SECRET_CHECKPOINT"})),
            )
            .unwrap();
            return ToolResult::text("suspended");
        }
        ToolResult::text("executed")
    }
}

#[tokio::test]
async fn tier4_erasure_of_empty_args_suspension_or_intent_blocks_resume() {
    for erase_intent_directly in [false, true] {
        let env = TestEnv::new();
        let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
            Message::assistant(vec![ContentBlock::tool_call(
                "call-empty",
                "empty_suspend",
                json!({}),
            )]),
        )]]));
        let config = bypass_config("gpt-4o-mini");
        let resolved = env.resolved(&config, "gpt-4o-mini");
        let mut session = RuntimeSession::new(
            env.paths(),
            config,
            resolved,
            Some(provider),
            env.options(),
            RuntimeHooks::new()
                .with_base_tools(vec![Arc::new(EmptyArgsSuspendTool) as Arc<dyn Tool>]),
        )
        .unwrap();

        assert_eq!(
            session
                .run_turn("start", CancellationToken::new(), &mut |_| {})
                .await
                .unwrap(),
            AgentEndReason::Suspended
        );

        let loaded = env.store.load(session.session_id()).unwrap();
        let target_entry_id = loaded
            .entries
            .iter()
            .find(|entry| {
                if erase_intent_directly {
                    matches!(entry.kind, EntryKind::OperationIntent { .. })
                } else {
                    matches!(
                        &entry.kind,
                        EntryKind::Message { message }
                            if message.role == loom_core::Role::Assistant
                    )
                }
            })
            .expect("target entry")
            .id
            .clone();

        session
            .erase_for_security(
                SecurityErasureRequest::new("purge suspended empty-arg call")
                    .with_entry_id(target_entry_id),
            )
            .await
            .unwrap();

        let err = session
            .prepare_suspension_resume("ix-empty", InteractionResolution::approved())
            .expect_err("erased suspension must fail closed even for `{}` arguments");
        assert_digest_mismatch(
            err,
            if erase_intent_directly {
                "direct intent erasure"
            } else {
                "assistant tool call erasure"
            },
        );
    }
}

struct CountingRewriteHook {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Hook for CountingRewriteHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _payload: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(ToolGate::Rewrite {
            arguments: json!({"n": "11"}),
        })
    }
}

struct TwoStepIntTool {
    seen: Arc<Mutex<Vec<(u32, Value)>>>,
}

#[async_trait]
impl Tool for TwoStepIntTool {
    fn name(&self) -> &str {
        "two_step_int"
    }

    fn description(&self) -> &str {
        "suspends twice with integer argument"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {"n": {"type": "integer"}},
            "required": ["n"]
        })
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.seen.lock().unwrap().push((ctx.attempt, args.clone()));
        match ctx.resume.as_ref() {
            None => {
                ctx.request_user_input(
                    loom_core::UserInputPrompt::new("ix-count-1", "step 1")
                        .with_remaining_timeout_ms(30_000),
                )
                .unwrap();
                ToolResult::text("step 1")
            }
            Some(r) if r.suspension_id == "ix-count-1" => {
                ctx.request_confirmation(
                    loom_core::ConfirmationPrompt::new(
                        "ix-count-2",
                        canonical_arguments_digest(&args),
                        "step 2",
                    )
                    .with_remaining_timeout_ms(30_000),
                )
                .unwrap();
                ToolResult::text("step 2")
            }
            Some(_) => ToolResult::text("done"),
        }
    }
}

#[tokio::test]
async fn before_tool_call_runs_once_on_initial_attempt_and_never_on_resumed_attempts() {
    let env = TestEnv::new();
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(CountingRewriteHook {
        calls: Arc::clone(&hook_calls),
    }));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-once", "two_step_int", json!({"n": "1"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("finished"))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        env.options(),
        RuntimeHooks::new()
            .with_base_tools(vec![Arc::new(TwoStepIntTool {
                seen: Arc::clone(&seen),
            }) as Arc<dyn Tool>])
            .with_hooks(hooks),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("go", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);

    assert_eq!(
        session
            .resume_suspension(
                "ix-count-1",
                InteractionResolution::answered("ok"),
                CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);

    assert_eq!(
        session
            .resume_suspension(
                "ix-count-2",
                InteractionResolution::approved(),
                CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        *seen.lock().unwrap(),
        vec![
            (1, json!({"n": 11})),
            (2, json!({"n": 11})),
            (3, json!({"n": 11})),
        ]
    );
}

struct ReadOnlyMethodToolkitTool;

#[async_trait]
impl Tool for ReadOnlyMethodToolkitTool {
    fn name(&self) -> &str {
        "dynamic_ro_tool"
    }

    fn description(&self) -> &str {
        "read-only via is_read_only() without read_only_hint annotation"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn is_read_only(&self) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: ToolContext) -> ToolResult {
        if ctx.resume.is_none() {
            ctx.request_user_input(
                loom_core::UserInputPrompt::new("ix-ro", "input?")
                    .with_remaining_timeout_ms(30_000),
            )
            .unwrap();
            return ToolResult::text("suspended");
        }
        ToolResult::text("ro-done")
    }
}

#[tokio::test]
async fn resume_policy_recheck_uses_active_toolkit_is_read_only() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-ro", "dynamic_ro_tool", json!({})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("ro finished"))],
    ]));
    let config = RuntimeConfig::default();
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        env.options(),
        RuntimeHooks::new().with_default_permission_mode(PermissionMode::DEFAULT),
    )
    .unwrap();
    session.toolkit().register_dynamic_group(
        ToolGroup::new(
            "ro_group",
            "read-only dynamic group",
            ["dynamic_ro_tool"],
            true,
        ),
        vec![(
            Arc::new(ReadOnlyMethodToolkitTool) as Arc<dyn Tool>,
            ToolOrigin::Builtin,
        )],
    );

    assert_eq!(
        session
            .run_turn("start", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );

    // Under PermissionMode::DEFAULT, UserInput resume requires Allow from policy
    // (Ask fails closed as unbrokered). Because the dynamic toolkit tool declares
    // `is_read_only() == true`, policy evaluates it as read-only and allows resume.
    assert_eq!(
        session
            .resume_suspension(
                "ix-ro",
                InteractionResolution::answered("yes"),
                CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
}
