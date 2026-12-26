//! Regression tests for fail-closed `RuntimeConfig` / `ContextBudget`
//! validation across config load, `switch_model`, and `switch_session` anchor
//! isolation.

mod session_support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::{CancellationToken, ErrorKind, LoomError, Message, ModelEvent, Usage};
use loom_runtime::{
    CompactionSettings, ContextReport, ContextReportObserver, EpochSwitchReason, RuntimeHooks,
};
use loom_session::Summarizer;
use loom_testing::ScriptedProvider;
use session_support::{TestEnv, bypass_config};

struct RecordingObserver {
    reports: Mutex<Vec<ContextReport>>,
}

impl RecordingObserver {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            reports: Mutex::new(Vec::new()),
        })
    }

    fn reports(&self) -> Vec<ContextReport> {
        self.reports.lock().unwrap().clone()
    }
}

impl ContextReportObserver for RecordingObserver {
    fn on_report(&self, report: &ContextReport) {
        self.reports.lock().unwrap().push(report.clone());
    }
}

fn assistant_text_with_usage(text: &str, usage: Usage) -> Vec<ModelEvent> {
    let mut msg = Message::assistant_text(text);
    msg.usage = Some(usage);
    vec![ModelEvent::Message(msg)]
}

struct StubSummarizer {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Summarizer for StubSummarizer {
    async fn summarize(&self, _messages: &[Message]) -> Result<String, LoomError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok("durable summary".to_string())
    }
}

#[test]
fn runtime_config_rejects_invalid_reserve_ratio_and_zero_input_limit_budget() {
    let env = TestEnv::new();

    for bad_ratio in [1.0, 1.5, -0.1, f64::NAN] {
        let mut config = bypass_config("gpt-4o-mini");
        config.compaction = Some(CompactionSettings {
            reserve_ratio: Some(bad_ratio),
            keep_turns: None,
            keep_recent_tokens: None,
        });
        let resolved = env.resolved(&config, "gpt-4o-mini");
        let err = config
            .validated_context_budget(&resolved.info)
            .expect_err(&format!("reserve_ratio={bad_ratio} must fail closed"));
        assert_eq!(err.kind, ErrorKind::InvalidRequest);

        let session_err = loom_runtime::RuntimeSession::new(
            env.paths(),
            config,
            resolved,
            Some(Arc::new(ScriptedProvider::new(vec![]))),
            env.options(),
            RuntimeHooks::new(),
        )
        .err()
        .expect("RuntimeSession::new must reject invalid reserve_ratio");
        assert_eq!(session_err.kind, ErrorKind::InvalidRequest);
    }

    let mut config = bypass_config("tiny-budget");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(1_000);
    model_cfg.max_output_tokens = Some(200);
    config.params.max_tokens = Some(500);
    let resolved = env.resolved(&config, "tiny-budget");
    let err = config
        .validated_context_budget(&resolved.info)
        .expect_err("output_reserve >= context_window must fail closed");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);

    let session_err = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(Arc::new(ScriptedProvider::new(vec![]))),
        env.options(),
        RuntimeHooks::new(),
    )
    .err()
    .expect("RuntimeSession::new must reject zero input_limit budget");
    assert_eq!(session_err.kind, ErrorKind::InvalidRequest);
}

#[tokio::test]
async fn switch_model_rejects_invalid_budget_and_clears_anchor_on_valid_switch() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![assistant_text_with_usage(
        "t1",
        Usage {
            input_tokens: 1_500,
            output_tokens: 10,
            ..Usage::default()
        },
    )]));
    let mut config = bypass_config("good-a");
    config.provider = Some("openai".to_string());
    config.params.max_tokens = Some(400);
    let models = &mut config.providers.get_mut("openai").unwrap().models;
    models[0].context_window = Some(4_000);
    models[0].max_output_tokens = Some(400);
    models.push(loom_runtime::ProviderModelConfig {
        id: "good-b".to_string(),
        context_window: Some(8_000),
        max_output_tokens: Some(400),
        ..Default::default()
    });
    models.push(loom_runtime::ProviderModelConfig {
        id: "too-small".to_string(),
        context_window: Some(800), // <= max_tokens(400) + safety_margin(500)
        max_output_tokens: Some(400),
        ..Default::default()
    });
    let resolved = env.resolved(&config, "good-a");
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        env.options(),
        RuntimeHooks::new(),
    )
    .unwrap();

    session
        .run_turn("hello", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert!(matches!(
        session.request_projector().anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::Anchored(ref a) if a.prompt_tokens == 1_500
    ));

    // Switching to a model with zero input_limit must fail closed and preserve `good-a`.
    let err = session
        .switch_model("too-small")
        .expect_err("switch_model must reject invalid context budget");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert_eq!(session.model(), "good-a");

    // Switching to a valid different model must clear the prior model's epoch anchor.
    session.switch_model("good-b").unwrap();
    assert_eq!(session.model(), "good-b");
    assert_eq!(
        session.request_projector().anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::Cleared
    );
}

