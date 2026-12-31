//! Regression tests verifying canonical argument digest consistency and
//! effective argument preservation when suspending and resuming tool calls
//! affected by schema coercion or `before_tool_call` rewrites.

mod session_support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, ExecutionRef, Hook, HookRegistry,
    InteractionKind, InteractionResolution, LoomError, Message, ModelEvent, OperationIntentRecord,
    PermissionMode, ReplaySafety, SuspensionRequest, Tool, ToolCallPayload, ToolContext, ToolGate,
    ToolResult, canonical_arguments_digest,
};
use loom_runtime::{PermissionRuleConfig, RuntimeConfig, RuntimeHooks, RuntimeSession};
use loom_session::{DurabilityLevel, EntryKind, SessionStore, pending_interactions};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};

struct CoercedSuspendTool {
    tool_name: &'static str,
    seen_args: Arc<Mutex<Vec<(u32, Value)>>>,
    use_confirmation: bool,
}

#[async_trait]
impl Tool for CoercedSuspendTool {
    fn name(&self) -> &str {
        self.tool_name
    }

    fn description(&self) -> &str {
        "tool with integer and boolean schema parameters that suspends once"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "n": {"type": "integer"},
                "flag": {"type": "boolean"},
                "target": {"type": "string"}
            },
            "required": ["n"]
        })
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.seen_args
            .lock()
            .unwrap()
            .push((ctx.attempt, args.clone()));
        if ctx.resume.is_none() {
            if self.use_confirmation {
                ctx.request_confirmation(
                    loom_core::ConfirmationPrompt::new(
                        "ix-coerced",
                        canonical_arguments_digest(&args),
                        "confirm coerced action",
                    )
                    .with_scope_options(vec!["once".to_string()])
                    .with_remaining_timeout_ms(30_000),
                )
                .unwrap();
            } else {
                ctx.request_user_input(
                    loom_core::UserInputPrompt::new("ix-coerced", "proceed?")
                        .with_options(vec!["yes".to_string()])
                        .with_remaining_timeout_ms(30_000),
                )
                .unwrap();
            }
            return ToolResult::text("suspended");
        }
        ToolResult::text(format!("executed:{}", args))
    }
}

struct MultiStepRewrittenTool {
    seen_args: Arc<Mutex<Vec<(u32, Value)>>>,
}

#[async_trait]
impl Tool for MultiStepRewrittenTool {
    fn name(&self) -> &str {
        "work"
    }

    fn description(&self) -> &str {
        "suspends twice and records every attempt's arguments"
    }

    fn parameters(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "n": {"type": "integer"},
                "target": {"type": "string"}
            },
            "required": ["n", "target"]
        })
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.seen_args
            .lock()
            .unwrap()
            .push((ctx.attempt, args.clone()));
        match ctx.resume.as_ref() {
            None => {
                ctx.request_user_input(
                    loom_core::UserInputPrompt::new("ix-rw-1", "step 1?")
                        .with_options(vec!["go".to_string()])
                        .with_remaining_timeout_ms(30_000),
                )
                .unwrap();
                ToolResult::text("suspended step 1")
            }
            Some(resume) if resume.suspension_id == "ix-rw-1" => {
                ctx.request_confirmation(
                    loom_core::ConfirmationPrompt::new(
                        "ix-rw-2",
                        canonical_arguments_digest(&args),
                        "confirm rewritten call",
                    )
                    .with_scope_options(vec!["once".to_string()])
                    .with_remaining_timeout_ms(30_000),
                )
                .unwrap();
                ToolResult::text("suspended step 2")
            }
            Some(_) => ToolResult::text(format!("done:{}", args)),
        }
    }
}

struct RewriteArgsHook {
    new_name: Option<&'static str>,
    new_args: Value,
}

#[async_trait]
impl Hook for RewriteArgsHook {
    async fn before_tool_call(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        payload: &mut ToolCallPayload,
    ) -> Result<ToolGate, LoomError> {
        if let Some(name) = self.new_name {
            payload.tool_name = name.to_string();
        }
        Ok(ToolGate::Rewrite {
            arguments: self.new_args.clone(),
        })
    }
}

