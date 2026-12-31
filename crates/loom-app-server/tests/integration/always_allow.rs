use std::sync::{Arc, Mutex};

use crate::common::{
    RunBehavior, TestClient, TestEnv, create_session, prompt_params, spawn_server,
};
use loom_app_server::{ApprovalRecorder, RememberedApproval};
use loom_core::{
    AgentEndReason, ErrorKind, InteractionKind, InteractionResolution, LoomError,
    PendingInteraction, PermissionDecision, PermissionRequest,
};
use loom_protocol::SessionEvent;
use loom_session::{EntryKind, SessionStore};
use serde_json::json;

struct ExactApproval {
    tool_name: String,
    arguments: serde_json::Value,
}

impl RememberedApproval for ExactApproval {
    fn matches(&self, request: &PermissionRequest) -> bool {
        request.tool_name == self.tool_name && request.arguments == self.arguments
    }
}

struct TestRecorder {
    calls: Mutex<Vec<PendingInteraction>>,
    scopes: Mutex<Vec<loom_core::GrantScope>>,
    fail: Mutex<Option<LoomError>>,
}

impl TestRecorder {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            calls: Mutex::new(Vec::new()),
            scopes: Mutex::new(Vec::new()),
            fail: Mutex::new(None),
        })
    }

    fn calls(&self) -> Vec<PendingInteraction> {
        self.calls.lock().unwrap().clone()
    }

    fn scopes(&self) -> Vec<loom_core::GrantScope> {
        self.scopes.lock().unwrap().clone()
    }

    fn fail_next(&self, error: LoomError) {
        *self.fail.lock().unwrap() = Some(error);
    }
}

impl ApprovalRecorder for TestRecorder {
    fn remember_tool_approval(
        &self,
        interaction: &PendingInteraction,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        self.calls.lock().unwrap().push(interaction.clone());
        if let Some(error) = self.fail.lock().unwrap().take() {
            return Err(error);
        }
        let InteractionKind::ToolApproval {
            tool_name,
            arguments,
            ..
        } = &interaction.kind
        else {
            return Err(LoomError::new(
                ErrorKind::InvalidRequest,
                "only tool approvals can be remembered",
            ));
        };
        Ok(Arc::new(ExactApproval {
            tool_name: tool_name.clone(),
            arguments: arguments.clone(),
        }))
    }

    fn remember_tool_approval_with_scope(
        &self,
        interaction: &PendingInteraction,
        scope: &loom_core::GrantScope,
    ) -> Result<Arc<dyn RememberedApproval>, LoomError> {
        self.scopes.lock().unwrap().push(scope.clone());
        self.remember_tool_approval(interaction)
    }
}

async fn wait_for_pending(client: &mut TestClient) -> PendingInteraction {
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. }))
        .await;
    events
        .into_iter()
        .rev()
        .find_map(|params| match params.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction),
            _ => None,
        })
        .expect("interaction_pending")
}

fn stored_resolution(
    env: &TestEnv,
    session_id: &str,
    interaction_id: &str,
) -> Option<InteractionResolution> {
    let session = env.store().load(session_id).expect("load session");
    session.entries.iter().find_map(|entry| match &entry.kind {
        EntryKind::InteractionResolved {
            interaction_id: id,
            resolution,
        } if id == interaction_id => Some(resolution.clone()),
        _ => None,
    })
}

fn pending_count(env: &TestEnv, session_id: &str) -> usize {
    let session = env.store().load(session_id).expect("load session");
    session
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::PendingInteraction { .. }))
        .count()
}

fn approval_behavior(call_id: &str) -> RunBehavior {
    RunBehavior::Approval {
        call_id: call_id.to_string(),
        tool_name: "write".to_string(),
    }
}

