mod extension_support;
mod seam_support;
mod session_support;

use std::sync::{Arc, Mutex};

use loom_core::{
    AgentInput, CancellationToken, LoomError, Message, ModelEvent, ModelParams,
    ModelSelectionAction, ThinkingConfig,
};
use loom_runtime::{
    ProviderModelConfig, ProviderSettings, RuntimeConfig, RuntimeHooks, RuntimeSession,
};
use loom_session::SessionStore;
use loom_testing::ScriptedProvider;

use extension_support::{TestExt, spec_for_ext};
use seam_support::{RecordingSelectionHook, shared_log};
use session_support::{TestEnv, bypass_config, custom_provider_config};

#[derive(Clone, Default)]
struct SelectionControls {
    model: Option<String>,
    provider: Option<String>,
    reject: Option<String>,
    invalid: bool,
}

fn selection_hook(
    name: &str,
    log: Arc<Mutex<Vec<String>>>,
    controls: Arc<Mutex<SelectionControls>>,
    thinking: bool,
) -> Arc<RecordingSelectionHook> {
    let model_controls = controls.clone();
    let model_hook = RecordingSelectionHook::new(name, log).with_model(move |context| {
        let controls = model_controls.lock().unwrap().clone();
        if let Some(reason) = controls.reject {
            return Ok(ModelSelectionAction::Reject(reason));
        }
        if controls.invalid {
            return Ok(ModelSelectionAction::Replace {
                provider: None,
                model: Some("missing-model".to_string()),
                params: None,
            });
        }
        if let Some(model) = controls.model {
            context.model = model;
        }
        if let Some(provider) = controls.provider {
            context.provider = provider;
        }
        Ok(ModelSelectionAction::Continue)
    });
    if !thinking {
        return Arc::new(model_hook);
    }
    let thinking_controls = controls.clone();
    Arc::new(model_hook.with_thinking(move |context| {
        let controls = thinking_controls.lock().unwrap().clone();
        if let Some(reason) = controls.reject {
            return Ok(ModelSelectionAction::Reject(reason));
        }
        if context.trigger.as_deref() == Some("user") {
            return Ok(ModelSelectionAction::Replace {
                provider: None,
                model: None,
                params: Some(ModelParams {
                    max_tokens: Some(2048),
                    thinking: Some(ThinkingConfig::from_level("medium").unwrap()),
                    ..ModelParams::default()
                }),
            });
        }
        Ok(ModelSelectionAction::Continue)
    }))
}

