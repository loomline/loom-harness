//! Persistent suspension resume, abandonment, re-check, and app-server
//! integration tests for `RuntimeSession`.

mod session_support;

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_app_server::{ServerConfig, serve};
use loom_core::{
    AgentEndReason, CancellationToken, ContentBlock, ErrorKind, ExecutionRef, InteractionKind,
    InteractionResolution, Message, ModelEvent, PermissionMode, SuspensionRequest, Tool,
    ToolContext, ToolResult, canonical_arguments_digest,
};
use loom_protocol::jsonrpc::Request;
use loom_protocol::{SessionEvent, SessionEventParams, read_frame, write_frame};
use loom_runtime::{
    AppServerFactoryBuilder, PermissionRuleConfig, RuntimeConfig, RuntimeHooks, RuntimeSession,
};
use loom_session::{
    DurabilityLevel, EntryKind, SessionStore, pending_interactions, pending_suspensions,
};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};
use session_support::{TestEnv, bypass_config};
use tokio::io::{BufReader, DuplexStream, ReadHalf, WriteHalf, split};

type CallLog = Arc<Mutex<Vec<(u32, Option<loom_core::ToolResumeContext>)>>>;

struct MultiStepSuspendTool {
    calls: CallLog,
}

#[async_trait]
impl Tool for MultiStepSuspendTool {
    fn name(&self) -> &str {
        "multi_step"
    }

    fn description(&self) -> &str {
        "suspends twice with checkpoints before completing"
    }

    fn parameters(&self) -> Value {
        json!({"type": "object", "properties": {"target": {"type": "string"}}})
    }

    async fn execute(&self, args: Value, ctx: ToolContext) -> ToolResult {
        self.calls
            .lock()
            .unwrap()
            .push((ctx.attempt, ctx.resume.clone()));
        match ctx.resume.as_ref() {
            None => {
                ctx.request_user_input(
                    loom_core::UserInputPrompt::new("ix-step-1", "Pick mode")
                        .with_options(vec!["alpha".to_string(), "beta".to_string()])
                        .with_remaining_timeout_ms(30_000)
                        .with_checkpoint(json!({"step": 1, "target": args["target"]})),
                )
                .unwrap();
                ToolResult::text("suspended step 1")
            }
            Some(resume) if resume.suspension_id == "ix-step-1" => {
                assert_eq!(resume.attempt, 2);
                assert_eq!(resume.checkpoint, Some(json!({"step": 1, "target": "doc"})));
                let answer = match resume.latest_resolution() {
                    Some(InteractionResolution::Answered { answer }) => answer.clone(),
                    other => panic!("unexpected step 1 resolution: {other:?}"),
                };
                ctx.request_confirmation(
                    loom_core::ConfirmationPrompt::new(
                        "ix-step-2",
                        canonical_arguments_digest(&args),
                        format!("confirm {answer}"),
                    )
                    .with_scope_options(vec!["once".to_string()])
                    .with_remaining_timeout_ms(30_000)
                    .with_checkpoint(json!({"step": 2, "mode": answer})),
                )
                .unwrap();
                ToolResult::text("suspended step 2")
            }
            Some(resume) => {
                assert_eq!(resume.attempt, 3);
                assert_eq!(resume.resolutions.len(), 2);
                assert_eq!(resume.checkpoint, Some(json!({"step": 2, "mode": "alpha"})));
                ToolResult::text("finished: alpha")
            }
        }
    }
}

