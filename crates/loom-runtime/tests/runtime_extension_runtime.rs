mod extension_support;
mod session_support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use loom_core::{AgentInput, ContentBlock, ErrorKind, Message, ModelEvent, ModelProvider, Role};
use loom_ext::abi::{
    BackgroundWorkSummary, BusService, InputAdmissionPredicate, InputDelivery, InputOutcome,
    InputRefusal, InputRequest, LifecycleEvent, SERVICE_BUS, SERVICE_CACHE,
    SERVICE_INPUT_ADMISSION, SessionMutation, SessionStartReason, TransientRefusal,
};
use loom_ext_host::InMemoryExtensionSource;
use loom_runtime::{RuntimeConfig, RuntimeHooks, RuntimeSession, SessionOptions};
use loom_session::{EntryKind, SessionStore};
use loom_testing::ScriptedProvider;
use serde_json::{Value, json};

use extension_support::{
    RecordingAdapter, RecordingMutation, RecordingSource, TestExt, error_contains, invoke_service,
    spec_for_ext, spec_with,
};
use session_support::{TestEnv, bypass_config};

fn request(trigger: &str, delivery: InputDelivery, key: &str, text: &str) -> InputRequest {
    InputRequest::new(trigger, delivery, key, AgentInput::text(text))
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

struct FlagPredicate {
    blocked: Arc<std::sync::atomic::AtomicBool>,
}

impl InputAdmissionPredicate for FlagPredicate {
    fn check(
        &self,
        _scope: &loom_ext::abi::AbiExecutionScope,
        _request: &InputRequest,
    ) -> Result<(), InputRefusal> {
        if self.blocked.load(std::sync::atomic::Ordering::SeqCst) {
            Err(InputRefusal::Transient(TransientRefusal::Host {
                code: "host_blocked".to_string(),
                message: "host predicate blocks extension input".to_string(),
            }))
        } else {
            Ok(())
        }
    }
}

#[tokio::test]
async fn settled_dispatch_admits_continuation_and_wake_turn_uses_saved_trigger() {
    let env = TestEnv::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_clone = seen.clone();
    let ext = Arc::new(TestExt::new("fake-ext").with_lifecycle(
        move |event, scope, generation, router| {
            let seen = seen_clone.clone();
            async move {
                if matches!(event, LifecycleEvent::AgentSettled { .. }) {
                    seen.lock().unwrap().push("agent_settled".to_string());
                    let req = request(
                        "extension-wake",
                        InputDelivery::StartIfIdle,
                        "settled-1",
                        "continue from extension",
                    );
                    router
                        .invoke(loom_ext::abi::ServiceCall {
                            extension_id: "fake-ext".to_string(),
                            generation,
                            scope,
                            cancel: loom_core::CancellationToken::new(),
                            service: SERVICE_INPUT_ADMISSION.to_string(),
                            method: "request_input".to_string(),
                            params: serde_json::to_value(&req).unwrap(),
                            lease: None,
                        })
                        .await
                        .map_err(|err| err.to_loom_error())?;
                }
                Ok(())
            }
        },
    ));
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("woken"),
    )]]));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        provider.clone(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_spec(spec_for_ext(ext)),
    );
    let admitted = session
        .dispatch_settled("extension:fake-ext", None, None)
        .await
        .unwrap();
    assert_eq!(admitted, 1);
    assert_eq!(seen.lock().unwrap().as_slice(), ["agent_settled"]);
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
    assert_eq!(session.last_trigger(), "extension:fake-ext");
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
        vec![ContentBlock::text(
            "[context-item source=\"extension:fake-ext\" trust=\"untrusted\" kind=\"extension_input\"]\n\
             continue from extension\n\
             [/context-item]"
        )]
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

