use std::sync::Arc;

use loom_coding_agent::config::Config;
use loom_coding_agent::session::CodingSession;
use loom_core::{
    CancellationToken, ContentBlock, Message, ModelEvent, ModelParams, ThinkingConfig,
};
use loom_testing::ScriptedProvider;
use tempfile::tempdir;

fn text_response(text: &str) -> Vec<ModelEvent> {
    vec![ModelEvent::Message(Message::assistant(vec![
        ContentBlock::text(text),
    ]))]
}

#[tokio::test]
async fn resume_keeps_top_level_thinking_level_and_budget_clamp() {
    let dir = tempdir().unwrap();
    let workspace = dir.path().join("ws");
    std::fs::create_dir_all(&workspace).unwrap();
    let config = Config {
        model: Some("test-model".to_string()),
        provider: Some("openai".to_string()),
        thinking: Some("high".to_string()),
        params: ModelParams {
            max_tokens: Some(1024),
            ..ModelParams::default()
        },
        ..Config::default()
    };
    let provider = Arc::new(ScriptedProvider::new(vec![]));
    let session = CodingSession::builder(&workspace)
        .config(config.clone())
        .provider(provider)
        .build()
        .unwrap();
    let session_id = session.session_id().to_string();
    drop(session);

    let provider = Arc::new(ScriptedProvider::new(vec![text_response("ok")]));
    let mut resumed = CodingSession::builder(&workspace)
        .config(config)
        .provider(provider.clone())
        .resume(&session_id)
        .build()
        .unwrap();
    let mut expected = ThinkingConfig::from_level("high").unwrap();
    expected.budget_tokens = Some(1023);
    assert_eq!(
        resumed.thinking_config(),
        Some(&expected),
        "resume must keep top-level thinking and clamp the budget to max_tokens - 1"
    );

    let reason = resumed
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, loom_core::AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].params.thinking, Some(expected));
}
