mod app_server_support;

use loom_testing::ScriptedProvider;
use std::sync::Arc;

use app_server_support::{
    create_session, spawn_server, test_config, text_prompt, vision_config, wait_idle,
};
use loom_core::{Message, ModelEvent, Usage};
use serde_json::json;
use tempfile::tempdir;

fn usage_response(text: &str, usage: Usage) -> Vec<ModelEvent> {
    let mut message = Message::assistant_text(text);
    message.usage = Some(usage);
    vec![ModelEvent::Message(message)]
}

fn sample_usage() -> Usage {
    Usage {
        input_tokens: 1000,
        output_tokens: 100,
        cache_read_input_tokens: Some(500),
        cache_creation_input_tokens: Some(200),
        cache_creation_5m_input_tokens: None,
        cache_creation_1h_input_tokens: None,
        budget_units: None,
        reasoning_tokens: None,
    }
}

async fn run_one_turn(
    config: loom_coding_agent::config::Config,
    usage: Usage,
) -> serde_json::Value {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let provider = Arc::new(ScriptedProvider::new(vec![usage_response("hello", usage)]));
    let (mut client, server) = spawn_server(&workspace, config, Some(provider));
    client.initialize().await;
    let session_id = create_session(&mut client).await;
    client
        .call(
            "session/prompt",
            text_prompt(&session_id, "hi", "follow_up"),
        )
        .await;
    client.until_agent_end().await;
    let snapshot = wait_idle(&mut client, &session_id).await;
    server.abort();
    snapshot
}

#[tokio::test]
async fn snapshot_usage_includes_tokens_and_cost_for_priced_model() {
    let snapshot = run_one_turn(vision_config(), sample_usage()).await;
    let usage = &snapshot["usage"];
    assert_eq!(usage["input_tokens"], json!(1000));
    assert_eq!(usage["output_tokens"], json!(100));
    assert_eq!(usage["cache_read_input_tokens"], json!(500));
    assert_eq!(usage["cache_creation_input_tokens"], json!(200));
    let cost = usage["cost_usd"].as_f64().expect("priced cost");
    assert!((cost - 0.0054).abs() < 1e-9, "unexpected cost {cost}");
}

#[tokio::test]
async fn snapshot_usage_omits_cost_for_unknown_model() {
    let snapshot = run_one_turn(test_config(), sample_usage()).await;
    let usage = &snapshot["usage"];
    assert_eq!(usage["input_tokens"], json!(1000));
    assert_eq!(usage["output_tokens"], json!(100));
    assert!(usage.get("cost_usd").is_none(), "usage: {usage}");
}