fn two_provider_config() -> RuntimeConfig {
    let mut config = RuntimeConfig::default();
    config.providers.insert(
        "alpha".to_string(),
        ProviderSettings {
            kind: "openai".to_string(),
            base_url: Some("http://localhost:1".to_string()),
            api_key_env: Some("ALPHA_API_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: "model-a".to_string(),
                context_window: Some(32_000),
                max_output_tokens: Some(4_000),
                supports_images: None,
                reasoning: None,
                prompt_caching: None,
                supports_tool_call: None,
                pricing: None,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    config.providers.insert(
        "beta".to_string(),
        ProviderSettings {
            kind: "anthropic".to_string(),
            base_url: Some("http://localhost:2".to_string()),
            api_key_env: Some("BETA_API_KEY".to_string()),
            prompt_cache: None,
            cache_retention: None,
            api: None,
            request_flavor: None,
            compat: None,
            models: vec![ProviderModelConfig {
                id: "model-b".to_string(),
                context_window: Some(32_000),
                max_output_tokens: Some(4_000),
                supports_images: None,
                reasoning: None,
                prompt_caching: None,
                supports_tool_call: None,
                pricing: None,
                ..Default::default()
            }],
            ..Default::default()
        },
    );
    config.model = Some("model-a".to_string());
    config.provider = Some("alpha".to_string());
    config.permission_mode = Some("bypass".to_string());
    config
}

#[test]
fn selection_hooks_run_model_then_thinking_and_apply_constructor_selection() {
    let env = TestEnv::new();
    let mut config = custom_provider_config("custom", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let log = shared_log();
    let controls = Arc::new(Mutex::new(SelectionControls {
        model: Some("model-b".to_string()),
        ..SelectionControls::default()
    }));
    let first = selection_hook("first", log.clone(), controls.clone(), true);
    let second = Arc::new(
        RecordingSelectionHook::new("second", log.clone())
            .with_model(|_| Ok(ModelSelectionAction::Continue)),
    );
    let hooks = RuntimeHooks::new().with_hook(first).with_hook(second);
    let session = env.start(
        config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        hooks,
    );
    assert_eq!(session.model(), "model-b");
    assert_eq!(session.provider_name(), "custom");
    assert_eq!(session.config().model.as_deref(), Some("model-b"));
    assert_eq!(session.config().provider.as_deref(), Some("custom"));
    let thinking = session.thinking_config().expect("thinking config");
    assert!(thinking.enabled);
    assert_eq!(thinking.budget_tokens, Some(4096));
    assert_eq!(
        log.lock().unwrap().clone(),
        vec![
            "first:model:custom:model-a:Some(\"user\")".to_string(),
            "second:model:custom:model-b:Some(\"user\")".to_string(),
            "first:thinking:custom:model-b:Some(\"user\")".to_string(),
        ]
    );
}

#[test]
fn selection_hooks_use_resume_trigger_and_include_extension_provider_hooks() {
    let env = TestEnv::new();
    let created = env.store.create().unwrap();
    let log = shared_log();
    let controls = Arc::new(Mutex::new(SelectionControls {
        model: Some("model-b".to_string()),
        ..SelectionControls::default()
    }));
    let host_hook = selection_hook("host", log.clone(), controls.clone(), false);
    let extension_hook = selection_hook("ext", log.clone(), controls.clone(), false);
    let ext = Arc::new(TestExt::new("select-ext").with_hook(extension_hook));
    let hooks = RuntimeHooks::new().with_hook(host_hook);
    let options = env.options().with_extension_host_spec(spec_for_ext(ext));
    let mut config = custom_provider_config("custom", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let resolved = env.resolved(&config, "model-a");
    let session = RuntimeSession::resume(
        env.paths(),
        config,
        resolved,
        created.id,
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        options,
        hooks,
    )
    .unwrap();
    assert_eq!(session.model(), "model-b");
    assert_eq!(
        log.lock().unwrap().clone(),
        vec![
            "host:model:custom:model-a:Some(\"resume\")".to_string(),
            "ext:model:custom:model-b:Some(\"resume\")".to_string(),
        ]
    );
}

#[tokio::test]
async fn preturn_and_switch_selection_hooks_apply_and_rejections_roll_back() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("one"))],
        vec![ModelEvent::Message(Message::assistant_text("two"))],
        vec![ModelEvent::Message(Message::assistant_text("three"))],
    ]));
    let mut config = custom_provider_config("custom", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let log = shared_log();
    let controls = Arc::new(Mutex::new(SelectionControls::default()));
    let hooks = RuntimeHooks::new().with_hook(selection_hook(
        "select",
        log.clone(),
        controls.clone(),
        false,
    ));
    let mut session = env.start(config, "model-a", Some(provider.clone()), hooks);
    log.lock().unwrap().clear();

    controls.lock().unwrap().model = Some("model-b".to_string());
    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, loom_core::AgentEndReason::Completed);
    assert_eq!(session.model(), "model-b");
    assert_eq!(provider.requests()[0].model, "model-b");
    assert_eq!(
        log.lock().unwrap().clone(),
        vec!["select:model:custom:model-a:Some(\"user\")".to_string()]
    );

    controls.lock().unwrap().reject = Some("denied by host".to_string());
    log.lock().unwrap().clear();
    let error = session
        .run_turn("blocked", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap_err();
    assert!(error.to_string().contains("denied by host"), "{error}");
    assert_eq!(session.model(), "model-b");
    assert_eq!(provider.requests().len(), 1);
    assert!(
        session
            .load_session()
            .unwrap()
            .entries
            .iter()
            .all(|entry| match &entry.kind {
                loom_session::EntryKind::Message { message } => {
                    message.content.iter().all(|block| match block {
                        loom_core::ContentBlock::Text { text } => text != "blocked",
                        _ => true,
                    })
                }
                _ => true,
            })
    );

    controls.lock().unwrap().reject = None;
    controls.lock().unwrap().invalid = true;
    let error = session
        .run_turn("invalid", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap_err();
    assert!(error.to_string().contains("missing-model"), "{error}");
    assert_eq!(session.model(), "model-b");
    assert_eq!(provider.requests().len(), 1);
    controls.lock().unwrap().invalid = false;

    controls.lock().unwrap().model = Some("model-a".to_string());
    log.lock().unwrap().clear();
    session.switch_model("model-b").unwrap();
    assert_eq!(session.model(), "model-a");
    assert_eq!(session.config().model.as_deref(), Some("model-a"));
    assert_eq!(
        log.lock().unwrap().clone(),
        vec!["select:model:custom:model-b:Some(\"switch_model\")".to_string()]
    );

    let model_changes_before = session
        .load_session()
        .unwrap()
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, loom_session::EntryKind::ModelChange { .. }))
        .count();
    controls.lock().unwrap().reject = Some("switch denied".to_string());
    let error = session.switch_model("model-b").unwrap_err();
    assert!(error.to_string().contains("switch denied"), "{error}");
    assert_eq!(session.model(), "model-a");
    assert_eq!(session.provider_name(), "custom");
    assert_eq!(session.config().model.as_deref(), Some("model-a"));
    assert_eq!(
        session
            .load_session()
            .unwrap()
            .entries
            .iter()
            .filter(|entry| matches!(entry.kind, loom_session::EntryKind::ModelChange { .. }))
            .count(),
        model_changes_before
    );

    controls.lock().unwrap().reject = None;
    controls.lock().unwrap().model = Some("model-b".to_string());
    let reason = session
        .run_wake_turn(
            AgentInput::text("wake"),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, loom_core::AgentEndReason::Completed);
    assert_eq!(session.model(), "model-b");
    assert_eq!(provider.requests()[1].model, "model-b");
    assert_eq!(session.last_trigger(), "background");
}