fn tool_results_for(messages: &[Message], tool_call_id: &str) -> Vec<(bool, String)> {
    let mut found = Vec::new();
    for msg in messages {
        for block in &msg.content {
            if let ContentBlock::ToolResult {
                tool_call_id: id,
                is_error,
                content,
                ..
            } = block
                && id == tool_call_id
            {
                let text = content
                    .iter()
                    .filter_map(|c| match c {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<String>();
                found.push((*is_error, text));
            }
        }
    }
    found
}

#[tokio::test]
async fn coerced_arguments_suspend_and_resume_approved_with_coerced_values() {
    let env = TestEnv::new();
    let seen_args = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(CoercedSuspendTool {
        tool_name: "count_tool",
        seen_args: Arc::clone(&seen_args),
        use_confirmation: true,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call(
                "call-coerce-ok",
                "count_tool",
                json!({"n": "5", "flag": "true"}),
            ),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("coerced done"))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options(),
        RuntimeHooks::new().with_base_tools(vec![tool as Arc<dyn Tool>]),
    )
    .unwrap();

    let reason = session
        .run_turn("run", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Suspended);

    let expected_effective = json!({"n": 5, "flag": true});
    let expected_digest = canonical_arguments_digest(&expected_effective);

    // Pending interaction must surface the effective coerced arguments matching the digest.
    let loaded = env.store.load(session.session_id()).unwrap();
    let pending = pending_interactions(&loaded).unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].argument_digest.as_deref(),
        Some(expected_digest.as_str())
    );
    match &pending[0].kind {
        InteractionKind::ToolApproval { arguments, .. } => {
            assert_eq!(arguments, &expected_effective);
        }
        other => panic!("expected ToolApproval, got {other:?}"),
    }

    let resumed = session
        .resume_suspension(
            "ix-coerced",
            InteractionResolution::approved(),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(resumed, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 2);

    let calls = seen_args.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], (1, expected_effective.clone()));
    assert_eq!(calls[1], (2, expected_effective));
}