#[test]
fn config_deserialization_rejects_invalid_compaction_reserve_ratio() {
    let dir = tempfile::tempdir().unwrap();
    for (idx, bad_toml) in [
        "[compaction]\nreserve_ratio = 1.0\n",
        "[compaction]\nreserve_ratio = 1.5\n",
        "[compaction]\nreserve_ratio = -0.1\n",
        "[compaction]\nreserve_ratio = nan\n",
        "[compaction]\nreserve_ratio = inf\n",
        "[compaction]\nreserve_ratio = -inf\n",
    ]
    .iter()
    .enumerate()
    {
        let path = dir.path().join(format!("bad-{idx}.toml"));
        std::fs::write(&path, bad_toml).unwrap();
        assert!(
            loom_runtime::load_config_file::<loom_runtime::RuntimeConfig>(&path).is_err(),
            "TOML must reject {bad_toml:?}"
        );
    }
    for bad_json in [
        r#"{"compaction":{"reserve_ratio":1.0}}"#,
        r#"{"compaction":{"reserve_ratio":1.5}}"#,
        r#"{"compaction":{"reserve_ratio":-0.1}}"#,
    ] {
        assert!(
            serde_json::from_str::<loom_runtime::RuntimeConfig>(bad_json).is_err(),
            "JSON must reject {bad_json}"
        );
    }
    let ok_path = dir.path().join("ok.toml");
    std::fs::write(&ok_path, "[compaction]\nreserve_ratio = 0.2\n").unwrap();
    let ok: loom_runtime::RuntimeConfig =
        loom_runtime::load_config_file(&ok_path).unwrap().unwrap();
    assert_eq!(ok.compaction.unwrap().reserve_ratio, Some(0.2));
}