#[tokio::test]
async fn approved_always_records_matcher_and_auto_allows_subsequent_request() {
    let recorder = TestRecorder::new();
    let env = TestEnv::new(vec![
        approval_behavior("call-1"),
        approval_behavior("call-2"),
    ]);
    env.set_approval_recorder(Some(recorder.clone()));
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "write it", "follow_up"),
        )
        .await;
    let interaction = wait_for_pending(&mut client).await;
    let interaction_id = interaction.id.clone();
    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved_always"}
            }),
        )
        .await;
    assert_eq!(resolved["interaction_id"], interaction_id);
    assert_eq!(resolved["status"], "resolved");

    let events = client.until_agent_end().await;
    assert!(events.iter().any(|params| {
        params.event
            == SessionEvent::InteractionResolved {
                interaction_id: interaction_id.clone(),
                resolution: InteractionResolution::ApprovedAlways,
            }
    }));
    let tool_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                is_error, result, ..
            } => Some((*is_error, result.clone())),
            _ => None,
        })
        .expect("tool_end");
    assert!(!tool_end.0);
    assert_eq!(
        tool_end.1.content,
        vec![loom_core::ContentBlock::text("tool-ok")]
    );
    assert_eq!(
        env.hooks.approvals.lock().unwrap().as_slice(),
        &[PermissionDecision::allow()]
    );
    assert_eq!(
        stored_resolution(&env, &session_id, &interaction_id),
        Some(InteractionResolution::ApprovedAlways)
    );
    let calls = recorder.calls();
    assert_eq!(calls.len(), 1);
    let InteractionKind::ToolApproval {
        call_id,
        tool_name,
        arguments,
        ..
    } = &calls[0].kind
    else {
        panic!("expected tool approval interaction");
    };
    assert_eq!(call_id, "call-1");
    assert_eq!(tool_name, "write");
    assert_eq!(arguments, &json!({"path": "x"}));
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["pending_interactions"], json!([]));
    assert_eq!(pending_count(&env, &session_id), 1);

    // A later matching request is allowed without a new pending interaction.
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "write again", "follow_up"),
        )
        .await;
    let events = client.until_agent_end().await;
    assert!(
        !events
            .iter()
            .any(|params| matches!(params.event, SessionEvent::InteractionPending { .. })),
        "remembered approval must not prompt again: {events:?}"
    );
    let tool_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                is_error, result, ..
            } => Some((*is_error, result.clone())),
            _ => None,
        })
        .expect("tool_end");
    assert!(!tool_end.0);
    assert_eq!(
        tool_end.1.content,
        vec![loom_core::ContentBlock::text("tool-ok")]
    );
    assert_eq!(
        env.hooks.approvals.lock().unwrap().as_slice(),
        &[PermissionDecision::allow(), PermissionDecision::allow()]
    );
    assert_eq!(recorder.calls().len(), 1);
    assert_eq!(pending_count(&env, &session_id), 1);
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(loaded["snapshot"]["pending_interactions"], json!([]));
}

#[tokio::test]
async fn approved_always_recorder_failure_leaves_pending_until_approved() {
    let recorder = TestRecorder::new();
    let env = TestEnv::new(vec![approval_behavior("call-1")]);
    env.set_approval_recorder(Some(recorder.clone()));
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "write it", "follow_up"),
        )
        .await;
    let interaction = wait_for_pending(&mut client).await;
    let interaction_id = interaction.id.clone();
    recorder.fail_next(LoomError::new(ErrorKind::Internal, "disk full"));

    let error = client
        .call_err(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved_always"}
            }),
        )
        .await;
    assert_eq!(error["data"]["kind"], "internal");
    assert_eq!(error["message"], "disk full");
    assert_eq!(recorder.calls().len(), 1);
    assert_eq!(stored_resolution(&env, &session_id, &interaction_id), None);
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        loaded["snapshot"]["pending_interactions"][0]["id"],
        interaction_id
    );
    assert!(env.hooks.approvals.lock().unwrap().is_empty());

    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    let events = client.until_agent_end().await;
    assert!(events.iter().any(|params| {
        params.event
            == SessionEvent::InteractionResolved {
                interaction_id: interaction_id.clone(),
                resolution: InteractionResolution::approved(),
            }
    }));
    assert_eq!(
        env.hooks.approvals.lock().unwrap().as_slice(),
        &[PermissionDecision::allow()]
    );
    assert_eq!(
        stored_resolution(&env, &session_id, &interaction_id),
        Some(InteractionResolution::approved())
    );
    assert_eq!(recorder.calls().len(), 1);
}

#[tokio::test]
async fn approved_always_without_recorder_fails_closed_and_keeps_pending() {
    let env = TestEnv::new(vec![approval_behavior("call-1")]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "write it", "follow_up"),
        )
        .await;
    let interaction = wait_for_pending(&mut client).await;
    let interaction_id = interaction.id.clone();

    let error = client
        .call_err(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved_always"}
            }),
        )
        .await;
    assert_eq!(error["code"], -32602);
    assert_eq!(error["data"]["kind"], "invalid_request");
    assert_eq!(stored_resolution(&env, &session_id, &interaction_id), None);
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        loaded["snapshot"]["pending_interactions"][0]["id"],
        interaction_id
    );
    assert!(env.hooks.approvals.lock().unwrap().is_empty());

    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    client.until_agent_end().await;
    assert_eq!(
        env.hooks.approvals.lock().unwrap().as_slice(),
        &[PermissionDecision::allow()]
    );
}

