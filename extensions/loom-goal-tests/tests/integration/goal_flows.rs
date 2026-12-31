use crate::goal_support;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::goal_support::{
    assistant_text_with_usage, call_tool, command, extension_inputs, goal, goal_status,
    message_text, provider, result_text, run_turn, run_wake, session_with, usage,
    verification_records, wait_goal, wait_status, wait_until, workspace,
};
use loom_core::{AgentEndReason, CancellationToken, LoomError};
use serde_json::{Value, json};

fn parse_tool_json(result: &loom_core::ToolResult) -> Value {
    assert!(
        !result.is_error,
        "tool returned error: {}",
        result_text(result)
    );
    serde_json::from_str(&result_text(result)).expect("tool returned JSON")
}

async fn create_goal(
    session: &loom_coding_agent::session::CodingSession,
    objective: &str,
) -> Value {
    let result = call_tool(session, "create_goal", json!({"objective": objective})).await;
    parse_tool_json(&result)
}

async fn complete_goal(session: &loom_coding_agent::session::CodingSession) {
    let result = call_tool(session, "update_goal", json!({"action": "complete"})).await;
    assert!(!result.is_error, "{}", result_text(&result));
    assert!(
        result_text(&result).starts_with("verification started: v-"),
        "{}",
        result_text(&result)
    );
}

