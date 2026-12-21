mod extension_support;
mod session_support;

use std::sync::Arc;

use loom_core::{AgentInput, ContentBlock, ErrorKind, Message, ModelEvent, ModelProvider, Role};
use loom_ext::{
    BackgroundWorkSummary, Generation, InputDelivery, InputOutcome, InputRefusal,
    RuntimeInputRequest, SessionMutation,
};
use loom_runtime::{RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions};
use loom_session::{EntryKind, SessionStore};
use loom_testing::ScriptedProvider;
use serde_json::json;

use extension_support::{
    RecordingBusHandler, RecordingFactory, RecordingMutation, RecordingSettled, error_contains,
    snapshot_with_extension,
};
use session_support::{TestEnv, bypass_config};

fn request(trigger: &str, delivery: InputDelivery, key: &str, text: &str) -> RuntimeInputRequest {
    RuntimeInputRequest::new(trigger, delivery, key, AgentInput::text(text))
}

fn start_with(
    env: &TestEnv,
    config: RuntimeConfig,
    provider: Arc<dyn ModelProvider>,
    hooks: RuntimeHooks,
    options: SessionOptions,
) -> RuntimeSession {
    let model = config
        .model
        .clone()
        .unwrap_or_else(|| "gpt-4o-mini".to_string());
    let resolved = env.resolved(&config, &model);
    RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        options,
        hooks,
    )
    .unwrap()
}

fn empty_provider() -> Arc<dyn ModelProvider> {
    Arc::new(ScriptedProvider::new(Vec::new()))
}

fn optioned(env: &TestEnv) -> SessionOptions {
    env.options().with_config_dir(env.config_dir.clone())
}

#[tokio::test]
async fn settled_dispatch_admits_continuation_and_wake_turn_uses_saved_trigger() {
    let env = TestEnv::new();
    let settled = Arc::new(RecordingSettled::returning(request(
        "extension-wake",
        InputDelivery::StartIfIdle,
        "settled-1",
        "continue from extension",
    )));
    let setup = settled.clone();
    let snapshot = snapshot_with_extension("fake-ext", 1, move |api| {
        api.on_settled(setup).unwrap();
    });
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("woken"),
    )]]));
    let factory = Arc::new(RecordingFactory::new(snapshot));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        provider.clone(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_factory(factory),
    );
    let admitted = session
        .dispatch_settled("extension:fake-ext", None, None)
        .await
        .unwrap();
    assert_eq!(admitted, 1);
    assert_eq!(settled.seen.lock().unwrap().as_slice(), ["agent_settled"]);
    assert_eq!(session.background_work_summary().queued, 1);
    let wake_inputs = session.take_extension_wake_inputs();
    assert_eq!(wake_inputs.len(), 1);
    assert!(!wake_inputs[0].queue_only);
    assert_eq!(
        wake_inputs[0].input.to_user_message().content,
        vec![ContentBlock::text("continue from extension")]
    );
    assert_eq!(session.background_work_summary().queued, 0);

    let input = wake_inputs[0].input.clone();
    let reason = session
        .run_wake_turn(input, loom_core::CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, loom_core::AgentEndReason::Completed);
    assert_eq!(
        session.extension_runtime().last_trigger(),
        "extension:fake-ext"
    );
    let requests = provider.requests();
    assert_eq!(requests.len(), 1);
    let user_messages: Vec<_> = requests[0]
        .messages
        .iter()
        .filter(|message| message.role == Role::User)
        .collect();
    assert_eq!(user_messages.len(), 1);
    assert_eq!(
        user_messages[0].content,
        vec![ContentBlock::text("continue from extension")]
    );
    let projected = session.project().unwrap();
    assert_eq!(projected.len(), 2);
    assert_eq!(projected[0].role, Role::User);
    assert_eq!(projected[1].role, Role::Assistant);
    let log = session.load_session().unwrap();
    let extension_inputs = log
        .entries
        .iter()
        .filter(|entry| matches!(entry.kind, EntryKind::ExtensionInput { .. }))
        .count();
    assert_eq!(extension_inputs, 1);
}