fn count_tool_results(messages: &[Message], tool_call_id: &str) -> Vec<(bool, String)> {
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
async fn multi_step_rust_tool_suspends_with_checkpoint_and_resumes_to_completion() {
    let env = TestEnv::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(MultiStepSuspendTool {
        calls: Arc::clone(&calls),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-m", "multi_step", json!({"target": "doc"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text(
            "all steps complete",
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
        RuntimeHooks::new().with_base_tools(vec![tool as Arc<dyn Tool>]),
    )
    .unwrap();

    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Suspended);

    // No synthetic error ToolResult may be written while suspended.
    let loaded = env.store.load(session.session_id()).unwrap();
    assert!(count_tool_results(&loaded.project().unwrap(), "call-m").is_empty());
    assert_eq!(pending_suspensions(&loaded).unwrap().len(), 1);
    assert_eq!(pending_interactions(&loaded).unwrap().len(), 1);

    // Resume step 1 -> tool suspends again at step 2 with new checkpoint.
    let step2_reason = session
        .resume_suspension(
            "ix-step-1",
            InteractionResolution::answered("alpha"),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(step2_reason, AgentEndReason::Suspended);
    let loaded_mid = env.store.load(session.session_id()).unwrap();
    assert!(count_tool_results(&loaded_mid.project().unwrap(), "call-m").is_empty());
    assert_eq!(pending_suspensions(&loaded_mid).unwrap().len(), 1);
    assert_eq!(
        pending_suspensions(&loaded_mid).unwrap()[0]
            .1
            .interaction_id(),
        "ix-step-2"
    );

    // Resume step 2 -> tool finishes and model loop continues cleanly.
    let final_reason = session
        .resume_suspension(
            "ix-step-2",
            InteractionResolution::approved(),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(final_reason, AgentEndReason::Completed);
    assert_eq!(provider.requests().len(), 2);

    let loaded_end = env.store.load(session.session_id()).unwrap();
    assert!(pending_suspensions(&loaded_end).unwrap().is_empty());
    assert_eq!(
        count_tool_results(&loaded_end.project().unwrap(), "call-m"),
        vec![(false, "finished: alpha".to_string())]
    );
    assert_eq!(calls.lock().unwrap().len(), 3);
}

#[tokio::test]
async fn unrelated_user_turn_abandons_pending_suspension_with_paired_error_result() {
    let env = TestEnv::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(MultiStepSuspendTool { calls });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-ab", "multi_step", json!({"target": "doc"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("moved on"))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        env.options(),
        RuntimeHooks::new().with_base_tools(vec![tool as Arc<dyn Tool>]),
    )
    .unwrap();

    assert_eq!(
        session
            .run_turn("first", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );
    assert!(
        count_tool_results(&session.project().unwrap(), "call-ab").is_empty(),
        "no synthetic error result before abandonment"
    );

    assert_eq!(
        session
            .run_turn("unrelated question", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Completed
    );
    let loaded = env.store.load(session.session_id()).unwrap();
    assert!(pending_suspensions(&loaded).unwrap().is_empty());
    let projected = loaded.project().unwrap();
    let results = count_tool_results(&projected, "call-ab");
    assert_eq!(results.len(), 1);
    assert!(results[0].0);
    assert!(results[0].1.contains("abandoned"));
    let abandoned_block = projected
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_call_id,
                synthetic,
                failure,
                ..
            } if tool_call_id == "call-ab" => Some((*synthetic, failure.clone())),
            _ => None,
        })
        .expect("abandoned tool result block");
    assert!(abandoned_block.0, "abandoned placeholder must be synthetic");
    let ab_failure = abandoned_block.1.expect("abandoned failure metadata");
    assert_eq!(ab_failure.kind, loom_core::ErrorKind::SuspensionExpired);
    assert_eq!(
        ab_failure.side_effect,
        loom_core::SideEffectState::NotStarted
    );
}

#[tokio::test]
async fn denied_suspension_closes_tool_call_without_running_body_and_continues_model() {
    let env = TestEnv::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(MultiStepSuspendTool {
        calls: Arc::clone(&calls),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-d", "multi_step", json!({"target": "doc"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text("understood"))],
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
            .run_turn("start", CancellationToken::new(), &mut |_| {})
            .await
            .unwrap(),
        AgentEndReason::Suspended
    );
    assert_eq!(calls.lock().unwrap().len(), 1);

    let reason = session
        .resume_suspension(
            "ix-step-1",
            InteractionResolution::denied(Some("no thanks".to_string())),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(calls.lock().unwrap().len(), 1, "tool body must not re-run");
    assert_eq!(provider.requests().len(), 2);

    let projected = session.project().unwrap();
    let results = count_tool_results(&projected, "call-d");
    assert_eq!(results.len(), 1);
    assert!(results[0].0);
    assert!(results[0].1.contains("no thanks"));
    let denied_block = projected
        .iter()
        .flat_map(|m| m.content.iter())
        .find_map(|b| match b {
            ContentBlock::ToolResult {
                tool_call_id,
                synthetic,
                failure,
                ..
            } if tool_call_id == "call-d" => Some((*synthetic, failure.clone())),
            _ => None,
        })
        .expect("denied tool result block");
    assert!(denied_block.0, "denied placeholder must be synthetic");
    let denied_failure = denied_block.1.expect("denied failure metadata");
    assert_eq!(denied_failure.origin, loom_core::FailureOrigin::User);
    assert_eq!(
        denied_failure.side_effect,
        loom_core::SideEffectState::NotStarted
    );
}

#[tokio::test]
async fn all_three_suspension_kinds_recheck_digest_policy_and_unbrokered_ask() {
    let env = TestEnv::new();
    let args = json!({"path": "secret.txt"});
    let good_digest = canonical_arguments_digest(&args);

    for (label, request_with_bad_digest, request_with_good_digest, resolution) in [
        (
            "confirmation",
            SuspensionRequest::ConfirmationRequired {
                header: loom_core::SuspensionHeader {
                    interaction_id: "ix-bad".to_string(),
                    tool_call_id: "c1".to_string(),
                    operation_id: "op1".to_string(),
                    attempt: 1,
                    argument_digest: Some("sha256:wrong".to_string()),
                    ..loom_core::SuspensionHeader::default()
                },
                tool_name: "sensitive".to_string(),
                reason: "confirm".to_string(),
                suggestions: vec![],
                scope_options: vec![],
            },
            SuspensionRequest::ConfirmationRequired {
                header: loom_core::SuspensionHeader {
                    interaction_id: "ix-good".to_string(),
                    tool_call_id: "c1".to_string(),
                    operation_id: "op1".to_string(),
                    attempt: 1,
                    argument_digest: Some(good_digest.clone()),
                    ..loom_core::SuspensionHeader::default()
                },
                tool_name: "sensitive".to_string(),
                reason: "confirm".to_string(),
                suggestions: vec![],
                scope_options: vec![],
            },
            InteractionResolution::approved(),
        ),
        (
            "credential",
            SuspensionRequest::CredentialRequired {
                header: loom_core::SuspensionHeader {
                    interaction_id: "ix-bad".to_string(),
                    tool_call_id: "c1".to_string(),
                    operation_id: "op1".to_string(),
                    attempt: 1,
                    argument_digest: Some("sha256:wrong".to_string()),
                    ..loom_core::SuspensionHeader::default()
                },
                audience: "https://api.example".to_string(),
                scopes: vec!["read".to_string()],
                reason: "auth".to_string(),
            },
            SuspensionRequest::CredentialRequired {
                header: loom_core::SuspensionHeader {
                    interaction_id: "ix-good".to_string(),
                    tool_call_id: "c1".to_string(),
                    operation_id: "op1".to_string(),
                    attempt: 1,
                    argument_digest: Some(good_digest.clone()),
                    ..loom_core::SuspensionHeader::default()
                },
                audience: "https://api.example".to_string(),
                scopes: vec!["read".to_string()],
                reason: "auth".to_string(),
            },
            InteractionResolution::answered("token"),
        ),
        (
            "user_input",
            SuspensionRequest::UserInput {
                header: loom_core::SuspensionHeader {
                    interaction_id: "ix-bad".to_string(),
                    tool_call_id: "c1".to_string(),
                    operation_id: "op1".to_string(),
                    attempt: 1,
                    argument_digest: Some("sha256:wrong".to_string()),
                    ..loom_core::SuspensionHeader::default()
                },
                prompt: "input?".to_string(),
                options: vec![],
            },
            SuspensionRequest::UserInput {
                header: loom_core::SuspensionHeader {
                    interaction_id: "ix-good".to_string(),
                    tool_call_id: "c1".to_string(),
                    operation_id: "op1".to_string(),
                    attempt: 1,
                    argument_digest: Some(good_digest.clone()),
                    ..loom_core::SuspensionHeader::default()
                },
                prompt: "input?".to_string(),
                options: vec![],
            },
            InteractionResolution::answered("yes"),
        ),
    ] {
        let mut default_cfg = RuntimeConfig::default();
        default_cfg.permissions.rules.push(PermissionRuleConfig {
            action: "deny".to_string(),
            tool: "sensitive".to_string(),
            reason: Some("denied by rule".to_string()),
            ..Default::default()
        });
        let resolved = env.resolved(&default_cfg, "gpt-4o-mini");
        let session = RuntimeSession::new(
            env.paths(),
            default_cfg,
            resolved,
            Some(Arc::new(ScriptedProvider::new(vec![]))),
            env.options(),
            RuntimeHooks::new().with_default_permission_mode(PermissionMode::DEFAULT),
        )
        .unwrap();
        let exec = ExecutionRef::new(session.session_id(), "runtime", "inv-1")
            .with_branch(Some(session.branch_id()))
            .for_operation("op1");
        session
            .commit_entries(
                vec![
                    EntryKind::Message {
                        message: Message::assistant(vec![ContentBlock::tool_call(
                            "c1",
                            "sensitive",
                            args.clone(),
                        )]),
                    },
                    EntryKind::SuspensionRecord {
                        execution: exec.clone(),
                        request: request_with_bad_digest,
                    },
                    EntryKind::SuspensionRecord {
                        execution: exec,
                        request: request_with_good_digest,
                    },
                ],
                DurabilityLevel::PowerLoss,
            )
            .unwrap();
        let sid = session.session_id().to_string();
        drop(session);

        // Digest mismatch fails closed with Conflict.
        let cfg_bypass = bypass_config("gpt-4o-mini");
        let bypass_sess = RuntimeSession::resume(
            env.paths(),
            cfg_bypass.clone(),
            env.resolved(&cfg_bypass, "gpt-4o-mini"),
            &sid,
            Some(Arc::new(ScriptedProvider::new(vec![]))),
            env.options(),
            RuntimeHooks::new(),
        )
        .unwrap();
        let digest_err = bypass_sess
            .prepare_suspension_resume("ix-bad", resolution.clone())
            .unwrap_err();
        assert_eq!(digest_err.kind, ErrorKind::Conflict, "{label} digest check");
        drop(bypass_sess);

        // Explicit Deny rule fails closed with Permission.
        let mut cfg_deny = RuntimeConfig::default();
        cfg_deny.permissions.rules.push(PermissionRuleConfig {
            action: "deny".to_string(),
            tool: "sensitive".to_string(),
            reason: Some("denied by rule".to_string()),
            ..Default::default()
        });
        let deny_sess = RuntimeSession::resume(
            env.paths(),
            cfg_deny.clone(),
            env.resolved(&cfg_deny, "gpt-4o-mini"),
            &sid,
            Some(Arc::new(ScriptedProvider::new(vec![]))),
            env.options(),
            RuntimeHooks::new().with_default_permission_mode(PermissionMode::DEFAULT),
        )
        .unwrap();
        let deny_err = deny_sess
            .prepare_suspension_resume("ix-good", resolution.clone())
            .unwrap_err();
        assert_eq!(deny_err.kind, ErrorKind::Permission, "{label} policy deny");
        drop(deny_sess);

        // Unbrokered Ask on CredentialRequired/UserInput fails closed with Permission.
        if label != "confirmation" {
            let ask_cfg = RuntimeConfig::default();
            let ask_sess = RuntimeSession::resume(
                env.paths(),
                ask_cfg.clone(),
                env.resolved(&ask_cfg, "gpt-4o-mini"),
                &sid,
                Some(Arc::new(ScriptedProvider::new(vec![]))),
                env.options(),
                RuntimeHooks::new().with_default_permission_mode(PermissionMode::DEFAULT),
            )
            .unwrap();
            let ask_err = ask_sess
                .prepare_suspension_resume("ix-good", resolution)
                .unwrap_err();
            assert_eq!(
                ask_err.kind,
                ErrorKind::Permission,
                "{label} unbrokered ask must fail closed"
            );
            drop(ask_sess);
        }
    }
}

struct TestClient {
    reader: BufReader<ReadHalf<DuplexStream>>,
    writer: WriteHalf<DuplexStream>,
    next_id: i64,
    events: std::collections::VecDeque<SessionEventParams>,
}

impl TestClient {
    fn new(stream: DuplexStream) -> Self {
        let (reader, writer) = split(stream);
        Self {
            reader: BufReader::new(reader),
            writer,
            next_id: 1,
            events: std::collections::VecDeque::new(),
        }
    }

    async fn call(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let request = Request::new(id, method).with_params(params);
        let line = serde_json::to_string(&request).unwrap();
        write_frame(&mut self.writer, &line).await.unwrap();
        loop {
            let frame = read_frame(&mut self.reader, 16 * 1024 * 1024)
                .await
                .unwrap()
                .unwrap();
            let value: Value = serde_json::from_slice(&frame).unwrap();
            if value.get("method").and_then(Value::as_str) == Some("session/event") {
                self.events
                    .push_back(serde_json::from_value(value["params"].clone()).unwrap());
                continue;
            }
            if value.get("id").and_then(Value::as_i64) == Some(id) {
                return value;
            }
        }
    }

    async fn next_event(&mut self) -> SessionEventParams {
        if let Some(event) = self.events.pop_front() {
            return event;
        }
        loop {
            let frame = read_frame(&mut self.reader, 16 * 1024 * 1024)
                .await
                .unwrap()
                .unwrap();
            let value: Value = serde_json::from_slice(&frame).unwrap();
            if value.get("method").and_then(Value::as_str) == Some("session/event") {
                return serde_json::from_value(value["params"].clone()).unwrap();
            }
        }
    }
}

#[tokio::test]
async fn app_server_surfaces_durable_suspension_and_resumes_via_interaction_resolve() {
    let env = TestEnv::new();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tool = Arc::new(MultiStepSuspendTool {
        calls: Arc::clone(&calls),
    });
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant(vec![
            ContentBlock::tool_call("call-srv", "multi_step", json!({"target": "doc"})),
        ]))],
        vec![ModelEvent::Message(Message::assistant_text(
            "server resumed done",
        ))],
    ]));
    let config = bypass_config("gpt-4o-mini");
    let options = env.options();
    let hooks = RuntimeHooks::new().with_base_tools(vec![tool as Arc<dyn Tool>]);
    let factory = AppServerFactoryBuilder::new(env.paths(), config)
        .with_options(options)
        .with_hooks(hooks)
        .with_provider(provider)
        .build_sync();

    let (client_stream, server_stream) = tokio::io::duplex(64 * 1024);
    let (server_read, server_write) = split(server_stream);
    let mut server_cfg = ServerConfig::new(env.blob.clone());
    server_cfg.store = Some(env.store.clone());
    let server_task = tokio::spawn(async move {
        serve(server_read, server_write, server_cfg, factory)
            .await
            .unwrap();
    });

    let mut client = TestClient::new(client_stream);
    let init = client
        .call(
            "initialize",
            json!({
                "client_info": {"name": "suspension-test", "version": "0.1.0"},
                "protocol_version": 1
            }),
        )
        .await;
    assert!(init.get("result").is_some(), "init failed: {init}");

    let created = client.call("session/create", json!({})).await;
    let session_id = created["result"]["session_id"]
        .as_str()
        .unwrap()
        .to_string();

    let prompt = client
        .call(
            "session/prompt",
            json!({
                "session_id": session_id,
                "content": [{"type": "text", "text": "go"}],
                "streaming_behavior": "follow_up"
            }),
        )
        .await;
    assert!(prompt.get("result").is_some(), "prompt failed: {prompt}");

    loop {
        let ev = client.next_event().await;
        if matches!(
            ev.event,
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Suspended
            }
        ) {
            break;
        }
    }

    let snap = client
        .call("session/read", json!({"session_id": session_id}))
        .await;
    let pending = snap["result"]["snapshot"]["pending_interactions"]
        .as_array()
        .unwrap();
    assert_eq!(pending.len(), 1);
    let ix1: loom_core::PendingInteraction = serde_json::from_value(pending[0].clone()).unwrap();
    assert_eq!(ix1.id, "ix-step-1");
    assert!(matches!(ix1.kind, InteractionKind::UserInput { .. }));
    assert!(ix1.invocation_id.is_some());
    assert!(ix1.operation_id.is_some());
    assert_eq!(ix1.attempt, Some(1));
    assert!(ix1.argument_digest.is_some());

    // Resolve step 1 -> tool suspends at step 2.
    let res1 = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": "ix-step-1",
                "invocation_id": ix1.invocation_id,
                "operation_id": ix1.operation_id,
                "attempt": ix1.attempt,
                "argument_digest": ix1.argument_digest,
                "resolution": {"type": "answered", "answer": "alpha"}
            }),
        )
        .await;
    assert_eq!(res1["result"]["status"], "resolved", "res1: {res1}");
    loop {
        let ev = client.next_event().await;
        if matches!(
            ev.event,
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Suspended
            }
        ) {
            break;
        }
    }

    // Resolve step 2 -> completes and continues model loop.
    let snap2 = client
        .call("session/read", json!({"session_id": session_id}))
        .await;
    let ix2: loom_core::PendingInteraction =
        serde_json::from_value(snap2["result"]["snapshot"]["pending_interactions"][0].clone())
            .unwrap();
    let res2 = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": "ix-step-2",
                "invocation_id": ix2.invocation_id,
                "operation_id": ix2.operation_id,
                "attempt": ix2.attempt,
                "argument_digest": ix2.argument_digest,
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(res2["result"]["status"], "resolved", "res2: {res2}");
    let mut saw_tool_end = false;
    loop {
        let ev = client.next_event().await;
        if matches!(
            ev.event,
            SessionEvent::ToolEnd {
                is_error: false,
                ..
            }
        ) {
            saw_tool_end = true;
        }
        if matches!(
            ev.event,
            SessionEvent::AgentEnd {
                reason: AgentEndReason::Completed
            }
        ) {
            break;
        }
    }
    assert!(saw_tool_end);

    let loaded = env.store.load(&session_id).unwrap();
    assert_eq!(
        count_tool_results(&loaded.project().unwrap(), "call-srv"),
        vec![(false, "finished: alpha".to_string())]
    );

    drop(client);
    let _ = server_task.await;
}