#[tokio::test]
async fn approved_always_is_rejected_for_user_input() {
    let recorder = TestRecorder::new();
    let env = TestEnv::new(vec![RunBehavior::UserInput]);
    env.set_approval_recorder(Some(recorder.clone()));
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "ask", "follow_up"),
        )
        .await;
    let interaction = wait_for_pending(&mut client).await;
    let interaction_id = interaction.id.clone();
    assert!(matches!(
        interaction.kind,
        InteractionKind::UserInput { .. }
    ));

    let error = client
        .call_err(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved_always"}
            }),
        )
        .await;
    assert_eq!(error["code"], -32602);
    assert_eq!(error["data"]["kind"], "invalid_request");
    assert!(recorder.calls().is_empty());
    assert_eq!(stored_resolution(&env, &session_id, &interaction_id), None);
    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        loaded["snapshot"]["pending_interactions"][0]["id"],
        interaction_id
    );

    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction_id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "answered", "answer": "a.rs"}
            }),
        )
        .await;
    assert_eq!(resolved["interaction_id"], interaction_id);
    assert_eq!(resolved["status"], "resolved");
    let events = client.until_agent_end().await;
    assert!(events.iter().any(|params| {
        params.event
            == SessionEvent::InteractionResolved {
                interaction_id: interaction_id.clone(),
                resolution: InteractionResolution::answered("a.rs"),
            }
    }));
    assert_eq!(
        env.hooks.user_input_results.lock().unwrap().as_slice(),
        &[Ok("a.rs".to_string())]
    );
    assert_eq!(
        stored_resolution(&env, &session_id, &interaction_id),
        Some(InteractionResolution::answered("a.rs"))
    );
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );
}

#[tokio::test]
async fn approved_grant_scope_variants_honor_once_session_and_deny() {
    let recorder = TestRecorder::new();
    let env = TestEnv::new(vec![
        approval_behavior("call-once"),
        approval_behavior("call-session"),
        RunBehavior::Approval {
            call_id: "call-deny".to_string(),
            tool_name: "shell".to_string(),
        },
    ]);
    env.set_approval_recorder(Some(recorder.clone()));
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    // GrantScope::Once approves without calling the recorder.
    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "one", "follow_up"),
        )
        .await;
    let p1 = wait_for_pending(&mut client).await;
    let _ = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": p1.id,
                "invocation_id": p1.invocation_id,
                "operation_id": p1.operation_id,
                "attempt": p1.attempt,
                "argument_digest": p1.argument_digest,
                "resolution": {"type": "approved", "grant_scope": {"type": "once"}}
            }),
        )
        .await;
    let _ = client.until_agent_end().await;
    assert!(recorder.calls().is_empty());
    assert_eq!(
        stored_resolution(&env, &session_id, &p1.id),
        Some(InteractionResolution::approved_with_scope(
            loom_core::GrantScope::Once
        ))
    );

    // GrantScope::Session invokes remember_tool_approval_with_scope with Session.
    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "two", "follow_up"),
        )
        .await;
    let p2 = wait_for_pending(&mut client).await;
    let session_scope = loom_core::GrantScope::Session {
        key: "shell:echo".to_string(),
    };
    let _ = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": p2.id,
                "invocation_id": p2.invocation_id,
                "operation_id": p2.operation_id,
                "attempt": p2.attempt,
                "argument_digest": p2.argument_digest,
                "resolution": InteractionResolution::approved_with_scope(session_scope.clone())
            }),
        )
        .await;
    let _ = client.until_agent_end().await;
    assert_eq!(recorder.scopes(), vec![session_scope.clone()]);
    assert_eq!(
        stored_resolution(&env, &session_id, &p2.id),
        Some(InteractionResolution::approved_with_scope(session_scope))
    );

    // GrantScope::Deny resolves as Denied without calling the recorder.
    let _ = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "three", "follow_up"),
        )
        .await;
    let p3 = wait_for_pending(&mut client).await;
    let _ = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": p3.id,
                "invocation_id": p3.invocation_id,
                "operation_id": p3.operation_id,
                "attempt": p3.attempt,
                "argument_digest": p3.argument_digest,
                "resolution": {
                    "type": "approved",
                    "grant_scope": {"type": "deny", "rule": "blocked by user"}
                }
            }),
        )
        .await;
    let _ = client.until_agent_end().await;
    assert_eq!(recorder.calls().len(), 1);
    assert_eq!(
        stored_resolution(&env, &session_id, &p3.id),
        Some(InteractionResolution::denied(Some(
            "blocked by user".to_string()
        )))
    );
}
