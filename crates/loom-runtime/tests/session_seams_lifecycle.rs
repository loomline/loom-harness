mod extension_support;
mod seam_support;
mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use loom_core::{
    AgentEndReason, AgentEvent, AgentInput, CancellationToken, ContentBlock, Message, ModelEvent,
    Role,
};
use loom_ext::abi::{
    InputDelivery, InputOutcome, InputRequest, SERVICE_INPUT_ADMISSION, SERVICE_JOBS,
};
use loom_runtime::RuntimeHooks;
use loom_session::SessionStore;
use loom_testing::ScriptedProvider;
use serde_json::json;

use extension_support::{HangingProvider, TestExt, invoke_service, spec_for_ext};
use seam_support::{RecordingBackground, RecordingShutdownHook, RecordingValidator, text_of};
use session_support::{TestEnv, bypass_config};

fn scripted(responses: usize) -> Arc<ScriptedProvider> {
    Arc::new(ScriptedProvider::new(
        (0..responses)
            .map(|index| {
                vec![ModelEvent::Message(Message::assistant_text(format!(
                    "reply-{index}"
                )))]
            })
            .collect(),
    ))
}

fn input_of(message: &Message) -> String {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("")
}

#[tokio::test]
async fn background_input_hook_tracks_turns_steering_wake_inputs_and_shutdown() {
    let env = TestEnv::new();
    let provider = scripted(3);
    let background = Arc::new(RecordingBackground::new());
    let shutdown = Arc::new(RecordingShutdownHook::new());
    background.queue_wake(AgentInput::text("stale wake"));
    let hooks = RuntimeHooks::new()
        .with_background_input_hook(background.clone())
        .with_shutdown_hook(shutdown.clone());
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(provider.clone()),
        hooks,
    );
    assert_eq!(session.background_work_summary().queued, 1);

    let steering = session.steering_handle();
    let mut steered = false;
    let reason = session
        .run_turn("hello", CancellationToken::new(), &mut |event| {
            if !steered
                && let AgentEvent::MessageEnd { message } = event
                && message.role == Role::Assistant
            {
                steered = true;
                steering.steer(AgentInput::text("steer-now"));
            }
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert!(steered);
    assert_eq!(
        background.events(),
        vec!["before_user_turn", "on_steered:steer-now"]
    );
    assert_eq!(input_of(&provider.requests()[0].messages[0]), "hello");
    assert!(
        provider.requests()[1]
            .messages
            .iter()
            .any(|message| input_of(message) == "steer-now")
    );
    assert_eq!(session.background_work_summary().queued, 0);

    background.queue_wake(AgentInput::text("host-wake-1"));
    background.set_active(2);
    let summary = session.background_work_summary();
    assert_eq!(summary.active, 2);
    assert_eq!(summary.queued, 1);
    let wakes = session.take_wake_inputs();
    assert_eq!(wakes.len(), 1);
    assert_eq!(text_of(&wakes[0].input), "host-wake-1");
    assert_eq!(session.background_work_summary().queued, 0);

    background.clear_events();
    let reason = session
        .run_wake_turn(
            AgentInput::text("background wake"),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    assert_eq!(
        background.events(),
        vec!["before_wake_turn:background wake"]
    );
    assert_eq!(session.last_trigger(), "background");

    session.shutdown();
    session.shutdown();
    assert_eq!(background.shutdowns(), 1);
    assert_eq!(shutdown.calls(), 1);
    assert_eq!(
        background.events().last().map(String::as_str),
        Some("shutdown")
    );
    drop(session);
    assert_eq!(background.shutdowns(), 1);
    assert_eq!(shutdown.calls(), 1);
}

#[tokio::test]
async fn background_summary_and_wake_inputs_merge_extension_and_host_work() {
    let env = TestEnv::new();
    let ext = Arc::new(TestExt::new("fake-ext"));
    let options = env
        .options()
        .with_config_dir(env.config_dir.clone())
        .with_extension_host_spec(spec_for_ext(ext));
    let provider = Arc::new(HangingProvider::new());
    let background = Arc::new(RecordingBackground::new());
    background.set_active(2);
    background.queue_wake(AgentInput::text("host-a"));
    background.queue_wake(AgentInput::text("host-b"));
    let hooks = RuntimeHooks::new().with_background_input_hook(background.clone());
    let config = bypass_config("gpt-4o-mini");
    let resolved = env.resolved(&config, "gpt-4o-mini");
    let session = loom_runtime::RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap();
    let controller = session
        .extension_controller()
        .expect("extension controller")
        .clone();
    let scope = session.main_scope();
    let session_id = session.session_id().to_string();

    invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope.clone(),
        SERVICE_JOBS,
        "submit_model_job",
        json!({
            "request": {
                "purpose": "summary-test",
                "messages": [Message::user("job input")],
                "idempotency_key": "job-1"
            }
        }),
    )
    .await
    .unwrap();
    assert_eq!(controller.jobs.active_job_count(&session_id), 1);

    let req = InputRequest::new(
        "user",
        InputDelivery::Queue,
        "ext-q",
        AgentInput::text("ext-first"),
    );
    let out = invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope,
        SERVICE_INPUT_ADMISSION,
        "request_input",
        serde_json::to_value(&req).unwrap(),
    )
    .await
    .unwrap();
    let outcome: InputOutcome = serde_json::from_value(out).unwrap();
    assert_eq!(
        outcome,
        InputOutcome::Admitted {
            delivery: InputDelivery::Queue
        }
    );

    let summary = session.background_work_summary();
    assert_eq!(summary.active, 3);
    assert_eq!(summary.queued, 3);

    let wakes = session.take_wake_inputs();
    assert_eq!(wakes.len(), 3);
    assert_eq!(text_of(&wakes[0].input), "ext-first");
    assert!(wakes[0].queue_only);
    assert_eq!(text_of(&wakes[1].input), "host-a");
    assert_eq!(text_of(&wakes[2].input), "host-b");
    assert!(!wakes[1].queue_only);
    let summary = session.background_work_summary();
    assert_eq!(summary.queued, 0);
    assert_eq!(summary.active, 3);

    controller.jobs.cancel_session(&session_id).await;
    assert_eq!(controller.jobs.active_job_count(&session_id), 0);
}