async fn wait_goal_pending_saves(session: &loom_coding_agent::session::CodingSession, min: usize) {
    let deadline = tokio::time::Instant::now() + goal_support::TIMEOUT;
    let mut count = 0;
    loop {
        for update in session.take_extension_state_updates() {
            if update.extension == "loom-goal"
                && update.key == "goal"
                && update
                    .value
                    .get("pending_continuation")
                    .and_then(Value::as_bool)
                    == Some(true)
            {
                count += 1;
            }
        }
        if count >= min {
            return;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!("expected {min} goal pending-continuation saves, saw {count}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn automatic_continuation_suppresses_next_after_tool_less_extension_turn() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider.clone());
    let created = create_goal(&session, "write the report").await;
    let goal_id = created["id"].as_str().unwrap().to_string();

    provider.push_turn(assistant_text_with_usage("first pass", usage(10, 5)));
    assert_eq!(
        run_turn(&mut session, "start the work").await,
        AgentEndReason::Completed
    );
    assert_eq!(goal_support::goal_tokens(&session), 15);

    provider.push_verifier_text_with_usage(
        r#"{"passed":false,"next_action":"add examples"}"#,
        usage(4, 1),
    );
    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(
        admitted, 0,
        "verifier starts before any continuation admits"
    );
    let value = wait_goal(&session, |value| {
        value.get("next_action").and_then(Value::as_str) == Some("add examples")
    })
    .await;
    assert_eq!(value["status"], "active");
    assert_eq!(value["pending_continuation"], true);
    assert_eq!(value["suppress_continuation"], false);
    assert_eq!(goal_support::goal_tokens(&session), 20);

    wait_until(|| extension_inputs(&session).len() == 1).await;
    let inputs = extension_inputs(&session);
    assert_eq!(inputs[0].key, format!("goal:{goal_id}:cont:1"));
    assert_eq!(inputs[0].trigger, "goal_continue");
    let continuation = message_text(&inputs[0].message);
    assert!(continuation.contains("write the report"));
    assert!(continuation.contains("add examples"));
    let wake = session.take_extension_wake_inputs();
    assert_eq!(wake.len(), 1);
    assert!(wake[0].entry_backed);
    assert!(wake[0].input.is_empty());

    provider.push_turn(assistant_text_with_usage("second pass", usage(2, 1)));
    assert_eq!(run_wake(&mut session).await, AgentEndReason::Completed);
    provider.push_verifier_text_with_usage(
        r#"{"passed":false,"next_action":"verify again"}"#,
        usage(3, 1),
    );
    let admitted = session
        .dispatch_settled("extension:loom-goal", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
    let value = wait_goal(&session, |value| {
        value.get("next_action").and_then(Value::as_str) == Some("verify again")
    })
    .await;
    assert_eq!(value["status"], "active");
    assert_eq!(value["pending_continuation"], true);
    assert_eq!(
        value["suppress_continuation"], true,
        "a tool-less extension turn suppresses the next automatic continuation"
    );
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(extension_inputs(&session).len(), 1);
    assert!(session.take_extension_wake_inputs().is_empty());
    assert_eq!(goal_status(&session).as_deref(), Some("active"));
}

#[tokio::test]
async fn refused_continuation_retries_with_fresh_key_after_input_clears() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider.clone());
    let created = create_goal(&session, "ship it").await;
    let goal_id = created["id"].as_str().unwrap().to_string();

    let flag = Arc::new(AtomicBool::new(true));
    session.set_extension_user_input_pending_flag(flag.clone());
    let _ = session.take_extension_state_updates();
    provider.push_verifier_text(r#"{"passed":false,"next_action":"retry after input"}"#);
    complete_goal(&session).await;
    let value = wait_goal(&session, |value| {
        value.get("next_action").and_then(Value::as_str) == Some("retry after input")
    })
    .await;
    assert_eq!(value["pending_continuation"], true);
    wait_goal_pending_saves(&session, 2).await;
    assert!(extension_inputs(&session).is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());
    assert_eq!(goal_status(&session).as_deref(), Some("active"));

    flag.store(false, Ordering::SeqCst);
    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 1);
    let inputs = extension_inputs(&session);
    assert_eq!(
        inputs.len(),
        1,
        "refused key must not be persisted or reused"
    );
    assert_eq!(inputs[0].key, format!("goal:{goal_id}:cont:2"));
    assert_eq!(inputs[0].trigger, "goal_continue");
    assert!(message_text(&inputs[0].message).contains("retry after input"));
    let wake = session.take_extension_wake_inputs();
    assert_eq!(wake.len(), 1);
    assert!(wake[0].entry_backed && wake[0].reserved_slot);
}

#[tokio::test]
async fn empty_responses_block_after_default_threshold() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider.clone());
    create_goal(&session, "empty turns").await;
    provider.push_verifier_pending();

    session
        .dispatch_settled("extension:loom-goal", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    wait_until(|| provider.verifier_request_count() == 1).await;
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "active");
    assert_eq!(value["empty_responses"], 1);

    session
        .dispatch_settled("extension:loom-goal", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    let value = wait_status(&session, "blocked").await;
    assert_eq!(value["blocker_reason"], "consecutive empty responses");
    assert_eq!(value["empty_responses"], 2);
    assert_eq!(value["pending_continuation"], false);
    assert!(extension_inputs(&session).is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());
}

#[tokio::test]
async fn repeated_execution_failures_block_and_completion_resets_counter() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider.clone());
    create_goal(&session, "failure loop").await;
    provider.push_turn(assistant_text_with_usage("work", usage(1, 1)));
    assert_eq!(
        run_turn(&mut session, "work").await,
        AgentEndReason::Completed
    );
    provider.push_verifier_pending();

    let error = || Some(LoomError::provider("provider down"));
    session
        .dispatch_settled("extension:loom-goal", Some(AgentEndReason::Error), error())
        .await
        .unwrap();
    wait_until(|| provider.verifier_request_count() == 1).await;
    assert_eq!(goal(&session).unwrap()["failures"], 1);
    assert_eq!(goal_status(&session).as_deref(), Some("active"));

    session
        .dispatch_settled("extension:loom-goal", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(goal(&session).unwrap()["failures"], 0);

    for attempt in 1..=3 {
        session
            .dispatch_settled("extension:loom-goal", Some(AgentEndReason::Error), error())
            .await
            .unwrap();
        let value = goal(&session).unwrap();
        if attempt < 3 {
            assert_eq!(value["failures"], attempt);
            assert_eq!(value["status"], "active");
        }
    }
    let value = wait_status(&session, "blocked").await;
    assert_eq!(value["failures"], 3);
    assert_eq!(value["blocker_reason"], "repeated execution failures");
    assert_eq!(value["pending_continuation"], false);
    assert!(extension_inputs(&session).is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());
}

