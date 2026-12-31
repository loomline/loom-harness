//! Regression tests for `ContinuationPolicy.{allow_replay_safe_retry, max_restarts}`,
//! `Tool::replay_safety()` recording, and deferred user `MessageStart` on
//! pre-commit failures.

mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, ErrorKind,
    ExecutionRef, ExecutionTrigger, Message, ModelEvent, OperationIntentRecord,
    OperationOutcomeStatus, ReplaySafety, Role, Tool, ToolContext, ToolResult,
    canonical_arguments_digest,
};
use loom_runtime::{ContinuationPolicy, PermissionRuleConfig, RuntimeHooks, RuntimeSession};
use loom_session::{DurabilityLevel, EntryKind, SessionStore};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};

struct CountingReplayTool {
    name: &'static str,
    safety: ReplaySafety,
    calls: Arc<AtomicUsize>,
    seen_checkpoints: Arc<std::sync::Mutex<Vec<Option<Value>>>>,
}

#[async_trait]
impl Tool for CountingReplayTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "counting tool"
    }
    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"v": {"type": "string"}}})
    }
    fn replay_safety(&self) -> ReplaySafety {
        self.safety.clone()
    }
    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen_checkpoints
            .lock()
            .unwrap()
            .push(ctx.resume.and_then(|r| r.checkpoint));
        ToolResult::text(format!("ran {} with {args}", self.name))
    }
}

fn seed_interrupted_intents(env: &TestEnv, safe_args: Value, safe_digest: String) -> String {
    let session = env.store.create().unwrap();
    let inv_exec = ExecutionRef::new(&session.id, "runtime", "inv-crash");
    let op_unsafe = inv_exec.for_operation("op-unsafe");
    let op_safe = inv_exec.for_operation("op-safe");
    env.store
        .commit_batch(
            &session.id,
            None,
            "main",
            vec![
                EntryKind::InvocationStarted {
                    execution: inv_exec.clone(),
                    parent_invocation_id: None,
                    root_invocation_id: "inv-crash".to_string(),
                    trigger: ExecutionTrigger::UserInput,
                    client_request_id: None,
                },
                EntryKind::Message {
                    message: Message::user("run tools"),
                },
                EntryKind::Message {
                    message: Message::assistant(vec![
                        ContentBlock::tool_call("c-unsafe", "unsafe_op", json!({"v": "1"})),
                        ContentBlock::tool_call("c-safe", "safe_op", safe_args.clone()),
                    ]),
                },
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: op_unsafe,
                        tool_call_id: "c-unsafe".to_string(),
                        tool_name: "unsafe_op".to_string(),
                        source_ordinal: 0,
                        attempt: 1,
                        argument_digest: canonical_arguments_digest(&json!({"v": "1"})),
                        arguments: Some(json!({"v": "1"})),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: op_safe,
                        tool_call_id: "c-safe".to_string(),
                        tool_name: "safe_op".to_string(),
                        source_ordinal: 1,
                        attempt: 1,
                        argument_digest: safe_digest,
                        arguments: Some(safe_args),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::ReplaySafe {
                            idempotency_key: "idem-safe-1".to_string(),
                        },
                    },
                },
            ],
            None,
            None,
            DurabilityLevel::PowerLoss,
        )
        .unwrap();
    session.id
}