#[tokio::test]
async fn coerced_arguments_suspend_and_resume_denied_without_digest_mismatch() {
    let env = TestEnv::new();
    let seen_args = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(CoercedSuspendTool {
        tool_name: "count_tool",
        seen_args: Arc::clone(&seen_args),
        use_confirmation: false,
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-coerce-deny", "count_tool", json!({"n": "5"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("acknowledged"))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options(),
        RuntimeHooks::new().with_base_tools(vec![tool as Arc<dyn Tool>]),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("run", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );

    let reason = session
        .resume_suspension(
            "ix-coerced",
            InteractionResolution::denied(Some("operator rejected".to_string())),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(seen_args.lock().unwrap().len(), 1);
    assert_eq!(provider.requests().len(), 2);

    let results = tool_results_for(&session.project().unwrap(), "call-coerce-deny");
    assert_eq!(results.len(), 1);
    assert!(results[0].0);
    assert!(results[0].1.contains("operator rejected"));
}

#[tokio::test]
async fn before_tool_call_rewritten_arguments_suspend_and_resume_approved_with_rewritten_values() {
    let env = TestEnv::new();
    let seen_args = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(MultiStepRewrittenTool {
        seen_args: Arc::clone(&seen_args),
    });
    let mut hook_registry = HookRegistry::new();
    hook_registry.add(Arc::new(RewriteArgsHook {
        new_name: None,
        new_args: json!({"n": "42", "target": "rewritten.txt"}),
    }));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-rw-ok", "work", json!({"n": "5", "target": "raw.txt"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text(
            "rewritten done",
        ))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options(),
        RuntimeHooks::new()
            .with_base_tools(vec![tool as Arc<dyn Tool>])
            .with_hooks(hook_registry),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("start", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );

    // Step 1 -> re-enters with rewritten + coerced args and suspends at step 2.
    assert_eq!(
        session
            .resume_suspension(
                "ix-rw-1",
                InteractionResolution::answered("go"),
                CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );

    let expected_effective = json!({"n": 42, "target": "rewritten.txt"});
    let loaded_mid = env.store.load(session.session_id()).unwrap();
    let pending_mid = pending_interactions(&loaded_mid).unwrap();
    assert_eq!(pending_mid.len(), 1);
    match &pending_mid[0].kind {
        InteractionKind::ToolApproval { arguments, .. } => {
            assert_eq!(arguments, &expected_effective);
        }
        other => panic!("expected ToolApproval at step 2, got {other:?}"),
    }

    // Step 2 -> completes with rewritten + coerced args.
    assert_eq!(
        session
            .resume_suspension(
                "ix-rw-2",
                InteractionResolution::approved(),
                CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    assert_eq!(provider.requests().len(), 2);

    let calls = seen_args.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0], (1, expected_effective.clone()));
    assert_eq!(calls[1], (2, expected_effective.clone()));
    assert_eq!(calls[2], (3, expected_effective));
}

#[tokio::test]
async fn before_tool_call_rewritten_arguments_suspend_and_resume_denied_cleanly() {
    let env = TestEnv::new();
    let seen_args = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(CoercedSuspendTool {
        tool_name: "count_tool",
        seen_args: Arc::clone(&seen_args),
        use_confirmation: true,
    });
    let mut hook_registry = HookRegistry::new();
    hook_registry.add(Arc::new(RewriteArgsHook {
        new_name: None,
        new_args: json!({"n": 99, "target": "rewritten.txt"}),
    }));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call(
                "call-rw-deny",
                "count_tool",
                json!({"n": "1", "target": "raw.txt"}),
            ),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("denied ok"))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options(),
        RuntimeHooks::new()
            .with_base_tools(vec![tool as Arc<dyn Tool>])
            .with_hooks(hook_registry),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("start", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );

    let reason = session
        .resume_suspension(
            "ix-coerced",
            InteractionResolution::denied(Some("deny rewritten".to_string())),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(seen_args.lock().unwrap().len(), 1);
    let results = tool_results_for(&session.project().unwrap(), "call-rw-deny");
    assert_eq!(results.len(), 1);
    assert!(results[0].0);
    assert!(results[0].1.contains("deny rewritten"));
}

#[tokio::test]
async fn before_tool_call_rewritten_tool_name_resumes_effective_tool_with_rewritten_args() {
    let env = TestEnv::new();
    let alias_seen = Arc::new(Mutex::new(Vec::new()));
    let effective_seen = Arc::new(Mutex::new(Vec::new()));
    let alias_tool = Arc::new(CoercedSuspendTool {
        tool_name: "alias_tool",
        seen_args: Arc::clone(&alias_seen),
        use_confirmation: false,
    });
    let effective_tool = Arc::new(CoercedSuspendTool {
        tool_name: "effective_tool",
        seen_args: Arc::clone(&effective_seen),
        use_confirmation: false,
    });
    let mut hook_registry = HookRegistry::new();
    hook_registry.add(Arc::new(RewriteArgsHook {
        new_name: Some("effective_tool"),
        new_args: json!({"n": "7", "target": "redirected"}),
    }));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-rename", "alias_tool", json!({"n": "1"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("renamed done"))],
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
            .with_base_tools(vec![
                alias_tool as Arc<dyn Tool>,
                effective_tool as Arc<dyn Tool>,
            ])
            .with_hooks(hook_registry),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("start", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );

    assert_eq!(
        session
            .resume_suspension(
                "ix-coerced",
                InteractionResolution::answered("yes"),
                CancellationToken::new(),
                &mut |_| {},
            )
            .await
            .unwrap(),
        AgentEndReason::Completed
    );

    assert!(alias_seen.lock().unwrap().is_empty());
    let expected = json!({"n": 7, "target": "redirected"});
    let calls = effective_seen.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0], (1, expected.clone()));
    assert_eq!(calls[1], (2, expected));
}