#[test]
fn prepare_suspension_resume_verifies_digest_when_tool_call_entry_missing() {
    let env = TestEnv::new();
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let session = RuntimeSession::new(
        env.paths().clone(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options(),
        RuntimeHooks::new(),
    )
    .expect("session");
    let exec = ExecutionRef::new(session.session_id(), "runtime", "inv-missing-call")
        .with_branch(Some(session.branch_id().to_string()))
        .for_operation("op-missing-call");
    let wrong_digest = canonical_arguments_digest(&json!({"target": "secret"}));
    session
        .commit_entries(
            vec![EntryKind::SuspensionRecord {
                execution: exec,
                request: SuspensionRequest::UserInput {
                    header: loom_core::SuspensionHeader {
                        interaction_id: "ix-missing-call".to_string(),
                        tool_call_id: "call-absent".to_string(),
                        operation_id: "op-missing-call".to_string(),
                        attempt: 1,
                        remaining_timeout_ms: Some(30_000),
                        argument_digest: Some(wrong_digest),
                        ..loom_core::SuspensionHeader::default()
                    },
                    prompt: "Proceed?".to_string(),
                    options: vec!["yes".to_string()],
                },
            }],
            DurabilityLevel::PowerLoss,
        )
        .expect("commit suspension");

    let err = session
        .prepare_suspension_resume("ix-missing-call", InteractionResolution::answered("yes"))
        .expect_err("missing tool call args must verify digest against empty object");
    assert_eq!(err.kind, ErrorKind::Conflict);
    assert_eq!(
        err.details
            .as_ref()
            .and_then(|d| d.get("code"))
            .and_then(Value::as_str),
        Some("argument_digest_mismatch")
    );
}