#[tokio::test]
async fn switch_session_resets_request_projector_without_leaking_prior_session_anchor() {
    let env = TestEnv::new();
    let observer = RecordingObserver::new();
    let summarizer_calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text_with_usage(
            "session A reply",
            Usage {
                input_tokens: 50_000,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
        assistant_text_with_usage(
            "session B reply",
            Usage {
                input_tokens: 120,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
    ]));
    let mut config = bypass_config("switch-sess-win");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(10_000);
    model_cfg.max_output_tokens = Some(1_000);
    let resolved = env.resolved(&config, "switch-sess-win");
    let options = env
        .options()
        .with_summarizer(Arc::new(StubSummarizer {
            calls: Arc::clone(&summarizer_calls),
        }))
        .with_context_report_observer(observer.clone());
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new().with_session_compaction(true),
    )
    .unwrap();

    // Session A anchors 50_000 prompt_tokens.
    session
        .run_turn("hello session A", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert!(matches!(
        session.request_projector().anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::Anchored(ref a) if a.prompt_tokens == 50_000
    ));

    // Create a fresh Session B in the same store and switch to it.
    let session_b_id = session.store().create().unwrap().id;
    session.switch_session(&session_b_id).await.unwrap();

    // Session A's 50_000 anchor must NOT leak into Session B!
    assert_eq!(
        session.request_projector().anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::SeedFromSession
    );
    session
        .run_turn("hello session B", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        summarizer_calls.load(Ordering::SeqCst),
        0,
        "Session A's 50_000 anchor must not trigger compaction in fresh Session B"
    );
    let reports = observer.reports();
    assert_eq!(reports.len(), 2);
    assert!(reports[1].cold_start_or_ttl);
    assert_eq!(reports[1].prefix_lcp_ratio, None);
    assert_eq!(
        reports[1].epoch_switch_reason,
        Some(EpochSwitchReason::ExplicitReset)
    );
}

#[tokio::test]
async fn reset_to_new_session_clears_last_context_report_anchor_and_pending_model_switch() {
    let env = TestEnv::new();
    let observer = RecordingObserver::new();
    let summarizer_calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text_with_usage(
            "session A reply",
            Usage {
                input_tokens: 50_000,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
        assistant_text_with_usage(
            "fresh session reply",
            Usage {
                input_tokens: 120,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
    ]));
    let mut config = bypass_config("reset-sess-win");
    config.provider = Some("openai".to_string());
    let model_cfg = &mut config.providers.get_mut("openai").unwrap().models[0];
    model_cfg.context_window = Some(10_000);
    model_cfg.max_output_tokens = Some(1_000);
    let resolved = env.resolved(&config, "reset-sess-win");
    let options = env
        .options()
        .with_summarizer(Arc::new(StubSummarizer {
            calls: Arc::clone(&summarizer_calls),
        }))
        .with_context_report_observer(observer.clone());
    let mut session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        options,
        RuntimeHooks::new().with_session_compaction(true),
    )
    .unwrap();

    session
        .run_turn("hello session A", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert!(session.last_context_report().is_some());
    assert!(matches!(
        session.request_projector().anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::Anchored(ref a) if a.prompt_tokens == 50_000
    ));

    session
        .model_switch_slot()
        .request_switch(loom_core::PendingModelSwitch::new(
            provider,
            "reset-sess-win",
            Default::default(),
        ));
    assert!(session.model_switch_slot().is_pending());

    let new_id = session.reset_to_new_session().unwrap();
    assert_eq!(session.session_id(), new_id);
    assert!(
        session.last_context_report().is_none(),
        "reset_to_new_session must clear stale prior-session last_context_report"
    );
    assert!(
        !session.model_switch_slot().is_pending(),
        "reset_to_new_session must clear pending model_switch_slot"
    );
    assert_eq!(
        session.request_projector().anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::SeedFromSession
    );

    session
        .run_turn("hello fresh session", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(
        summarizer_calls.load(Ordering::SeqCst),
        0,
        "prior session anchor must not trigger compaction in fresh reset session"
    );
    let reports = observer.reports();
    assert_eq!(reports.len(), 2);
    assert!(reports[1].cold_start_or_ttl);
    assert_eq!(reports[1].prefix_lcp_ratio, None);
    assert_eq!(
        reports[1].epoch_switch_reason,
        Some(EpochSwitchReason::ExplicitReset)
    );
}

#[cfg(feature = "app-server")]
#[tokio::test]
async fn model_switch_handle_rejects_invalid_budget_and_clears_epoch_anchor() {
    use loom_app_server::SessionBackend;
    use loom_runtime::app_server::RuntimeSessionBackend;

    let env = TestEnv::new();
    let summarizer_calls = Arc::new(AtomicUsize::new(0));
    let provider = Arc::new(ScriptedProvider::new(vec![
        assistant_text_with_usage(
            "turn 1 on good-a",
            Usage {
                input_tokens: 50_000,
                output_tokens: 10,
                ..Usage::default()
            },
        ),
        vec![ModelEvent::Message(Message::assistant_text(
            "turn 2 on good-b",
        ))],
    ]));
    let mut config = bypass_config("good-a");
    config.provider = Some("openai".to_string());
    config.params.max_tokens = Some(400);
    let models = &mut config.providers.get_mut("openai").unwrap().models;
    models[0].context_window = Some(4_000);
    models[0].max_output_tokens = Some(400);
    models.push(loom_runtime::ProviderModelConfig {
        id: "good-b".to_string(),
        context_window: Some(8_000),
        max_output_tokens: Some(400),
        ..Default::default()
    });
    models.push(loom_runtime::ProviderModelConfig {
        id: "too-small".to_string(),
        context_window: Some(800), // <= max_tokens(400) + safety_margin(500)
        max_output_tokens: Some(400),
        ..Default::default()
    });
    let resolved = env.resolved(&config, "good-a");
    let options = env.options().with_summarizer(Arc::new(StubSummarizer {
        calls: Arc::clone(&summarizer_calls),
    }));
    let session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        RuntimeHooks::new().with_session_compaction(true),
    )
    .unwrap();
    let mut backend = RuntimeSessionBackend::new(session);
    let handle = backend
        .model_switch_handle()
        .expect("backend exposes model_switch_handle");

    // Turn 1 anchors 50_000 prompt tokens on good-a.
    backend
        .run_turn(
            loom_core::AgentInput::text("turn 1"),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert!(matches!(
        backend
            .session()
            .request_projector()
            .anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::Anchored(ref a) if a.prompt_tokens == 50_000
    ));

    // Tiny-window model must fail closed immediately without queueing or persisting ModelChange.
    let err = handle
        .request_model_switch("too-small")
        .expect_err("model_switch_handle must reject zero input_limit budget");
    assert_eq!(err.kind, ErrorKind::InvalidRequest);
    assert!(!backend.session().model_switch_slot().is_pending());
    let stored = backend.session().load_session().unwrap();
    assert!(!stored.entries.iter().any(|entry| matches!(
        &entry.kind,
        loom_session::EntryKind::ModelChange { model, .. } if model == "too-small"
    )));

    // Valid switch to good-b must clear good-a's 50_000 anchor before Turn 2 compaction runs
    // and keep the anchor cleared after sync_applied_model_switch.
    handle.request_model_switch("good-b").unwrap();
    backend
        .run_turn(
            loom_core::AgentInput::text("turn 2"),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(backend.model().as_deref(), Some("good-b"));
    assert_eq!(
        summarizer_calls.load(Ordering::SeqCst),
        0,
        "good-a's 50_000 anchor must be cleared before Turn 2 on good-b evaluates pressure"
    );
    assert_eq!(
        backend
            .session()
            .request_projector()
            .anchor_state_for_pressure(),
        loom_runtime::context::AnchorState::Cleared
    );
}
