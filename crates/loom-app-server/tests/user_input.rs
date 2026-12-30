mod common;

use common::{
    RunBehavior, TestClient, TestEnv, assert_no_pending_events, create_session, prompt_params,
    spawn_server,
};
use loom_core::{AgentEndReason, InteractionKind, InteractionResolution, PendingInteraction};
use loom_protocol::SessionEvent;
use loom_protocol::results::InteractionResolveStatus;
use loom_session::{EntryKind, SessionStore};
use serde_json::json;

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

fn input_results(env: &TestEnv) -> Vec<Result<String, String>> {
    env.hooks.user_input_results.lock().unwrap().clone()
}

#[tokio::test]
async fn user_input_answer_resolves_waiter_and_persists_idempotently() {
    let env = TestEnv::new(vec![RunBehavior::UserInput]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let prompt = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "ask the user", "follow_up"),
        )
        .await;
    let turn_id = prompt["turn_id"].as_str().unwrap().to_string();
    assert!(input_results(&env).is_empty());

    let interaction = wait_for_pending(&mut client).await;
    let interaction_id = interaction.id.clone();
    let InteractionKind::UserInput {
        prompt, options, ..
    } = &interaction.kind
    else {
        panic!("expected user input interaction");
    };
    assert_eq!(prompt, "which file?");
    assert!(options.is_empty());
    let wire = serde_json::to_value(&interaction).unwrap();
    assert_eq!(wire["kind"]["type"], "user_input");
    assert!(wire["kind"].get("options").is_none());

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
    assert_eq!(
        snap["snapshot"]["pending_interactions"][0]["kind"]["type"],
        "user_input"
    );
    assert!(input_results(&env).is_empty());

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
        events.last().unwrap().event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    );
    assert_eq!(input_results(&env), vec![Ok("a.rs".to_string())]);
    assert_stored_resolution(
        &env,
        &session_id,
        &interaction_id,
        &InteractionResolution::answered("a.rs"),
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
                "resolution": {"type": "answered", "answer": "b.rs"}
            }),
        )
        .await;
    assert_eq!(repeat["status"], "already_resolved");
    assert_no_pending_events(&mut client, &session_id).await;
    assert_eq!(
        serde_json::from_value::<InteractionResolveStatus>(json!("resolved")).unwrap(),
        InteractionResolveStatus::Resolved
    );
}

#[tokio::test]
async fn user_input_denied_reason_reaches_backend_as_error() {
    let env = TestEnv::new(vec![RunBehavior::UserInput]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "ask the user", "follow_up"),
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
                "resolution": {"type": "denied", "reason": "not telling"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    let events = client.until_agent_end().await;
    assert!(events.iter().any(|params| {
        params.event
            == SessionEvent::InteractionResolved {
                interaction_id: interaction.id.clone(),
                resolution: InteractionResolution::denied(Some("not telling".to_string())),
            }
    }));
    assert_eq!(input_results(&env), vec![Err("not telling".to_string())]);
    assert_stored_resolution(
        &env,
        &session_id,
        &interaction.id,
        &InteractionResolution::denied(Some("not telling".to_string())),
    );
    let snap = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(snap["snapshot"]["pending_interactions"], json!([]));
}

#[tokio::test]
async fn cancel_resolves_pending_user_input_as_cancelled() {
    let env = TestEnv::new(vec![RunBehavior::UserInput]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "ask the user", "follow_up"),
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
    assert_eq!(input_results(&env), vec![Err("cancelled".to_string())]);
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
async fn loading_session_resolves_stale_pending_user_input_without_events() {
    let env = TestEnv::new(vec![]);
    let store = env.store();
    let session = store.create().expect("create session");
    let stale_id = "stale-input-1".to_string();
    store
        .append(
            &session.id,
            EntryKind::PendingInteraction {
                interaction: PendingInteraction::user_input(stale_id.clone(), "which file?"),
            },
        )
        .unwrap();

    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;

    let loaded = client
        .call("session/load", json!({"session_id": session.id}))
        .await;
    assert_eq!(loaded["snapshot"]["pending_interactions"], json!([]));
    assert_eq!(loaded["snapshot"]["seq"], 0);
    assert_no_pending_events(&mut client, &session.id).await;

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
                "resolution": {"type": "answered", "answer": "a.rs"}
            }),
        )
        .await;
    assert_eq!(already["status"], "already_resolved");
}

#[tokio::test]
async fn structured_user_input_options_survive_pending_event_and_snapshot() {
    let env = TestEnv::new(vec![RunBehavior::UserInputOptions {
        prompt: "which file?".to_string(),
        options: vec!["a.rs".to_string(), "b.rs".to_string()],
    }]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "ask the user", "follow_up"),
        )
        .await;

    let interaction = wait_for_pending(&mut client).await;
    let InteractionKind::UserInput {
        prompt, options, ..
    } = &interaction.kind
    else {
        panic!("expected user input interaction");
    };
    assert_eq!(prompt, "which file?");
    assert_eq!(options, &vec!["a.rs".to_string(), "b.rs".to_string()]);

    let loaded = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(
        loaded["snapshot"]["pending_interactions"][0]["kind"],
        json!({
            "type": "user_input",
            "prompt": "which file?",
            "options": ["a.rs", "b.rs"]
        })
    );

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
                "resolution": {"type": "answered", "answer": "a.rs"}
            }),
        )
        .await;
    assert_eq!(resolved["status"], "resolved");
    client.until_agent_end().await;
    assert_eq!(input_results(&env), vec![Ok("a.rs".to_string())]);
}