#[tokio::test]
async fn tool_error_on_completed_extension_turn_counts_as_failure() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider.clone());
    assert_eq!(
        command(&mut session, "set fix tests").await,
        "Goal set: fix tests"
    );
    assert_eq!(session.take_extension_wake_inputs().len(), 1);

    provider.push_tool_call("call-missing", "missing_tool", json!({}));
    provider.push_text("recovered with a reply");
    assert_eq!(run_wake(&mut session).await, AgentEndReason::Completed);
    provider.push_verifier_pending();
    session
        .dispatch_settled("extension:loom-goal", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    wait_until(|| provider.verifier_request_count() == 1).await;
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "active");
    assert_eq!(value["failures"], 1);
    assert_eq!(value["empty_responses"], 0);
    assert_eq!(value["suppress_continuation"], false);
}

#[tokio::test]
async fn blocked_report_counts_once_per_goal_turn_and_blocks_on_third_turn() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider.clone());
    create_goal(&session, "blocker audit").await;
    provider.push_verifier_pending();

    for turn in 1..=3 {
        provider.push_tool_call(
            &format!("call-update-{turn}"),
            "update_goal",
            json!({"action": "blocked", "reason": "waiting on CI"}),
        );
        provider.push_text("acknowledged");
        assert_eq!(
            run_turn(&mut session, "try work").await,
            AgentEndReason::Completed
        );
        session
            .dispatch_settled("user", Some(AgentEndReason::Completed), None)
            .await
            .unwrap();
        let value = goal(&session).unwrap();
        assert_eq!(
            value["blocker_turns"], turn,
            "settled must not double count"
        );
        if turn < 3 {
            assert_eq!(value["status"], "active", "turn {turn}");
        } else {
            assert_eq!(value["status"], "blocked");
            assert_eq!(value["blocker_reason"], "waiting on CI");
        }
    }
    assert_eq!(goal_status(&session).as_deref(), Some("blocked"));
    assert!(extension_inputs(&session).is_empty());
}

#[tokio::test]
async fn plan_mode_skips_verifier_and_resumes_on_next_settled() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider.clone());
    create_goal(&session, "plan carefully").await;
    session.set_plan_mode(true);
    provider.push_turn(assistant_text_with_usage("planning", usage(4, 1)));
    assert_eq!(
        run_turn(&mut session, "plan").await,
        AgentEndReason::Completed
    );

    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
    assert_eq!(provider.verifier_request_count(), 0);
    assert_eq!(goal_status(&session).as_deref(), Some("active"));
    assert!(extension_inputs(&session).is_empty());
    assert!(session.take_extension_wake_inputs().is_empty());

    session.set_plan_mode(false);
    provider.push_verifier_pending();
    session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    wait_until(|| provider.verifier_request_count() == 1).await;
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "active");
    assert_eq!(value["verification"]["status"], "started");
}

#[tokio::test]
async fn plan_mode_defers_pending_continuation_until_disabled() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider.clone());
    create_goal(&session, "pending under plan").await;
    provider.push_verifier_text(r#"{"passed":false,"next_action":"continue later"}"#);
    complete_goal(&session).await;
    wait_goal(&session, |value| {
        value.get("next_action").and_then(Value::as_str) == Some("continue later")
    })
    .await;
    wait_until(|| extension_inputs(&session).len() == 1).await;
    assert_eq!(session.take_extension_wake_inputs().len(), 1);

    session.set_plan_mode(true);
    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 0);
    assert_eq!(extension_inputs(&session).len(), 1);
    assert!(session.take_extension_wake_inputs().is_empty());
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "active");
    assert_eq!(value["pending_continuation"], true);

    session.set_plan_mode(false);
    let admitted = session
        .dispatch_settled("user", Some(AgentEndReason::Completed), None)
        .await
        .unwrap();
    assert_eq!(admitted, 1);
    let inputs = extension_inputs(&session);
    assert_eq!(inputs.len(), 2);
    assert!(inputs[1].key.ends_with(":cont:2"));
    assert_eq!(session.take_extension_wake_inputs().len(), 1);
    assert_eq!(goal_status(&session).as_deref(), Some("active"));
}

