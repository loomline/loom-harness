use crate::common;
use crate::common::{
    RunBehavior, TestEnv, assert_no_pending_events, create_session, prompt_params, spawn_server,
};
use loom_core::{
    AgentEndReason, InteractionKind, InteractionResolution, PendingInteraction, PermissionDecision,
};
use loom_protocol::SessionEvent;
use loom_protocol::results::InteractionResolveStatus;
use loom_session::{EntryKind, SessionStore};
use serde_json::json;

async fn wait_for_pending(client: &mut common::TestClient) -> PendingInteraction {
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

fn assert_stored_resolution(
    env: &TestEnv,
    session_id: &str,
    interaction_id: &str,
    expected: &InteractionResolution,
) {
    let session = env.store().load(session_id).expect("load session");
    let resolved = session.entries.iter().find_map(|entry| match &entry.kind {
        EntryKind::InteractionResolved {
            interaction_id: id,
            resolution,
        } if id == interaction_id => Some(resolution.clone()),
        _ => None,
    });
    assert_eq!(resolved.as_ref(), Some(expected));
}

#[tokio::test]
async fn approval_approve_resolves_waiter_and_persists_idempotently() {
    let env = TestEnv::new(vec![RunBehavior::Approval {
        call_id: "call-1".to_string(),
        tool_name: "write".to_string(),
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    // An unrelated idle session registered first must not shadow the lookup:
    // interaction/resolve searches all registered sessions.
    let _idle = create_session(&mut client).await;
    let session_id = create_session(&mut client).await;
    let prompt = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "write it", "follow_up"),
        )
        .await;
    let turn_id = prompt["turn_id"].as_str().unwrap().to_string();
    assert!(env.hooks.approvals.lock().unwrap().is_empty());

    let interaction = wait_for_pending(&mut client).await;
    let interaction_id = interaction.id.clone();
    let InteractionKind::ToolApproval {
        call_id,
        tool_name,
        arguments,
        reason,
        ..
    } = &interaction.kind
    else {
        panic!("expected tool approval interaction");
    };
    assert_eq!(call_id, "call-1");
    assert_eq!(tool_name, "write");
    assert_eq!(arguments, &json!({"path": "x"}));
    assert!(reason.is_none());
    // Pending was persisted before the notification.
    let session = env.store().load(&session_id).unwrap();
    assert!(session.entries.iter().any(|entry| matches!(
        &entry.kind,
        EntryKind::PendingInteraction { interaction: pending } if pending.id == interaction_id
    )));
    let snap = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(snap["snapshot"]["status"], "running");
    assert_eq!(snap["snapshot"]["active_turn"]["turn_id"], turn_id);
    assert_eq!(
        snap["snapshot"]["pending_interactions"][0]["id"],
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
    assert_eq!(resolved["interaction_id"], interaction_id);
    assert_eq!(resolved["status"], "resolved");

    let events = client.until_agent_end().await;
    // The interaction resolution notification is queued before the decision is
    // delivered to the waiting turn, so it precedes the tool end event even
    // though the turn's earlier agent/tool events may race with the broker's
    // pending notification.
    let resolved_at = events
        .iter()
        .position(|params| {
            params.event
                == SessionEvent::InteractionResolved {
                    interaction_id: interaction_id.clone(),
                    resolution: InteractionResolution::approved(),
                }
        })
        .expect("interaction_resolved");
    let tool_end_at = events
        .iter()
        .position(|params| matches!(params.event, SessionEvent::ToolEnd { .. }))
        .expect("tool_end position");
    assert!(resolved_at < tool_end_at);
    let tool_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                is_error,
                result,
                error,
                ..
            } => Some((*is_error, result.clone(), error.clone())),
            _ => None,
        })
        .expect("tool_end");
    assert!(!tool_end.0);
    assert_eq!(
        tool_end.1.content,
        vec![loom_core::ContentBlock::text("tool-ok")]
    );
    assert!(tool_end.2.is_none());
    assert_eq!(
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );
    assert_eq!(
        env.hooks.approvals.lock().unwrap().as_slice(),
        &[PermissionDecision::allow()]
    );
    assert_stored_resolution(
        &env,
        &session_id,
        &interaction_id,
        &InteractionResolution::approved(),
    );
    let snap = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(snap["snapshot"]["status"], "idle");
    assert_eq!(snap["snapshot"]["pending_interactions"], json!([]));

    // Repeating the resolve returns already_resolved without new events.
    let repeat = client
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
    assert_eq!(repeat["status"], "already_resolved");
    assert_no_pending_events(&mut client, &session_id).await;

    // Unknown interaction id is reported as unknown, not a JSON-RPC error.
    let unknown = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": "nope",
                "invocation_id": "inv-nope",
                "operation_id": "op-nope",
                "attempt": 1,
                "argument_digest": "sha256:nope",
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(unknown["status"], "unknown");

    // A second interaction resolution path uses the same status wiring.
    assert_eq!(
        serde_json::from_value::<InteractionResolveStatus>(json!("resolved")).unwrap(),
        InteractionResolveStatus::Resolved
    );
}

