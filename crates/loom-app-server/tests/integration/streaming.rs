use crate::common::{
    RunBehavior, TestEnv, assistant_with_usage, create_session, prompt_params, spawn_server_with,
};
use loom_core::{AgentEndReason, AgentEvent, Message, MessageDelta, Role};
use loom_protocol::MessageDelta as ProtocolDelta;
use loom_protocol::SessionEvent;
use serde_json::json;

const DELTAS: usize = 50;

fn long_script() -> Vec<AgentEvent> {
    let mut events = vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageStart {
            message: Message::new(Role::Assistant, vec![]),
        },
    ];
    for index in 0..DELTAS {
        events.push(AgentEvent::MessageUpdate {
            delta: MessageDelta::TextDelta {
                index: 0,
                delta: format!("chunk-{index}"),
            },
        });
    }
    events.push(AgentEvent::MessageEnd {
        message: assistant_with_usage("final", None),
    });
    events.push(AgentEvent::TurnEnd { turn: 0 });
    events.push(AgentEvent::AgentEnd {
        reason: AgentEndReason::Completed,
    });
    events
}

#[tokio::test]
async fn slow_reader_with_tiny_outbound_capacity_receives_every_event_in_order() {
    let env = TestEnv::new(vec![RunBehavior::Script(long_script())]);
    let mut config = env.server_config();
    config.outbound_capacity = 1;
    // Tiny duplex buffer so the writer task blocks while the reader pauses.
    let (mut client, handle) = spawn_server_with(&env, config, 512);
    client.initialize().await;
    // Initialize response is larger than 512 bytes only on the server-to-client
    // pipe; reading it freed the pipe. Continue with a session.
    let session_id = create_session(&mut client).await;
    let id = client
        .request_id(
            "session/prompt",
            prompt_params(&session_id, "stream", "follow_up"),
        )
        .await;
    let response = client.wait_response(id).await.expect("prompt response");
    assert!(response["turn_id"].is_string());

    // Expected: 2 user events + agent_start, turn_start, message_start,
    // DELTAS message deltas, message_end, turn_end, agent_end.
    let expected = 2 + 3 + DELTAS + 3;
    let mut events = Vec::with_capacity(expected);
    while events.len() < expected {
        // Pause between reads to hold backpressure on the server.
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        let params = client.next_event().await;
        events.push(params);
    }
    let seqs: Vec<u64> = events.iter().map(|params| params.seq).collect();
    assert_eq!(seqs, (1..=expected as u64).collect::<Vec<_>>());
    let mut seen_deltas = 0;
    for params in &events {
        if let SessionEvent::MessageDelta { delta, .. } = &params.event {
            assert!(matches!(delta, ProtocolDelta::TextDelta { .. }));
            seen_deltas += 1;
        }
    }
    assert_eq!(seen_deltas, DELTAS);
    assert!(matches!(
        events[events.len() - 1].event,
        SessionEvent::AgentEnd {
            reason: AgentEndReason::Completed
        }
    ));
    // Nothing is left over and the connection is still healthy.
    let cancel = client
        .call("session/cancel", json!({"session_id": session_id}))
        .await;
    assert_eq!(cancel["status"], "no_active_turn");
    let load = client
        .call("session/load", json!({"session_id": session_id}))
        .await;
    assert_eq!(load["snapshot"]["seq"], expected as u64);
    assert_eq!(load["snapshot"]["status"], "idle");
    drop(client);
    drop(handle);
}