#[tokio::test]
async fn cancelled_active_turn_pauses_goal_and_explicit_resume_clears_gate() {
    let (_dir, ws) = workspace();
    let provider = provider();
    let mut session = session_with(&ws, provider.clone());
    let created = create_goal(&session, "cancel me").await;
    let goal_id = created["id"].as_str().unwrap().to_string();

    let (started, dropped) = provider.push_turn_pending_with_started();
    let cancel = CancellationToken::new();
    let trigger_cancel = {
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let _ = started.await;
            cancel.cancel();
        })
    };
    let reason = session.run_turn("work", cancel, &mut |_| {}).await.unwrap();
    trigger_cancel.abort();
    assert_eq!(reason, AgentEndReason::Cancelled);
    wait_until(|| dropped.load(Ordering::SeqCst)).await;

    let value = wait_status(&session, "paused").await;
    assert_eq!(value["pause_reason"], "cancelled");
    assert_eq!(value["pending_continuation"], false);
    assert!(session.take_extension_wake_inputs().is_empty());
    assert!(extension_inputs(&session).is_empty());

    // Cancellation also arms the extension runtime interrupt gate; the
    // explicit user resume command clears it and admits a fresh continuation.
    assert_eq!(command(&mut session, "resume").await, "Goal resumed.");
    let value = goal(&session).unwrap();
    assert_eq!(value["status"], "active");
    assert!(value.get("pause_reason").is_none_or(Value::is_null));
    let inputs = extension_inputs(&session);
    assert_eq!(inputs.len(), 1);
    assert_eq!(inputs[0].key, format!("goal:{goal_id}:cont:1"));
    assert_eq!(session.take_extension_wake_inputs().len(), 1);
    assert!(verification_records(&session).is_empty());
}