#[test]
fn extension_input_admission_enforces_queue_duplicate_and_refusal_rules() {
    let env = TestEnv::new();
    let factory = Arc::new(RecordingFactory::new(snapshot_with_extension(
        "fake-ext",
        1,
        |_| {},
    )));
    let session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_factory(factory),
    );
    let runtime = session.extension_runtime();
    let generation = Generation::new(1);

    let invalid = runtime.admit_request(
        "fake-ext",
        generation,
        request("user", InputDelivery::StartIfIdle, " ", "x"),
    );
    assert_eq!(invalid.outcome, InputOutcome::Refused);
    assert_eq!(invalid.reason, Some(InputRefusal::InvalidInput));

    runtime.set_plan_mode(true);
    let plan = runtime.admit_request(
        "fake-ext",
        generation,
        request("user", InputDelivery::StartIfIdle, "plan-1", "x"),
    );
    assert_eq!(plan.outcome, InputOutcome::Refused);
    assert_eq!(
        plan.reason,
        Some(InputRefusal::Host {
            code: "plan_mode".to_string(),
            message: "plan mode blocks extension input".to_string(),
        })
    );
    runtime.set_plan_mode(false);

    let steer = runtime.admit_request(
        "fake-ext",
        generation,
        request("user", InputDelivery::Steer, "steer-1", "steer"),
    );
    assert_eq!(steer.outcome, InputOutcome::Refused);
    assert_eq!(steer.reason, Some(InputRefusal::NoActiveTurn));

    let queued = runtime.admit_request(
        "fake-ext",
        generation,
        request("user", InputDelivery::Queue, "queue-1", "queued"),
    );
    assert_eq!(queued.outcome, InputOutcome::Queued);
    assert!(queued.wake);
    let wake_inputs = session.take_extension_wake_inputs();
    assert_eq!(wake_inputs.len(), 1);
    assert!(wake_inputs[0].queue_only);

    let duplicate = runtime.admit_request(
        "fake-ext",
        generation,
        request("user", InputDelivery::StartIfIdle, "queue-1", "queued"),
    );
    assert_eq!(duplicate.reason, Some(InputRefusal::Duplicate));

    let started = runtime.admit_request(
        "fake-ext",
        generation,
        request("user", InputDelivery::StartIfIdle, "wake-1", "wake"),
    );
    assert_eq!(started.outcome, InputOutcome::Started);
    assert!(started.wake);
    let duplicate_wake = runtime.admit_request(
        "fake-ext",
        generation,
        request("user", InputDelivery::StartIfIdle, "wake-1", "wake"),
    );
    assert_eq!(duplicate_wake.reason, Some(InputRefusal::Duplicate));
    runtime.set_background_source(Some(Arc::new(|| BackgroundWorkSummary {
        active: 1,
        queued: 0,
    })));
    let background = runtime.admit_request(
        "fake-ext",
        generation,
        request("user", InputDelivery::StartIfIdle, "wake-2", "more"),
    );
    assert_eq!(background.outcome, InputOutcome::Refused);
    assert_eq!(background.reason, Some(InputRefusal::BackgroundWork));
    runtime.set_background_source(None);

    runtime.set_shutdown();
    let cancelled = runtime.admit_request(
        "fake-ext",
        generation,
        request("user", InputDelivery::StartIfIdle, "after-1", "x"),
    );
    assert_eq!(cancelled.outcome, InputOutcome::Refused);
    assert_eq!(cancelled.reason, Some(InputRefusal::Cancelled));
}