#[tokio::test]
async fn resume_load_never_auto_executes_replay_safe_intents_and_continue_retries_only_safe() {
    let env = TestEnv::new();
    let safe_args = json!({"v": "ok"});
    let safe_digest = canonical_arguments_digest(&safe_args);
    let session_id = seed_interrupted_intents(&env, safe_args, safe_digest);

    let unsafe_calls = Arc::new(AtomicUsize::new(0));
    let safe_calls = Arc::new(AtomicUsize::new(0));
    let seen_checkpoints = Arc::new(std::sync::Mutex::new(Vec::new()));
    let tools: Vec<Arc<dyn Tool>> = vec![
        Arc::new(CountingReplayTool {
            name: "unsafe_op",
            safety: ReplaySafety::NotReplaySafe,
            calls: unsafe_calls.clone(),
            seen_checkpoints: Arc::new(std::sync::Mutex::new(Vec::new())),
        }),
        Arc::new(CountingReplayTool {
            name: "safe_op",
            safety: ReplaySafety::ReplaySafe {
                idempotency_key: "idem-safe-1".to_string(),
            },
            calls: safe_calls.clone(),
            seen_checkpoints: seen_checkpoints.clone(),
        }),
    ];

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("continued"),
    )]]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let (mut session, report) = RuntimeSession::resume_load(loom_runtime::ResumeLoadRequest {
        paths: env.paths(),
        config,
        resolved_model: resolved,
        session_id: session_id.clone(),
        provider: Some(provider.clone()),
        options: env.options(),
        hooks: RuntimeHooks::new().with_base_tools(tools),
        takeover: false,
    })
    .unwrap();

    assert_eq!(
        report.closed_orphan_operations,
        vec!["op-unsafe", "op-safe"]
    );
    assert_eq!(safe_calls.load(Ordering::SeqCst), 0);
    assert_eq!(unsafe_calls.load(Ordering::SeqCst), 0);
    assert_eq!(provider.requests().len(), 0);

    let (_id, reason) = session
        .continue_work(
            ContinuationPolicy {
                allow_replay_safe_retry: true,
                max_restarts: 2,
                recovery_note: None,
            },
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        unsafe_calls.load(Ordering::SeqCst),
        0,
        "NotReplaySafe intents must never be retried"
    );
    assert_eq!(
        safe_calls.load(Ordering::SeqCst),
        1,
        "ReplaySafe intent must be retried exactly once"
    );
    let checkpoints = seen_checkpoints.lock().unwrap();
    assert_eq!(
        checkpoints[0],
        Some(json!({"idempotency_key": "idem-safe-1"}))
    );

    let after = env.store.load(&session_id).unwrap();
    assert!(after.entries.iter().any(|entry| matches!(
        &entry.kind,
        EntryKind::OperationOutcome { outcome }
            if outcome.tool_name == "safe_op"
                && outcome.attempt == 2
                && outcome.status == OperationOutcomeStatus::Completed
    )));
}

