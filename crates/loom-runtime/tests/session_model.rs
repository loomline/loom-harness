mod session_support;

use std::sync::Arc;

use loom_core::{AgentEndReason, ModelEvent};
use loom_runtime::RuntimeHooks;
use loom_session::EntryKind;
use loom_testing::ScriptedProvider;
use session_support::{TestEnv, custom_provider_config};

#[tokio::test]
async fn switch_model_updates_config_agent_and_persists_model_change() {
    let env = TestEnv::new();
    let mut config = custom_provider_config("custom", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "from a",
        ))],
        vec![ModelEvent::Message(loom_core::Message::assistant_text(
            "from b",
        ))],
    ]));
    let mut session = env.start(
        config,
        "model-a",
        Some(provider.clone()),
        RuntimeHooks::new(),
    );
    assert_eq!(session.model(), "model-a");
    assert_eq!(session.provider_name(), "custom");
    session
        .run_turn("one", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(provider.requests()[0].model, "model-a");

    session.switch_model("model-b").unwrap();
    assert_eq!(session.model(), "model-b");
    assert_eq!(session.provider_name(), "custom");
    assert_eq!(session.config().model.as_deref(), Some("model-b"));
    assert_eq!(session.config().provider.as_deref(), Some("custom"));
    assert_eq!(session.provider().name(), "scripted");
    let entries = env.store.entries(session.session_id()).unwrap();
    let model_changes: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            EntryKind::ModelChange { model, provider } => {
                assert_eq!(provider.as_deref(), Some("custom"));
                Some(model.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(model_changes, vec!["model-a", "model-b"]);

    session
        .run_turn("two", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[1].model, "model-b");
    assert_eq!(
        requests[1]
            .messages
            .iter()
            .map(|message| message.role.clone())
            .collect::<Vec<_>>(),
        vec![
            loom_core::Role::User,
            loom_core::Role::Assistant,
            loom_core::Role::User
        ]
    );

    let error = session.switch_model("  ").unwrap_err();
    assert!(!error.to_string().is_empty());
    assert_eq!(session.model(), "model-b");
    assert_eq!(session.provider_name(), "custom");
}

#[tokio::test]
async fn switch_model_rebuilds_provider_built_from_config() {
    let env = TestEnv::new();
    env.api_keys.insert("CUSTOM_API_KEY", "test-key");
    let mut config = custom_provider_config("custom", "openai", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let mut session = env.start(config, "model-a", None, RuntimeHooks::new());
    assert_eq!(session.provider().name(), "openai");
    session.switch_model("model-b").unwrap();
    assert_eq!(session.model(), "model-b");
    assert_eq!(session.provider_name(), "custom");
    assert_eq!(session.provider().name(), "openai");
}

#[tokio::test]
async fn thinking_level_validates_and_updates_resolved_params() {
    let env = TestEnv::new();
    let mut config = custom_provider_config("custom", "anthropic", &["model-a"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        loom_core::Message::assistant_text("ok"),
    )]]));
    let mut session = env.start(
        config,
        "model-a",
        Some(provider.clone()),
        RuntimeHooks::new(),
    );
    assert_eq!(session.thinking_level(), None);
    assert!(session.set_thinking_level("not-a-level").is_err());
    session.set_thinking_level("high").unwrap();
    assert_eq!(session.thinking_level(), Some("high"));
    let reason = session
        .run_turn("hi", loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let request = &provider.requests()[0];
    let thinking = request.params.thinking.as_ref().expect("thinking params");
    assert!(thinking.enabled);
}