#[tokio::test]
async fn resume_policy_recheck_evaluates_rewritten_effective_arguments() {
    let env = TestEnv::new();
    let seen_args = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(CoercedSuspendTool {
        tool_name: "count_tool",
        seen_args,
        use_confirmation: true,
    });
    let mut hook_registry = HookRegistry::new();
    hook_registry.add(Arc::new(RewriteArgsHook {
        new_name: None,
        new_args: json!({"n": 5, "target": "forbidden.txt"}),
    }));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant(vec![ContentBlock::tool_call(
            "call-pol",
            "count_tool",
            json!({"n": "5", "target": "safe.txt"}),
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
            .with_base_tools(vec![tool as Arc<dyn Tool>])
            .with_hooks(hook_registry),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("start", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );
    let sid = session.session_id().to_string();
    drop(session);

    // Reload with a path rule denying the rewritten target (only matched when
    // resume policy recheck inspects effective arguments rather than raw args).
    let mut hardened_cfg = RuntimeConfig::default();
    hardened_cfg.permissions.rules.push(PermissionRuleConfig {
        action: "deny".to_string(),
        tool: "count_tool".to_string(),
        path: Some("forbidden.txt".to_string()),
        reason: Some("rewritten target denied".to_string()),
        ..Default::default()
    });
    let path_annotated_tool = Arc::new(PathAnnotatedTool);
    let resumed_sess = RuntimeSession::resume(
        env.paths(),
        hardened_cfg.clone(),
        env.resolved(&hardened_cfg, "gpt-4o-mini"),
        &sid,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options(),
        RuntimeHooks::new()
            .with_default_permission_mode(PermissionMode::DEFAULT)
            .with_base_tools(vec![path_annotated_tool as Arc<dyn Tool>]),
    )
    .unwrap();

    let err = resumed_sess
        .prepare_suspension_resume("ix-coerced", InteractionResolution::approved())
        .expect_err("policy rule on rewritten path must deny resume");
    assert_eq!(err.kind, ErrorKind::Permission);
}

struct PathAnnotatedTool;

#[async_trait]
impl Tool for PathAnnotatedTool {
    fn name(&self) -> &str {
        "count_tool"
    }

    fn description(&self) -> &str {
        "path-annotated tool"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object"})
    }

    fn annotations(&self) -> loom_core::ToolAnnotations {
        loom_core::ToolAnnotations::default().with_path_arg("target")
    }

    async fn execute(&self, _args: Value, _ctx: ToolContext) -> ToolResult {
        ToolResult::text("ok")
    }
}

#[test]
fn tampered_suspension_digest_and_intent_payload_fail_closed() {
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
    let effective_args = json!({"n": 5});
    let effective_digest = canonical_arguments_digest(&effective_args);
    let raw_digest = canonical_arguments_digest(&raw_args);

    let mk_exec = |op_id: &str| {
        ExecutionRef::new(session.session_id(), "runtime", "inv-tamper")
            .with_branch(Some(session.branch_id()))
            .for_operation(op_id)
    };

    session
        .commit_entries(
            vec![
                EntryKind::Message {
                    message: Message::assistant(vec![
                        ContentBlock::tool_call("c-a", "count_tool", raw_args.clone()),
                        ContentBlock::tool_call("c-b", "count_tool", raw_args.clone()),
                        ContentBlock::tool_call("c-c", "count_tool", raw_args.clone()),
                        ContentBlock::tool_call("c-d", "count_tool", raw_args.clone()),
                        ContentBlock::tool_call("c-e", "count_tool", raw_args),
                    ]),
                },
                // Case A: SuspensionRecord.argument_digest tampered to disagree with OperationIntent.
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: mk_exec("op-a"),
                        tool_call_id: "c-a".to_string(),
                        tool_name: "count_tool".to_string(),
                        source_ordinal: 0,
                        attempt: 1,
                        argument_digest: effective_digest.clone(),
                        arguments: Some(effective_args.clone()),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::SuspensionRecord {
                    execution: mk_exec("op-a"),
                    request: SuspensionRequest::ConfirmationRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-tamper-susp-digest".to_string(),
                            tool_call_id: "c-a".to_string(),
                            operation_id: "op-a".to_string(),
                            attempt: 1,
                            argument_digest: Some(raw_digest.clone()),
                            ..loom_core::SuspensionHeader::default()
                        },
                        tool_name: "count_tool".to_string(),
                        reason: "confirm".to_string(),
                        suggestions: vec![],
                        scope_options: vec![],
                    },
                },
                // Case B: OperationIntent.arguments payload tampered after digest was recorded.
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: mk_exec("op-b"),
                        tool_call_id: "c-b".to_string(),
                        tool_name: "count_tool".to_string(),
                        source_ordinal: 1,
                        attempt: 1,
                        argument_digest: effective_digest.clone(),
                        arguments: Some(json!({"n": 999})),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::SuspensionRecord {
                    execution: mk_exec("op-b"),
                    request: SuspensionRequest::ConfirmationRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-tamper-intent-args".to_string(),
                            tool_call_id: "c-b".to_string(),
                            operation_id: "op-b".to_string(),
                            attempt: 1,
                            argument_digest: Some(effective_digest.clone()),
                            ..loom_core::SuspensionHeader::default()
                        },
                        tool_name: "count_tool".to_string(),
                        reason: "confirm".to_string(),
                        suggestions: vec![],
                        scope_options: vec![],
                    },
                },
                // Case C: OperationIntent.argument_digest tampered to disagree with SuspensionRecord.
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: mk_exec("op-c"),
                        tool_call_id: "c-c".to_string(),
                        tool_name: "count_tool".to_string(),
                        source_ordinal: 2,
                        attempt: 1,
                        argument_digest: "sha256:tampered-intent".to_string(),
                        arguments: Some(effective_args.clone()),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::SuspensionRecord {
                    execution: mk_exec("op-c"),
                    request: SuspensionRequest::UserInput {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-tamper-intent-digest".to_string(),
                            tool_call_id: "c-c".to_string(),
                            operation_id: "op-c".to_string(),
                            attempt: 1,
                            argument_digest: Some(effective_digest.clone()),
                            ..loom_core::SuspensionHeader::default()
                        },
                        prompt: "ok?".to_string(),
                        options: vec![],
                    },
                },
                // Case D: OperationIntent.arguments missing/erased and raw ToolCall args mismatch digest.
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: mk_exec("op-d"),
                        tool_call_id: "c-d".to_string(),
                        tool_name: "count_tool".to_string(),
                        source_ordinal: 3,
                        attempt: 1,
                        argument_digest: effective_digest.clone(),
                        arguments: None,
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::SuspensionRecord {
                    execution: mk_exec("op-d"),
                    request: SuspensionRequest::UserInput {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-missing-intent-args".to_string(),
                            tool_call_id: "c-d".to_string(),
                            operation_id: "op-d".to_string(),
                            attempt: 1,
                            argument_digest: Some(effective_digest.clone()),
                            ..loom_core::SuspensionHeader::default()
                        },
                        prompt: "ok?".to_string(),
                        options: vec![],
                    },
                },
                // Case E: ConfirmationRequired.tool_name tampered to disagree with OperationIntent.
                EntryKind::OperationIntent {
                    intent: OperationIntentRecord {
                        execution: mk_exec("op-e"),
                        tool_call_id: "c-e".to_string(),
                        tool_name: "count_tool".to_string(),
                        source_ordinal: 4,
                        attempt: 1,
                        argument_digest: effective_digest.clone(),
                        arguments: Some(effective_args),
                        policy_fingerprint: None,
                        extension_generation: None,
                        replay_safety: ReplaySafety::NotReplaySafe,
                    },
                },
                EntryKind::SuspensionRecord {
                    execution: mk_exec("op-e"),
                    request: SuspensionRequest::ConfirmationRequired {
                        header: loom_core::SuspensionHeader {
                            interaction_id: "ix-tamper-tool-name".to_string(),
                            tool_call_id: "c-e".to_string(),
                            operation_id: "op-e".to_string(),
                            attempt: 1,
                            argument_digest: Some(effective_digest),
                            ..loom_core::SuspensionHeader::default()
                        },
                        tool_name: "other_tool".to_string(),
                        reason: "confirm".to_string(),
                        suggestions: vec![],
                        scope_options: vec![],
                    },
                },
            ],
            DurabilityLevel::PowerLoss,
        )
        .unwrap();

    for (ix_id, resolutions) in [
        (
            "ix-tamper-susp-digest",
            vec![
                InteractionResolution::approved(),
                InteractionResolution::denied(Some("deny".to_string())),
            ],
        ),
        (
            "ix-tamper-intent-args",
            vec![
                InteractionResolution::approved(),
                InteractionResolution::denied(Some("deny".to_string())),
            ],
        ),
        (
            "ix-tamper-intent-digest",
            vec![
                InteractionResolution::answered("yes"),
                InteractionResolution::denied(None),
            ],
        ),
        (
            "ix-missing-intent-args",
            vec![InteractionResolution::answered("yes")],
        ),
        (
            "ix-tamper-tool-name",
            vec![InteractionResolution::approved()],
        ),
    ] {
        for res in resolutions {
            let err = session
                .prepare_suspension_resume(ix_id, res)
                .expect_err("tampered suspension or intent must fail closed");
            assert_eq!(err.kind, ErrorKind::Conflict, "case {ix_id}");
            assert_eq!(
                err.details
                    .as_ref()
                    .and_then(|d| d.get("code"))
                    .and_then(Value::as_str),
                Some("argument_digest_mismatch"),
                "case {ix_id}"
            );
        }
    }
}
