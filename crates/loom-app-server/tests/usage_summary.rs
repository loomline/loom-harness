mod common;

use common::{
    RunBehavior, TestEnv, assistant_with_usage, create_session, prompt_and_run, spawn_server,
};
use loom_core::{AgentEndReason, AgentEvent, Usage};
use loom_protocol::SessionUsageSummary;

fn completed_turn() -> RunBehavior {
    let message = assistant_with_usage(
        "hello",
        Some(Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_input_tokens: None,
            cache_creation_input_tokens: None,
            cache_creation_5m_input_tokens: None,
            cache_creation_1h_input_tokens: None,
            budget_units: None,
            reasoning_tokens: None,
        }),
    );
    RunBehavior::Script(vec![
        AgentEvent::AgentStart,
        AgentEvent::TurnStart { turn: 0 },
        AgentEvent::MessageEnd {
            message: message.clone(),
        },
        AgentEvent::TurnEnd { turn: 0 },
        AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed,
        },
    ])
}

fn summary(input: u64, output: u64, cost: Option<f64>) -> SessionUsageSummary {
    SessionUsageSummary {
        input_tokens: input,
        output_tokens: output,
        cache_read_input_tokens: 3,
        cache_creation_input_tokens: 2,
        reasoning_tokens: None,
        cost_usd: cost,
    }
}

#[tokio::test]
async fn session_load_snapshot_includes_backend_usage_summary() {
    let env = TestEnv::new(Vec::new());
    let initial = summary(100, 20, Some(0.5));
    env.set_usage_summary(Some(initial.clone()));
    let (mut client, server) = spawn_server(&env);
    client.initialize().await;

    let session_id = create_session(&mut client).await;
    let load = client
        .call(
            "session/load",
            serde_json::json!({ "session_id": session_id }),
        )
        .await;
    assert_eq!(
        load["snapshot"]["usage"],
        serde_json::json!({
            "input_tokens": 100,
            "output_tokens": 20,
            "cache_read_input_tokens": 3,
            "cache_creation_input_tokens": 2,
            "cost_usd": 0.5
        })
    );

    server.abort();
}

#[tokio::test]
async fn snapshot_usage_refreshes_after_a_turn_completes() {
    let env = TestEnv::new(vec![completed_turn()]);
    let initial = summary(100, 20, Some(0.5));
    env.set_usage_summary(Some(initial));
    let (mut client, server) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;

    let updated = summary(150, 30, None);
    env.set_usage_summary(Some(updated));
    prompt_and_run(&mut client, &session_id, "hi").await;

    let load = client
        .call(
            "session/load",
            serde_json::json!({ "session_id": session_id }),
        )
        .await;
    assert_eq!(
        load["snapshot"]["usage"],
        serde_json::json!({
            "input_tokens": 150,
            "output_tokens": 30,
            "cache_read_input_tokens": 3,
            "cache_creation_input_tokens": 2
        })
    );

    server.abort();
}

#[tokio::test]
async fn snapshot_without_backend_usage_omits_usage_field() {
    let env = TestEnv::new(Vec::new());
    let (mut client, server) = spawn_server(&env);
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    let load = client
        .call(
            "session/load",
            serde_json::json!({ "session_id": session_id }),
        )
        .await;
    assert!(load["snapshot"].get("usage").is_none());

    server.abort();
}