#[tokio::test]
async fn extension_input_admission_enforces_queue_duplicate_and_refusal_rules() {
    let env = TestEnv::new();
    let blocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let ext = Arc::new(TestExt::new("fake-ext"));
    let spec = spec_for_ext(ext).with_predicate(Arc::new(FlagPredicate {
        blocked: blocked.clone(),
    }));
    let session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_spec(spec),
    );
    let controller = session
        .extension_controller()
        .expect("extension controller")
        .clone();
    let scope = session.main_scope();

    let call = |req: InputRequest| {
        let controller = controller.clone();
        let scope = scope.clone();
        async move {
            let value = invoke_service(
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
            serde_json::from_value::<InputOutcome>(value).unwrap()
        }
    };

    let invalid = invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope.clone(),
        SERVICE_INPUT_ADMISSION,
        "request_input",
        serde_json::to_value(request("user", InputDelivery::StartIfIdle, " ", "x")).unwrap(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(invalid, loom_ext::abi::ServiceError::InvalidParams(_)),
        "blank idempotency_key must fail with InvalidParams, got {invalid:?}"
    );

    blocked.store(true, std::sync::atomic::Ordering::SeqCst);
    let plan = call(request("user", InputDelivery::StartIfIdle, "plan-1", "x")).await;
    assert_eq!(
        plan,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::Host {
            code: "host_blocked".to_string(),
            message: "host predicate blocks extension input".to_string(),
        }))
    );
    blocked.store(false, std::sync::atomic::Ordering::SeqCst);

    let steer = call(request("user", InputDelivery::Steer, "steer-1", "steer")).await;
    assert_eq!(
        steer,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::NoActiveTurn))
    );

    let queued = call(request("user", InputDelivery::Queue, "queue-1", "queued")).await;
    assert_eq!(
        queued,
        InputOutcome::Admitted {
            delivery: InputDelivery::Queue
        }
    );
    let wake_inputs = session.take_extension_wake_inputs();
    assert_eq!(wake_inputs.len(), 1);
    assert!(wake_inputs[0].queue_only);

    let duplicate = call(request(
        "user",
        InputDelivery::StartIfIdle,
        "queue-1",
        "queued",
    ))
    .await;
    // `DefaultInputAdmissionService` replays the terminal receipt for a known
    // idempotency key rather than admitting a second entry.
    assert_eq!(
        duplicate,
        InputOutcome::Admitted {
            delivery: InputDelivery::Queue
        }
    );
    assert!(session.take_extension_wake_inputs().is_empty());

    let started = call(request(
        "user",
        InputDelivery::StartIfIdle,
        "wake-1",
        "wake",
    ))
    .await;
    assert_eq!(
        started,
        InputOutcome::Admitted {
            delivery: InputDelivery::StartIfIdle
        }
    );
    let duplicate_wake = call(request(
        "user",
        InputDelivery::StartIfIdle,
        "wake-1",
        "wake",
    ))
    .await;
    assert_eq!(
        duplicate_wake,
        InputOutcome::Admitted {
            delivery: InputDelivery::StartIfIdle
        }
    );

    controller
        .admitter
        .set_background_source(Some(Arc::new(|| BackgroundWorkSummary {
            active: 1,
            queued: 0,
        })));
    let background = call(request(
        "user",
        InputDelivery::StartIfIdle,
        "wake-2",
        "more",
    ))
    .await;
    assert_eq!(
        background,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::BackgroundWork))
    );
    controller.admitter.set_background_source(None);
}