#[tokio::test]
async fn approval_deny_maps_reason_and_unblocks_tool_as_error() {
    let env = TestEnv::new(vec![RunBehavior::Approval {
        call_id: "call-2".to_string(),
        tool_name: "edit".to_string(),
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "edit", "follow_up"),
        )
        .await;
    let interaction = wait_for_pending(&mut client).await;
    let resolved = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction.id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "denied", "reason": "not on my watch"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    let events = client.until_agent_end().await;
    assert!(events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::InteractionResolved { resolution: InteractionResolution::Denied { reason: Some(reason) }, .. }
            if reason == "not on my watch"
    )));
    let tool_end = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::ToolEnd {
                is_error,
                result,
                error,
                ..
            } => Some((*is_error, result.clone(), error.clone())),
            _ => None,
        })
        .expect("tool_end");
    assert!(tool_end.0);
    assert!(tool_end.1.is_error);
    assert_eq!(
        tool_end.2.map(|error| error.message),
        Some("tool-denied".to_string())
    );
    let assistant_text = events
        .iter()
        .find_map(|params| match &params.event {
            SessionEvent::MessageEnd { message, .. }
                if message.role == loom_core::Role::Assistant =>
            {
                Some(format!("{:?}", message.content))
            }
            _ => None,
        })
        .expect("assistant message");
    assert!(assistant_text.contains("denied"));
    assert_eq!(
        env.hooks.approvals.lock().unwrap().as_slice(),
        &[PermissionDecision::user_rejected("not on my watch")]
    );
    assert_stored_resolution(
        &env,
        &session_id,
        &interaction.id,
        &InteractionResolution::denied(Some("not on my watch".to_string())),
    );
    let snap = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(snap["snapshot"]["pending_interactions"], json!([]));
}

#[tokio::test]
async fn cancel_resolves_pending_approval_as_cancelled() {
    let env = TestEnv::new(vec![RunBehavior::Approval {
        call_id: "call-3".to_string(),
        tool_name: "bash".to_string(),
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "run", "follow_up"),
        )
        .await;
    let interaction = wait_for_pending(&mut client).await;

    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "cancelling");
    let events = client.until_agent_end().await;
    assert!(events.iter().any(|params| matches!(
        &params.event,
        SessionEvent::InteractionResolved { interaction_id, resolution: InteractionResolution::Denied { reason: Some(reason) } }
            if interaction_id == &interaction.id && reason == "cancelled"
    )));
    assert_eq!(
        env.hooks.approvals.lock().unwrap().as_slice(),
        &[PermissionDecision::deny("cancelled")]
    );
    assert_stored_resolution(
        &env,
        &session_id,
        &interaction.id,
        &InteractionResolution::denied(Some("cancelled".to_string())),
    );
    let snap = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(snap["snapshot"]["pending_interactions"], json!([]));
    assert_eq!(snap["snapshot"]["status"], "idle");
    assert_no_pending_events(&mut client, &session_id).await;
}

#[tokio::test]
async fn loading_session_resolves_stale_pending_interactions_without_events() {
    let env = TestEnv::new(vec![]);
    let store = env.store();
    let session = store.create().expect("create session");
    let stale_id = "stale-1".to_string();
    store
        .append(
            &session.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::tool_approval(
                    stale_id.clone(),
                    "call-x",
                    "write",
                    json!({"path": "old"}),
                    None,
                ),
            },
        )
        .unwrap();
    let second = store.create().expect("create session");
    let second_stale = "stale-2".to_string();
    store
        .append(
            &second.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::tool_approval(
                    second_stale.clone(),
                    "call-y",
                    "bash",
                    json!({}),
                    None,
                ),
            },
        )
        .unwrap();

    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;

    // session/load resolves stale ephemeral pending interactions inherited from
    // a prior process without emitting historical events.
    let loaded = client
        .call("session/load", json!({"session_id": session.id}))
        .await;
    assert_eq!(loaded["snapshot"]["pending_interactions"], json!([]));
    assert_eq!(loaded["snapshot"]["seq"], 0);
    assert_stored_resolution(
        &env,
        &session.id,
        &stale_id,
        &InteractionResolution::denied(Some("session resumed after interruption".to_string())),
    );
    let requests = env.requests.lock().unwrap().clone();
    assert_eq!(
        requests.last().unwrap().session_id.as_deref(),
        Some(session.id.as_str())
    );
    assert_eq!(requests.last().unwrap().model, None);
    // No historical events are emitted for the cleanup.
    assert_no_pending_events(&mut client, &session.id).await;

    // The stale interaction now resolves as already_resolved.
    let already = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session.id,
                "interaction_id": stale_id,
                "invocation_id": "inv-stale",
                "operation_id": "op-stale",
                "attempt": 1,
                "argument_digest": "sha256:stale",
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(already["status"], "already_resolved");

    // session/subscribe auto-loads an unknown session and cleans stale
    // ephemeral pending interactions the same way.
    let subscribed = client
        .call("session/subscribe", json!({"session_id": second.id}))
        .await;
    assert_eq!(subscribed["replayed"], false);
    assert_eq!(subscribed["snapshot"]["pending_interactions"], json!([]));
    assert_eq!(subscribed["snapshot"]["seq"], 0);
    assert_stored_resolution(
        &env,
        &second.id,
        &second_stale,
        &InteractionResolution::denied(Some("session resumed after interruption".to_string())),
    );
    assert_no_pending_events(&mut client, &second.id).await;
}

#[tokio::test]
async fn resolve_is_unknown_for_unregistered_sessions() {
    let env = TestEnv::new(vec![]);
    let store = env.store();
    let session = store.create().unwrap();
    // A pending entry not loaded into any runtime is invisible until loaded.
    store
        .append(
            &session.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::tool_approval(
                    "hidden-1",
                    "call-z",
                    "write",
                    json!({}),
                    None,
                ),
            },
        )
        .unwrap();
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let result = client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session.id,
                "interaction_id": "hidden-1",
                "invocation_id": "inv-hidden",
                "operation_id": "op-hidden",
                "attempt": 1,
                "argument_digest": "sha256:hidden",
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    assert_eq!(result["status"], "unknown");
}