#[test]
fn shutdown_hook_runs_once_on_explicit_shutdown_and_drop() {
    let env = TestEnv::new();
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let mut session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        RuntimeHooks::new().with_shutdown_fn(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
    );
    session.shutdown();
    session.shutdown();
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    drop(session);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    let dropped = Arc::new(AtomicUsize::new(0));
    let counter = dropped.clone();
    let session = env.start(
        bypass_config("gpt-4o-mini"),
        "gpt-4o-mini",
        Some(Arc::new(ScriptedProvider::new(Vec::new()))),
        RuntimeHooks::new().with_shutdown_fn(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        }),
    );
    assert_eq!(dropped.load(Ordering::SeqCst), 0);
    drop(session);
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
}

#[test]
fn model_config_validator_runs_on_construction_and_blocks_state_commit() {
    let env = TestEnv::new();
    let mut config =
        session_support::custom_provider_config("custom", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".into());
    config.permission_mode = Some("bypass".into());
    let validator = Arc::new(RecordingValidator::new());
    validator.set_reject(Some("construction rejected"));
    let provider = Arc::new(ScriptedProvider::new(Vec::new()));
    let error = match loom_runtime::RuntimeSession::new(
        env.paths(),
        config.clone(),
        env.resolved(&config, "model-a"),
        Some(provider.clone()),
        env.options(),
        RuntimeHooks::new().with_model_config_validator(validator.clone()),
    ) {
        Ok(_) => panic!("construction validator rejection must fail"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("construction rejected"),
        "{error}"
    );
    assert!(env.store.list().unwrap().is_empty());
    assert_eq!(validator.calls().len(), 1);

    validator.set_reject(None);
    validator.clear_calls();
    let mut session = env.start(
        config,
        "model-a",
        Some(provider),
        RuntimeHooks::new().with_model_config_validator(validator.clone()),
    );
    assert_eq!(
        validator.calls(),
        vec![(
            "model-a".to_string(),
            "model-a".to_string(),
            None,
            "custom".to_string()
        )]
    );

    validator.set_reject(Some("switch rejected"));
    let error = session.switch_model("model-b").unwrap_err();
    assert!(error.to_string().contains("switch rejected"), "{error}");
    assert_eq!(session.model(), "model-a");
    assert_eq!(session.config().model.as_deref(), Some("model-a"));
    assert_eq!(session.provider_name(), "custom");
    assert!(!session.load_session().unwrap().entries.iter().any(|entry| {
        matches!(&entry.kind, loom_session::EntryKind::ModelChange { model, .. } if model == "model-b")
    }));

    validator.set_reject(Some("thinking rejected"));
    let error = session.set_thinking_level("high").unwrap_err();
    assert!(error.to_string().contains("thinking rejected"), "{error}");
    assert_eq!(session.thinking_level(), None);
    assert!(session.thinking_config().is_none());

    validator.set_reject(None);
    validator.clear_calls();
    session.switch_model("model-b").unwrap();
    assert_eq!(session.model(), "model-b");
    session.set_thinking_level("high").unwrap();
    assert_eq!(session.thinking_level(), Some("high"));
    let thinking = session.thinking_config().expect("thinking config");
    assert!(thinking.enabled);
    let calls = validator.calls();
    assert!(
        calls
            .iter()
            .any(|call| call.1 == "model-b" && call.2.is_none())
    );
    assert!(
        calls
            .iter()
            .any(|call| call.1 == "model-b" && call.2.as_deref() == Some("high"))
    );
}