#[tokio::test]
async fn continue_work_enforces_max_restarts_and_fails_closed_on_policy_or_digest() {
    let env = TestEnv::new();
    let safe_args = json!({"v": "ok"});
    let safe_digest = canonical_arguments_digest(&safe_args);
    let session_id = seed_interrupted_intents(&env, safe_args, safe_digest);

    let safe_calls = Arc::new(AtomicUsize::new(0));
    let tools: Vec<Arc<dyn Tool>> = vec![Arc::new(CountingReplayTool {
        name: "safe_op",
        safety: ReplaySafety::ReplaySafe {
            idempotency_key: "idem-safe-1".to_string(),
        },
        calls: safe_calls.clone(),
        seen_checkpoints: Arc::new(std::sync::Mutex::new(Vec::new())),
    })];

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("first"),
    )]]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut deny_config = config.clone();
    deny_config.permissions.rules.push(PermissionRuleConfig {
        action: "deny".to_string(),
        tool: "safe_op".to_string(),
        command: None,
        path: None,
        workdir: None,
        argument_contains: None,
        reason: Some("denied by updated policy".to_string()),
    });
    let (mut denied_session, _report) =
        RuntimeSession::resume_load(loom_runtime::ResumeLoadRequest {
            paths: env.paths(),
            config: deny_config,
            resolved_model: resolved.clone(),
            session_id: session_id.clone(),
            provider: Some(provider.clone()),
            options: env.options(),
            hooks: RuntimeHooks::new().with_base_tools(tools.clone()),
            takeover: false,
        })
        .unwrap();

    let err = denied_session
        .continue_work(
            ContinuationPolicy {
                allow_replay_safe_retry: true,
                max_restarts: 1,
                recovery_note: None,
            },
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Permission);
    assert_eq!(safe_calls.load(Ordering::SeqCst), 0);
    drop(denied_session);

    // Retry with allowing policy succeeds once, then second restart hits max_restarts.
    let (mut ok_session, _) = RuntimeSession::resume_load(loom_runtime::ResumeLoadRequest {
        paths: env.paths(),
        config: config.clone(),
        resolved_model: resolved.clone(),
        session_id: session_id.clone(),
        provider: Some(Arc::new(ScriptedProvider::new(vec![
            vec![ModelEvent::Message(Message::assistant_text("ok1"))],
            vec![ModelEvent::Message(Message::assistant_text("ok2"))],
        ]))),
        options: env.options(),
        hooks: RuntimeHooks::new().with_base_tools(tools),
        takeover: false,
    })
    .unwrap();
    let (_inv, reason) = ok_session
        .continue_work(
            ContinuationPolicy {
                allow_replay_safe_retry: false,
                max_restarts: 1,
                recovery_note: None,
            },
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let budget_err = ok_session
        .continue_work(
            ContinuationPolicy {
                allow_replay_safe_retry: false,
                max_restarts: 1,
                recovery_note: None,
            },
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(budget_err.kind, ErrorKind::BudgetExhausted);
    assert_eq!(
        budget_err
            .details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("max_restarts_exceeded")
    );

    // Digest mismatch fails closed without executing the tool.
    let bad_session_id =
        seed_interrupted_intents(&env, json!({"v": "tampered"}), "sha256:wrong".into());
    let calls_after_tamper = Arc::new(AtomicUsize::new(0));
    let (mut tampered_session, _) = RuntimeSession::resume_load(loom_runtime::ResumeLoadRequest {
        paths: env.paths(),
        config,
        resolved_model: resolved,
        session_id: bad_session_id.clone(),
        provider: Some(Arc::new(ScriptedProvider::new(vec![]))),
        options: env.options(),
        hooks: RuntimeHooks::new().with_base_tools(vec![Arc::new(CountingReplayTool {
            name: "safe_op",
            safety: ReplaySafety::ReplaySafe {
                idempotency_key: "idem-safe-1".to_string(),
            },
            calls: calls_after_tamper.clone(),
            seen_checkpoints: Arc::new(std::sync::Mutex::new(Vec::new())),
        }) as Arc<dyn Tool>]),
        takeover: false,
    })
    .unwrap();
    let digest_err = tampered_session
        .continue_work(
            ContinuationPolicy {
                allow_replay_safe_retry: true,
                max_restarts: 1,
                recovery_note: None,
            },
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(digest_err.kind, ErrorKind::Conflict);
    assert_eq!(calls_after_tamper.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn fenced_writer_emits_zero_user_message_events_on_initial_prompt() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session1 = RuntimeSession::new(
        env.paths(),
        config.clone(),
        resolved.clone(),
        Some(Arc::new(ScriptedProvider::new(vec![vec![
            ModelEvent::Message(Message::assistant_text("unreachable")),
        ]]))),
        env.options().with_acquire_writer_lease(true),
        RuntimeHooks::new(),
    )
    .unwrap();
    let sid = session1.session_id().to_string();

    // Fence session1 via takeover by session2.
    let _session2 = RuntimeSession::resume_load(loom_runtime::ResumeLoadRequest {
        paths: env.paths(),
        config,
        resolved_model: resolved,
        session_id: sid.clone(),
        provider: Some(Arc::new(ScriptedProvider::new(vec![]))),
        options: env.options().with_acquire_writer_lease(true),
        hooks: RuntimeHooks::new(),
        takeover: true,
    })
    .unwrap();

    let mut events = Vec::new();
    let err = session1
        .run_turn(
            AgentInput::text("fenced prompt"),
            CancellationToken::new(),
            &mut |ev| events.push(ev.clone()),
        )
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Conflict);
    assert!(
        events.iter().all(|ev| !matches!(
            ev,
            AgentEvent::MessageStart { message } | AgentEvent::MessageEnd { message }
                if message.role == Role::User
        )),
        "fenced commit must emit zero user MessageStart/MessageEnd events: {events:?}"
    );
    let stored = env.store.load(&sid).unwrap();
    assert!(
        stored
            .entries
            .iter()
            .all(|entry| !matches!(entry.kind, EntryKind::Message { .. })),
        "fenced commit must not persist any user message: {:?}",
        stored.entries
    );
}