#[tokio::test]
async fn goal_request_context_emits_s3_priority_and_dedupe_metadata() {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;
    use std::sync::Mutex;

    use async_trait::async_trait;
    use loom_core::{
        ContextTrust, ModelParams, PromptSection, RequestContext, SystemPrompt, ToolContext,
    };
    use loom_ext::abi::{
        COMMAND_REGISTER, EVENT_SUBSCRIBE, HOOK_REGISTER, HostServiceRouter, MODEL_CALL,
        RuntimeAdapter, SESSION_READ, SESSION_WRITE, STATE_WRITE, ServiceCall, ServiceError,
        TOOL_REGISTER, TURN_REQUEST, UI_REQUEST,
    };
    use loom_script::{LuaRuntimeAdapter, discover_lua_specs_in_dirs};

    #[derive(Default)]
    struct GoalStateRouter {
        entries: Mutex<Vec<Value>>,
    }

    #[async_trait]
    impl HostServiceRouter for GoalStateRouter {
        async fn invoke(&self, call: ServiceCall) -> Result<Value, ServiceError> {
            match (call.service.as_str(), call.method.as_str()) {
                ("session_log", "set_state") => {
                    let key = call.params.get("key").and_then(Value::as_str).unwrap_or("");
                    let value = call.params.get("value").cloned().unwrap_or(Value::Null);
                    let mut entries = self.entries.lock().unwrap();
                    let rev = entries.len() + 1;
                    let id = format!("state-{rev}");
                    entries.push(json!({
                        "id": id,
                        "type": "state",
                        "key": key,
                        "revision": rev,
                        "value": value,
                    }));
                    Ok(json!(id))
                }
                ("session_log", "read_entries") => {
                    let entries = self.entries.lock().unwrap().clone();
                    Ok(json!({ "entries": entries }))
                }
                _ => Ok(json!({})),
            }
        }

        fn supports_service(&self, _service: &str) -> bool {
            true
        }

        fn service_names(&self) -> Vec<String> {
            vec![
                "jobs".into(),
                "session_log".into(),
                "session_control".into(),
                "ui".into(),
                "input_admission".into(),
            ]
        }
    }

    let extensions_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("extensions parent directory");
    let discovery = discover_lua_specs_in_dirs(
        &[],
        &[extensions_dir.join("loom-goal")],
        &[],
        &BTreeMap::new(),
    );
    assert!(
        discovery.load_errors.is_empty(),
        "discovery errors: {:?}",
        discovery.load_errors
    );
    let goal_spec = discovery
        .specs
        .into_iter()
        .find(|spec| spec.manifest.name == "loom-goal")
        .expect("bundled loom-goal spec");

    let caps: BTreeSet<String> = [
        EVENT_SUBSCRIBE,
        HOOK_REGISTER,
        loom_ext::abi::CONTEXT_READ,
        loom_ext::abi::PROMPT_MODIFY,
        TOOL_REGISTER,
        COMMAND_REGISTER,
        SESSION_WRITE,
        SESSION_READ,
        TURN_REQUEST,
        MODEL_CALL,
        STATE_WRITE,
        UI_REQUEST,
    ]
    .into_iter()
    .map(String::from)
    .collect();

    let adapter = LuaRuntimeAdapter::new();
    let router: Arc<dyn HostServiceRouter> = Arc::new(GoalStateRouter::default());
    let generation = adapter
        .load_generation(loom_ext::abi::LoadGenerationRequest::new(
            1,
            vec![goal_spec],
            caps,
            router,
        ))
        .await
        .unwrap();
    assert!(
        generation.load_errors().is_empty(),
        "load errors: {:?}",
        generation.load_errors()
    );

    let create_tool = generation
        .contributions()
        .tools()
        .find(|tool| tool.tool.name() == "create_goal")
        .expect("create_goal tool")
        .tool
        .clone();
    let create_res = create_tool
        .execute(
            json!({"objective": "Verify S3 recitation metadata"}),
            ToolContext {
                call_id: "call-create-goal".to_string(),
                tool_name: "create_goal".to_string(),
                cancel: CancellationToken::new(),
                updates: None,
                nested_depth: 0,
                ..Default::default()
            },
        )
        .await;
    assert!(!create_res.is_error, "{}", result_text(&create_res));

    let hook = generation
        .contributions()
        .hooks()
        .next()
        .expect("loom-goal hook")
        .hook
        .clone();
    let prompt = SystemPrompt {
        sections: vec![PromptSection::new("base", "Base", "system")],
    };
    let params = ModelParams::default();
    let req_ctx = RequestContext {
        messages: &[],
        system_prompt: &prompt,
        tools: &[],
        params: &params,
    };
    let items = hook
        .request_context(&loom_core::ReadonlyContext::default(), &req_ctx)
        .await
        .unwrap();
    assert_eq!(items.len(), 2);

    assert_eq!(items[0].provenance.source, "extension:loom-goal");
    assert_eq!(items[0].provenance.trust, ContextTrust::Untrusted);
    assert_eq!(items[0].provenance.kind, "goal_objective");
    assert_eq!(items[0].priority, 100);
    assert_eq!(items[0].dedupe_key.as_deref(), Some("loom-goal:objective"));

    assert_eq!(items[1].provenance.source, "extension:loom-goal");
    assert_eq!(items[1].provenance.trust, ContextTrust::Untrusted);
    assert_eq!(items[1].provenance.kind, "goal_reminder");
    assert_eq!(items[1].priority, 95);
    assert_eq!(items[1].dedupe_key.as_deref(), Some("loom-goal:reminder"));

    generation
        .shutdown(Duration::from_millis(200))
        .await
        .unwrap();
}