#[tokio::test]
async fn session_mutations_await_handlers_and_fail_closed_on_veto() {
    let env = TestEnv::new();
    let mutation = Arc::new(RecordingMutation::continuing().with_delay(5));
    let setup = mutation.clone();
    let snapshot = snapshot_with_extension("fake-ext", 1, move |api| {
        api.on_session_mutation(setup).unwrap();
    });
    let factory = Arc::new(RecordingFactory::new(snapshot));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_factory(factory),
    );
    let session_id = session.session_id().to_string();
    let first = env
        .store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("one"),
            },
        )
        .unwrap();
    let _second = env
        .store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::assistant_text("two"),
            },
        )
        .unwrap();
    session.switch_leaf(&first.id, false).await.unwrap();
    assert!(mutation.mutations.lock().unwrap().iter().any(|entry| {
        matches!(entry, SessionMutation::Tree { target_entry_id } if target_entry_id == &first.id)
    }));

    let vetoed = Arc::new(RecordingMutation::vetoing("not now").with_delay(5));
    let setup = vetoed.clone();
    let snapshot = snapshot_with_extension("fake-ext", 1, move |api| {
        api.on_session_mutation(setup).unwrap();
    });
    let factory = Arc::new(RecordingFactory::new(snapshot));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_factory(factory),
    );
    let session_id = session.session_id().to_string();
    let first = env
        .store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("one"),
            },
        )
        .unwrap();
    let second = env
        .store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::assistant_text("two"),
            },
        )
        .unwrap();
    let leaf_before = session.load_session().unwrap().leaf;
    let tree_error = session.switch_leaf(&first.id, false).await.unwrap_err();
    assert_eq!(tree_error.kind, ErrorKind::InvalidRequest);
    assert!(error_contains(
        &tree_error,
        "vetoed by extension `fake-ext`"
    ));
    assert!(error_contains(&tree_error, "not now"));
    assert_eq!(session.load_session().unwrap().leaf, leaf_before);

    let fork_error = session.fork(&second.id).await.unwrap_err();
    assert_eq!(fork_error.kind, ErrorKind::InvalidRequest);
    assert!(error_contains(
        &fork_error,
        "vetoed by extension `fake-ext`"
    ));
    assert!(
        vetoed
            .mutations
            .lock()
            .unwrap()
            .iter()
            .any(|entry| matches!(entry, SessionMutation::Fork { from_entry_id } if from_entry_id == &second.id))
    );

    let target = env.store.create().unwrap().id;
    let switch_error = session.switch_session(&target).await.unwrap_err();
    assert!(error_contains(
        &switch_error,
        "vetoed by extension `fake-ext`"
    ));
    assert_eq!(session.session_id(), session_id);
    assert!(
        vetoed
            .mutations
            .lock()
            .unwrap()
            .iter()
            .any(|entry| matches!(entry, SessionMutation::Switch { target_entry_id } if target_entry_id == &target))
    );
}

#[tokio::test]
async fn bus_and_cache_sinks_are_wired_by_default_and_generation_aware() {
    let env = TestEnv::new();
    let handler = Arc::new(RecordingBusHandler::default());
    let setup = handler.clone();
    let snapshot1 = snapshot_with_extension("fake-ext", 1, move |api| {
        api.subscribe_bus("demo/topic", setup).unwrap();
    });
    let factory = Arc::new(RecordingFactory::new(snapshot1));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_factory(factory.clone()),
    );
    let captured = factory.captured();
    let request = &captured[0];
    assert!(request.has_entry_sink);
    assert!(request.has_model_catalog);
    assert!(request.bus_sink.is_some());
    assert!(request.cache_sink.is_some());
    let cache = request.cache_sink.clone().unwrap();
    cache
        .cache_set("fake-ext", "key", &json!({"v": 1}))
        .unwrap();
    assert_eq!(
        cache.cache_get("fake-ext", "key").unwrap(),
        Some(json!({"v": 1}))
    );
    let cache_file = env
        .workspace
        .join(".host-state/cache/extensions/fake-ext/key.json");
    assert!(cache_file.is_file(), "cache rooted under session state dir");

    let bus = request.bus_sink.clone().unwrap();
    bus.publish(
        "fake-ext",
        Generation::new(1),
        "demo/topic",
        json!({"n": 1}),
        None,
    )
    .await
    .unwrap();
    bus.publish(
        "fake-ext",
        Generation::new(1),
        "demo/topic",
        json!({"n": 2}),
        None,
    )
    .await
    .unwrap();
    wait_for_entries(&handler, 2).await;
    assert_eq!(
        handler.entries.lock().unwrap().as_slice(),
        &[
            ("demo/topic".to_string(), json!({"n": 1})),
            ("demo/topic".to_string(), json!({"n": 2}))
        ]
    );

    let host = factory.hosts()[0].clone();
    let snapshot2 = snapshot_with_extension("fake-ext", 2, |_| {});
    host.set_next_snapshot(snapshot2);
    host.mark_changed();
    assert!(session.reload_extensions());
    bus.publish(
        "fake-ext",
        Generation::new(1),
        "demo/topic",
        json!({"n": 99}),
        None,
    )
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(30)).await;
    assert_eq!(
        handler.entries.lock().unwrap().len(),
        2,
        "stale generation dropped"
    );
}

async fn wait_for_entries(handler: &RecordingBusHandler, expected: usize) {
    for _ in 0..200 {
        if handler.entries.lock().unwrap().len() >= expected {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    panic!(
        "timed out waiting for {expected} bus entries, saw {:?}",
        handler.entries.lock().unwrap()
    );
}