#[test]
fn selection_provider_change_reselects_configured_provider_and_switch_reselects() {
    let env = TestEnv::new();
    env.api_keys.insert("ALPHA_API_KEY", "alpha-key");
    env.api_keys.insert("BETA_API_KEY", "beta-key");
    let log = shared_log();
    let controls = Arc::new(Mutex::new(SelectionControls {
        model: Some("model-b".to_string()),
        provider: Some("beta".to_string()),
        ..SelectionControls::default()
    }));
    let hooks = RuntimeHooks::new().with_hook(selection_hook(
        "select",
        log.clone(),
        controls.clone(),
        false,
    ));
    let config = two_provider_config();
    let resolved = env.resolved(&config, "model-a");
    let mut session =
        RuntimeSession::new(env.paths(), config, resolved, None, env.options(), hooks).unwrap();
    assert_eq!(session.model(), "model-b");
    assert_eq!(session.provider_name(), "beta");
    assert_eq!(session.config().provider.as_deref(), Some("beta"));
    assert_eq!(session.provider().name(), "beta");

    controls.lock().unwrap().model = None;
    controls.lock().unwrap().provider = None;
    log.lock().unwrap().clear();
    session.switch_model("model-a").unwrap();
    assert_eq!(session.model(), "model-a");
    assert_eq!(session.provider_name(), "alpha");
    assert_eq!(session.provider().name(), "alpha");
    assert_eq!(
        log.lock().unwrap().clone(),
        vec!["select:model:alpha:model-a:Some(\"switch_model\")".to_string()]
    );

    controls.lock().unwrap().model = Some("model-b".to_string());
    controls.lock().unwrap().provider = Some("beta".to_string());
    log.lock().unwrap().clear();
    session.switch_model("model-a").unwrap();
    assert_eq!(session.model(), "model-b");
    assert_eq!(session.provider_name(), "beta");
    assert_eq!(session.provider().name(), "beta");
    assert_eq!(session.config().provider.as_deref(), Some("beta"));
}

#[test]
fn selection_hook_model_only_switch_preserves_provider() {
    let env = TestEnv::new();
    let mut config = bypass_config("model-a");
    config
        .providers
        .get_mut("openai")
        .unwrap()
        .models
        .push(ProviderModelConfig {
            id: "model-b".to_string(),
            context_window: Some(32_000),
            max_output_tokens: Some(4_000),
            supports_images: None,
            reasoning: None,
            prompt_caching: None,
            supports_tool_call: None,
            pricing: None,
            ..Default::default()
        });
    let log = shared_log();
    let controls = Arc::new(Mutex::new(SelectionControls {
        model: Some("model-b".to_string()),
        ..SelectionControls::default()
    }));
    let hooks = RuntimeHooks::new().with_hook(selection_hook("select", log, controls, false));
    let session = env.start(
        config,
        "model-a",
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        hooks,
    );
    assert_eq!(session.model(), "model-b");
    assert_eq!(session.provider_name(), "openai");
    assert_eq!(session.config().provider.as_deref(), Some("openai"));
}

#[allow(dead_code)]
fn _assert_error_type(_: LoomError) {}
