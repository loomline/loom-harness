use std::time::Duration;

use crate::common::{
    RunBehavior, TestClient, TestEnv, create_session, prompt_params, spawn_server,
};
use loom_protocol::SessionEvent;
use loom_protocol::results::{CommandInfo, CommandKind, CommandOutputAction, ExtensionInfo};
use serde_json::json;

async fn wait_for_message_delta(client: &mut TestClient) {
    client
        .events_until(|params| matches!(params.event, SessionEvent::MessageDelta { .. }))
        .await;
}

#[tokio::test]
async fn readonly_lists_respond_while_turn_awaits_approval() {
    let env = TestEnv::new(vec![RunBehavior::Approval {
        call_id: "call-1".to_string(),
        tool_name: "write".to_string(),
    }]);
    env.set_commands(vec![CommandInfo {
        name: "review".into(),
        description: "Review the working tree".into(),
        kind: CommandKind::Template,
        source: None,
        argument_hint: None,
        output_action: CommandOutputAction::SubmitToModel,
        action: None,
        hidden: false,
        overrides_local: false,
        aliases: Vec::new(),
        has_completions: false,
        keybinding_hint: None,
    }]);
    env.set_extensions(
        7,
        vec![ExtensionInfo {
            name: "review-ext".into(),
            version: "0.2.0".into(),
            source: None,
            api_version: None,
            capabilities: vec![],
            errors: vec![],
        }],
    );
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "write it", "follow_up"),
        )
        .await;
    let events = client
        .events_until(|params| matches!(params.event, SessionEvent::InteractionPending { .. }))
        .await;
    let interaction = events
        .into_iter()
        .rev()
        .find_map(|params| match params.event {
            SessionEvent::InteractionPending { interaction } => Some(interaction),
            _ => None,
        })
        .expect("interaction_pending");

    let commands = tokio::time::timeout(
        Duration::from_secs(1),
        client.call("command/list", json!({"session_id": session_id})),
    )
    .await
    .expect("command/list must not block on an active turn");
    assert_eq!(commands["commands"][0]["name"], "review");

    let extensions = tokio::time::timeout(
        Duration::from_secs(1),
        client.call("extension/list", json!({"session_id": session_id})),
    )
    .await
    .expect("extension/list must not block on an active turn");
    assert_eq!(extensions["generation"], 7);
    assert_eq!(extensions["extensions"][0]["name"], "review-ext");

    let scoped_models = tokio::time::timeout(
        Duration::from_secs(1),
        client.call("model/list", json!({"session_id": session_id})),
    )
    .await
    .expect("scoped model/list must not block on an active turn");
    assert_eq!(scoped_models["models"], json!([]));
    let global_models =
        tokio::time::timeout(Duration::from_secs(1), client.call("model/list", json!({})))
            .await
            .expect("model/list must not block on an active turn");
    assert_eq!(global_models["models"], json!([]));

    client
        .call(
            "interaction/resolve",
            json!({
                "session_id": session_id,
                "interaction_id": interaction.id,
                "invocation_id": interaction.invocation_id,
                "operation_id": interaction.operation_id,
                "attempt": interaction.attempt,
                "argument_digest": interaction.argument_digest,
                "resolution": {"type": "approved"}
            }),
        )
        .await;
    client.until_agent_end().await;
}

#[tokio::test]
async fn session_delete_stops_active_turn_events_and_queued_follow_up() {
    let env = TestEnv::new(vec![RunBehavior::WaitCancel]);
    let (mut client, _handle) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    client
        .call(
            "session/prompt",
            prompt_params(&session_id, "first", "follow_up"),
        )
        .await;
    wait_for_message_delta(&mut client).await;
    assert_eq!(env.inputs().len(), 1);

    let queued = client
        .call(
            "session/prompt",
            prompt_params(&session_id, "follow up", "follow_up"),
        )
        .await;
    assert_eq!(queued["queued"], true);

    let deleted = client
        .call("session/delete", json!({"session_id": session_id}))
        .await;
    assert_eq!(deleted["deleted"], true);

    // The cancelled turn's completion must not emit events or promote the
    // queued follow-up into another backend turn.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        env.inputs().len(),
        1,
        "queued follow-up must not start after session/delete"
    );
    let stray = tokio::time::timeout(Duration::from_millis(200), client.read_raw_opt()).await;
    match stray {
        Err(_) => {}
        Ok(Some(message)) => panic!("late frame after session/delete: {message}"),
        Ok(None) => panic!("connection closed unexpectedly"),
    }
}