#[tokio::test]
async fn session_mutations_await_handlers_and_fail_closed_on_veto() {
    let env = TestEnv::new();
    let mutation = Arc::new(RecordingMutation::continuing().with_delay(5));
    let ext = Arc::new(TestExt::new("fake-ext").with_session_mutation(mutation.clone()));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_spec(spec_for_ext(ext)),
    );
    let session_id = session.session_id().to_string();
    let session_store = session.store();
    let first = session_store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("one"),
            },
        )
        .unwrap();
    let _second = session_store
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
    let ext = Arc::new(TestExt::new("fake-ext").with_session_mutation(vetoed.clone()));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_spec(spec_for_ext(ext)),
    );
    let session_id = session.session_id().to_string();
    let session_store = session.store();
    let first = session_store
        .append(
            &session_id,
            EntryKind::Message {
                message: Message::user("one"),
            },
        )
        .unwrap();
    let second = session_store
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
    assert!(
        error_contains(
            &tree_error,
            "session mutation vetoed by extension `fake-ext`"
        ),
        "{tree_error}"
    );
    assert!(error_contains(&tree_error, "not now"));
    assert_eq!(session.load_session().unwrap().leaf, leaf_before);

    let fork_error = session.fork(&second.id).await.unwrap_err();
    assert_eq!(fork_error.kind, ErrorKind::InvalidRequest);
    assert!(error_contains(
        &fork_error,
        "session mutation vetoed by extension `fake-ext`"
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
        "session mutation vetoed by extension `fake-ext`"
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
async fn bus_and_cache_services_are_wired_by_default_and_generation_aware() {
    let env = TestEnv::new();
    let entries: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let entries_clone = entries.clone();
    let mut bus_caps = extension_support::all_service_caps();
    bus_caps.push("event:publish".to_string());
    let ext = Arc::new(
        TestExt::new("fake-ext")
            .with_requires(bus_caps)
            .with_bus_topic("demo/topic")
            .with_bus_handler(move |envelope, _router| {
                let entries = entries_clone.clone();
                async move {
                    entries
                        .lock()
                        .unwrap()
                        .push((envelope.topic, envelope.payload));
                    Ok(())
                }
            }),
    );
    let adapter = Arc::new(RecordingAdapter::new(vec![ext.clone()]));
    let source = Arc::new(RecordingSource::new(adapter.specs()));
    let mut session = start_with(
        &env,
        bypass_config("gpt-4o-mini"),
        empty_provider(),
        RuntimeHooks::new(),
        optioned(&env).with_extension_host_spec(
            spec_with(adapter.clone(), source.clone()).with_capability("event:publish"),
        ),
    );
    let controller = session
        .extension_controller()
        .expect("extension controller")
        .clone();
    let scope = session.main_scope();

    invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope.clone(),
        SERVICE_CACHE,
        "set",
        json!({ "key": "key", "value": { "v": 1 } }),
    )
    .await
    .unwrap();
    let got = invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope.clone(),
        SERVICE_CACHE,
        "get",
        json!({ "key": "key" }),
    )
    .await
    .unwrap();
    assert_eq!(got["value"], json!({ "v": 1 }));
    let cache_dir = env.workspace.join(".host-state/cache");
    assert!(cache_dir.is_dir(), "cache rooted under session state dir");

    invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope.clone(),
        SERVICE_BUS,
        "publish",
        json!({ "topic": "demo/topic", "payload": { "n": 1 } }),
    )
    .await
    .unwrap();
    invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope.clone(),
        SERVICE_BUS,
        "publish",
        json!({ "topic": "demo/topic", "payload": { "n": 2 } }),
    )
    .await
    .unwrap();
    controller
        .bus
        .drain(1, Duration::from_secs(2))
        .await
        .unwrap();
    assert_eq!(
        entries.lock().unwrap().as_slice(),
        &[
            ("demo/topic".to_string(), json!({"n": 1})),
            ("demo/topic".to_string(), json!({"n": 2}))
        ]
    );

    let reload_source = InMemoryExtensionSource::new(adapter.specs());
    controller
        .host
        .reload(&reload_source, scope.clone(), SessionStartReason::Reload)
        .await
        .unwrap();
    let err = invoke_service(
        &controller.host,
        "fake-ext",
        1,
        scope,
        SERVICE_BUS,
        "publish",
        json!({ "topic": "demo/topic", "payload": { "n": 99 } }),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(err, loom_ext::abi::ServiceError::StaleGeneration { .. }),
        "stale generation must fail closed: {err:?}"
    );
    let _ = session.reload_extensions();
    assert_eq!(
        entries.lock().unwrap().len(),
        2,
        "stale generation publish must not be delivered"
    );
}
