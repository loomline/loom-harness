mod session_support;

use std::sync::Arc;

use loom_core::{CancellationToken, Message, ModelEvent, Usage};
use loom_providers::{ModelCapabilities, ModelCatalog, ModelInfo};
use loom_runtime::{ModelOverride, RuntimeConfig, RuntimeHooks, RuntimeSession, resolve_model};
use loom_testing::ScriptedProvider;
use session_support::TestEnv;

fn model_info(id: &str, provider: &str, context_window: usize) -> ModelInfo {
    ModelInfo::new(
        id,
        provider,
        ModelCapabilities {
            context_window,
            max_output_tokens: 4_096,
            ..Default::default()
        },
    )
}

fn response_with_model(model: &str) -> Vec<ModelEvent> {
    let mut message = Message::assistant_text("ok").with_source("anthropic", model);
    message.usage = Some(Usage {
        input_tokens: 1_000,
        output_tokens: 100,
        ..Default::default()
    });
    vec![ModelEvent::Message(message)]
}

fn build_session(config: RuntimeConfig, catalog: ModelCatalog) -> (TestEnv, RuntimeSession) {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![response_with_model(
        "real-1m-model",
    )]));
    let env_keys = loom_runtime::EnvKeys::new("TEST_MODEL", "TEST_PROVIDER", "TEST_BASE_URL");
    let resolved = resolve_model(&config, &catalog, &env_keys, "alias-model", &|_| None)
        .expect("resolve test model");
    let options = env.options().with_model_catalog(catalog);
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::default(),
    )
    .expect("create runtime session");
    (env, session)
}

#[tokio::test]
async fn effective_context_window_prefers_explicit_override_then_response_model_catalog() {
    let mut catalog = ModelCatalog::new();
    catalog.insert(model_info("alias-model", "anthropic", 200_000));
    catalog.insert(model_info("real-1m-model", "anthropic", 1_000_000));

    let config = RuntimeConfig {
        model: Some("alias-model".to_string()),
        provider: Some("anthropic".to_string()),
        ..Default::default()
    };
    let (_env, mut session) = build_session(config, catalog.clone());
    assert_eq!(session.effective_context_window(), 200_000);

    // Once the provider reports `real-1m-model`, the window switches to its catalog entry.
    session
        .run_turn("hi", CancellationToken::new(), &mut |_| {})
        .await
        .expect("turn succeeds");
    assert_eq!(
        session.latest_response_model().unwrap().as_deref(),
        Some("real-1m-model")
    );
    assert_eq!(session.effective_context_window(), 1_000_000);
    assert_eq!(
        session.context_usage().unwrap().unwrap().context_window,
        1_000_000
    );

    // Explicit config override on the request model takes precedence over response_model catalog.
    let mut override_config = RuntimeConfig {
        model: Some("alias-model".to_string()),
        provider: Some("anthropic".to_string()),
        ..Default::default()
    };
    override_config.models.insert(
        "alias-model".to_string(),
        ModelOverride {
            context_window: Some(320_000),
            ..Default::default()
        },
    );
    let (_env2, mut overridden) = build_session(override_config, catalog);
    overridden
        .run_turn("hi", CancellationToken::new(), &mut |_| {})
        .await
        .expect("turn succeeds");
    assert_eq!(
        overridden.latest_response_model().unwrap().as_deref(),
        Some("real-1m-model")
    );
    assert_eq!(overridden.effective_context_window(), 320_000);
}
