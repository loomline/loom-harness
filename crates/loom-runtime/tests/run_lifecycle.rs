mod session_support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{
    AgentEndReason, AgentInput, CancellationToken, ContentBlock, Hook, LoomError, Message,
    ModelEvent, ModelSelectionAction, ModelSelectionContext, Role,
};
use loom_ext::abi::{
    AbiExecutionScope, InputDelivery, InputOutcome, InputRefusal, InputRequest, InputVisibility,
    TransientRefusal,
};
use loom_ext_host::{DefaultInputAdmissionService, ExtensionRuntimeSettings, InputAdmitter};
use loom_runtime::extensions::RuntimeInputAdmitter;
use loom_runtime::{RuntimeHooks, RuntimeSession};
use loom_session::SessionStore;
use loom_testing::ScriptedProvider;
use session_support::{TestEnv, custom_provider_config};

struct SwitchModelOnceHook {
    armed: Arc<AtomicBool>,
    switched: AtomicBool,
    target_model: String,
    before_switch: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[async_trait]
impl Hook for SwitchModelOnceHook {
    fn has_model_selection_hook(&self, thinking: bool) -> bool {
        !thinking
    }

    async fn model_select(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        _selection: &mut ModelSelectionContext,
    ) -> Result<ModelSelectionAction, LoomError> {
        if self.armed.load(Ordering::SeqCst) && !self.switched.swap(true, Ordering::SeqCst) {
            if let Some(cb) = &self.before_switch {
                cb();
            }
            return Ok(ModelSelectionAction::Replace {
                provider: None,
                model: Some(self.target_model.clone()),
                params: None,
            });
        }
        Ok(ModelSelectionAction::Continue)
    }
}

#[tokio::test]
async fn abort_active_turn_returns_false_when_idle_without_extensions() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("first"),
    )]]));
    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());
    let resolved = env.resolved(&config, "model-a");
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider),
        env.options().without_extensions(),
        RuntimeHooks::new(),
    )
    .unwrap();
    assert!(!session.abort_active_turn(), "no active turn yet");
}

#[tokio::test]
async fn steer_handle_survives_in_turn_rebuild_agent() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let mut config = custom_provider_config("openai", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());
    let resolved = env.resolved(&config, "model-a");
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new(),
    )
    .unwrap();

    // Obtain the steer handle BEFORE `switch_model` / `rebuild_agent()`.
    let handle = session.steering_handle();
    session.switch_model("model-b").unwrap();
    assert!(handle.steer("steered before rebuild completed"));

    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].model, "model-b");
    let last_user = requests[1].messages.last().unwrap();
    assert_eq!(last_user.role, Role::User);
    assert_eq!(
        last_user.content,
        vec![ContentBlock::text("steered before rebuild completed")]
    );
    let projected = session.project().unwrap();
    assert_eq!(
        projected
            .iter()
            .filter(|message| message.role == Role::User)
            .count(),
        2
    );
}

#[tokio::test]
async fn steer_handle_survives_in_turn_model_selection_rebuild() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("first"))],
        vec![ModelEvent::Message(Message::assistant_text("second"))],
    ]));
    let mut config = custom_provider_config("openai", "anthropic", &["model-a", "model-b"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());
    let resolved = env.resolved(&config, "model-a");

    // Share a slot so the `select_model` hook can enqueue a steer on the handle
    // obtained before `run_turn()` right before `apply_runtime_model_selection()`
    // calls `rebuild_agent()`.
    let hook_handle_slot: Arc<std::sync::Mutex<Option<loom_runtime::SteerHandle>>> =
        Arc::new(std::sync::Mutex::new(None));
    let hook_slot_clone = hook_handle_slot.clone();
    let armed = Arc::new(AtomicBool::new(false));
    let mut hooks = RuntimeHooks::new();
    hooks.hooks.add(Arc::new(SwitchModelOnceHook {
        armed: armed.clone(),
        switched: AtomicBool::new(false),
        target_model: "model-b".to_string(),
        before_switch: Some(Arc::new(move || {
            let handle = hook_slot_clone.lock().unwrap().clone().unwrap();
            assert!(handle.steer("steered before select_model rebuild"));
        })),
    }));

    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options().without_extensions(),
        hooks,
    )
    .unwrap();
    *hook_handle_slot.lock().unwrap() = Some(session.steering_handle());
    armed.store(true, Ordering::SeqCst);

    let reason = tokio::time::timeout(
        Duration::from_secs(5),
        session.run_turn("start", CancellationToken::new(), &mut |_| {}),
    )
    .await
    .expect("turn must finish")
    .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);
    let requests = provider.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].model, "model-b");
    assert_eq!(
        requests[1].messages.last().unwrap().content,
        vec![ContentBlock::text("steered before select_model rebuild")]
    );
}

#[tokio::test]
async fn admitter_checks_local_pending_flag() {
    let env = TestEnv::new();
    let session = env.store.create().unwrap();
    let admission = Arc::new(DefaultInputAdmissionService::new());
    let admitter = RuntimeInputAdmitter::new(
        env.store.clone(),
        ExtensionRuntimeSettings::default(),
        admission,
    );
    admitter.set_local_user_pending(true);
    let scope = AbiExecutionScope::root(session.id.clone());
    let outcome = admitter
        .admit(
            &scope,
            "ext-a",
            &InputRequest {
                input: AgentInput::text("wake"),
                delivery: InputDelivery::Queue,
                visibility: InputVisibility::User,
                trigger: "timer".to_string(),
                idempotency_key: "key-1".to_string(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::PendingUserInput))
    );
}

#[tokio::test]
async fn extension_steer_against_closed_handle_refuses_without_persisting() {
    let env = TestEnv::new();
    let session = env.store.create().unwrap();
    let admission = Arc::new(DefaultInputAdmissionService::new());
    let admitter = RuntimeInputAdmitter::new(
        env.store.clone(),
        ExtensionRuntimeSettings::default(),
        admission,
    );
    let router = loom_runtime::session::SteerRouter::new(None);
    router.close_and_stash();
    let closed_handle = router.handle();
    let mut builder_ran = false;
    let direct: Result<Option<()>, ()> = closed_handle.try_steer_extension_with(|| {
        builder_ran = true;
        Ok((AgentInput::text("ghost"), ()))
    });
    assert_eq!(direct, Ok(None));
    assert!(
        !builder_ran,
        "closed router must not invoke persist closure"
    );

    admitter.begin_turn(&session.id, None);
    admitter.set_steerable(&session.id, true);
    admitter.set_steer_target(&session.id, Some(closed_handle));
    let scope = AbiExecutionScope::root(session.id.clone());
    let outcome = admitter
        .admit(
            &scope,
            "ext-a",
            &InputRequest {
                input: AgentInput::text("late extension steer"),
                delivery: InputDelivery::Steer,
                visibility: InputVisibility::User,
                trigger: "timer".to_string(),
                idempotency_key: "key-closed".to_string(),
            },
        )
        .await
        .unwrap();
    assert_eq!(
        outcome,
        InputOutcome::Refused(InputRefusal::Transient(TransientRefusal::TurnNotSteerable))
    );
    assert!(
        env.store.entries(&session.id).unwrap().is_empty(),
        "refused extension steer must not leave a ghost entry in the store"
    );
}

#[tokio::test]
async fn runtime_backend_turn_two_accepts_and_delivers_steer_after_turn_one() {
    use loom_app_server::SessionBackend;

    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("t1"))],
        vec![ModelEvent::Message(Message::assistant_text("t2-first"))],
        vec![ModelEvent::Message(Message::assistant_text("t2-steered"))],
    ]));
    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());
    let resolved = env.resolved(&config, "model-a");
    let session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options().without_extensions(),
        RuntimeHooks::new(),
    )
    .unwrap();
    let mut backend = loom_runtime::RuntimeSessionBackend::new(session);

    // Turn 1 completes, leaving `steer_router` in `Closed` mode.
    let steer1 = backend.prepare_turn_steering();
    let r1 = backend
        .run_turn(
            AgentInput::text("turn one"),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(r1, AgentEndReason::Completed);
    assert!(!steer1.steer(AgentInput::text("stale after t1")));

    // Turn 2 calls `prepare_turn_steering()` BEFORE `run_turn()`, matching
    // `loom-app-server`'s `run_turn_task`. The steer must be accepted and
    // delivered on Turn 2 instead of rejected by Turn 1's `Closed` state.
    let steer2 = backend.prepare_turn_steering();
    assert!(
        steer2.steer(AgentInput::text("turn two steer")),
        "Turn 2 steering handle must accept steers after prepare_turn_steering"
    );
    let r2 = backend
        .run_turn(
            AgentInput::text("turn two"),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(r2, AgentEndReason::Completed);

    let requests = provider.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[2].messages.last().unwrap().content,
        vec![ContentBlock::text("turn two steer")]
    );
}

struct PrefixInputHook;

#[async_trait]
impl Hook for PrefixInputHook {
    async fn transform_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        for block in &mut input.content {
            if let ContentBlock::Text { text } = block {
                *text = format!("[tx:{text}]");
            }
        }
        Ok(())
    }
}

#[tokio::test]
async fn multi_steer_cancel_mid_delivery_requeues_remaining_steer_without_double_transform() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("t1"))],
        vec![ModelEvent::Message(Message::assistant_text("t2"))],
    ]));
    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());
    let resolved = env.resolved(&config, "model-a");
    let mut hooks = RuntimeHooks::new();
    hooks.hooks.add(Arc::new(PrefixInputHook));
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options().without_extensions(),
        hooks,
    )
    .unwrap();

    let steer = session.prepare_turn_steering();
    assert!(steer.steer("first"));
    assert!(steer.steer("second"));

    let cancel = CancellationToken::new();
    let cancel_in_cb = cancel.clone();
    let mut saw_turn_two = false;
    let reason = session
        .run_turn("start", cancel, &mut |event| match event {
            loom_core::AgentEvent::TurnStart { turn: 2 } => saw_turn_two = true,
            loom_core::AgentEvent::MessageEnd { message }
                if saw_turn_two && *message == Message::user("[tx:first]") =>
            {
                cancel_in_cb.cancel();
            }
            _ => {}
        })
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Cancelled);

    let undelivered = session.drain_undelivered_steers();
    assert_eq!(
        undelivered,
        vec![AgentInput::text("second")],
        "undelivered second steer must be raw pre-transform input in FIFO order"
    );

    let projected_after_cancel: Vec<String> = session
        .project()
        .unwrap()
        .into_iter()
        .filter(|m| m.role == Role::User)
        .map(|m| {
            m.content
                .into_iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(
        projected_after_cancel,
        vec!["[tx:start]", "[tx:first]"],
        "s1 must be persisted once and s2 must not be persisted before delivery"
    );

    let next_reason = session
        .run_turn(
            undelivered[0].clone(),
            CancellationToken::new(),
            &mut |_| {},
        )
        .await
        .unwrap();
    assert_eq!(next_reason, AgentEndReason::Completed);

    let projected_final: Vec<String> = session
        .project()
        .unwrap()
        .into_iter()
        .filter(|m| m.role == Role::User)
        .map(|m| {
            m.content
                .into_iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(
        projected_final,
        vec!["[tx:start]", "[tx:first]", "[tx:second]"],
        "re-queued s2 must be transformed once and delivered without duplicating s1"
    );
}

struct ClaimOrEmptyAndTransformHook;

#[async_trait]
impl Hook for ClaimOrEmptyAndTransformHook {
    async fn transform_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &mut AgentInput,
    ) -> Result<(), LoomError> {
        let joined = input
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        if joined == "drop-me" {
            input.content.clear();
            return Ok(());
        }
        for block in &mut input.content {
            if let ContentBlock::Text { text } = block {
                *text = format!("tx:{text}");
            }
        }
        Ok(())
    }

    async fn claim_input(
        &self,
        _ctx: &loom_core::ReadonlyContext,
        input: &AgentInput,
    ) -> Result<Option<loom_core::InputClaimed>, LoomError> {
        let joined = input
            .content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        if joined == "tx:ping" || joined == "tx:claim-user" {
            return Ok(Some(loom_core::InputClaimed { message: None }));
        }
        Ok(None)
    }
}

#[tokio::test]
async fn claimed_and_emptied_steers_prune_router_in_flight_and_preserve_origin_and_pending_flag() {
    let env = TestEnv::new();
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("t1"))],
        vec![ModelEvent::Message(Message::assistant_text("t2"))],
        vec![ModelEvent::Message(Message::assistant_text("t3"))],
    ]));
    let mut config = custom_provider_config("openai", "anthropic", &["model-a"]);
    config.model = Some("model-a".to_string());
    config.permission_mode = Some("bypass".to_string());
    let resolved = env.resolved(&config, "model-a");
    let mut hooks = RuntimeHooks::new();
    hooks.hooks.add(Arc::new(ClaimOrEmptyAndTransformHook));
    let mut session = RuntimeSession::new(
        env.paths(),
        config,
        resolved,
        Some(provider.clone()),
        env.options().without_extensions(),
        hooks,
    )
    .unwrap();

    // Case 1: Extension steer "ping" (claimed by claim_input) + emptied steer
    // "drop-me" followed by a transformed User steer "real-user". The User
    // steer must NOT be misattributed to the orphaned Extension entry.
    let steer = session.prepare_turn_steering();
    assert!(steer.steer_extension("ping"));
    assert!(steer.steer("drop-me"));
    assert!(steer.steer("real-user"));

    let reason = session
        .run_turn("start", CancellationToken::new(), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(reason, AgentEndReason::Completed);

    let persisted_users: Vec<String> = session
        .project()
        .unwrap()
        .into_iter()
        .filter(|m| m.role == Role::User)
        .map(|m| {
            m.content
                .into_iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("")
        })
        .collect();
    assert_eq!(
        persisted_users,
        vec!["tx:start", "tx:real-user"],
        "transformed User steer after claimed Extension steer must persist as User"
    );

    // Case 2: Claimed User steer clears pending_flag immediately on turn 2
    // before the model call completes, and a claimed Extension "ping" does NOT
    // consume a subsequent cancelled User "ping".
    let pending_flag = Arc::new(AtomicBool::new(false));
    let router = loom_runtime::session::SteerRouter::new(Some(pending_flag.clone()));
    let provider2 = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("a1"))],
        vec![ModelEvent::Message(Message::assistant_text("a2"))],
    ]));
    let mut core_hooks = loom_core::HookRegistry::new();
    core_hooks.add(Arc::new(ClaimOrEmptyAndTransformHook));
    let agent = loom_core::Agent::builder(provider2, "m")
        .hooks(core_hooks)
        .build();
    let cancel = CancellationToken::new();
    let (mut run, core_steer) = agent.start(vec![], "go", cancel.clone()).unwrap();
    router.attach(core_steer);
    assert!(router.steer_with_origin(
        AgentInput::text("claim-user"),
        loom_runtime::session::SteerOrigin::User
    ));
    assert!(pending_flag.load(Ordering::SeqCst));
    let mut saw_t2_assistant_start = false;
    while let Some(ev) = futures::StreamExt::next(&mut run).await {
        if matches!(&ev, loom_core::AgentEvent::TurnStart { turn: 2 }) {
            router.sync_from_core();
        }
        if matches!(&ev, loom_core::AgentEvent::MessageStart { message } if message.role == Role::Assistant)
            && !saw_t2_assistant_start
        {
            // Turn 1 assistant start still has pending_flag true; turn 2 clears it.
            saw_t2_assistant_start = true;
        } else if matches!(&ev, loom_core::AgentEvent::MessageStart { message } if message.role == Role::Assistant)
        {
            router.sync_from_core();
            assert!(
                !pending_flag.load(Ordering::SeqCst),
                "claimed user steer must clear pending_flag before turn 2 model call"
            );
        }
    }
    router.close_and_stash();
    assert!(!pending_flag.load(Ordering::SeqCst));

    // Case 3: Claimed Extension steer "ping" followed by a cancelled User steer
    // with the identical text "ping" must preserve the User steer in
    // undelivered instead of dropping it against the orphaned Extension entry.
    struct ClaimFirstPingThenCancelHook {
        calls: std::sync::atomic::AtomicUsize,
        cancel: CancellationToken,
    }
    #[async_trait]
    impl Hook for ClaimFirstPingThenCancelHook {
        async fn claim_input(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            input: &AgentInput,
        ) -> Result<Option<loom_core::InputClaimed>, LoomError> {
            let text = input
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            if text == "ping" {
                let n = self.calls.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    // Claim the Extension "ping", then cancel before the User "ping".
                    self.cancel.cancel();
                    return Ok(Some(loom_core::InputClaimed { message: None }));
                }
            }
            Ok(None)
        }
    }

    let router3 = loom_runtime::session::SteerRouter::new(None);
    let cancel3 = CancellationToken::new();
    let mut hooks3 = loom_core::HookRegistry::new();
    hooks3.add(Arc::new(ClaimFirstPingThenCancelHook {
        calls: std::sync::atomic::AtomicUsize::new(0),
        cancel: cancel3.clone(),
    }));
    let provider3 = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("a1"))],
        vec![ModelEvent::Message(Message::assistant_text("a2"))],
    ]));
    let agent3 = loom_core::Agent::builder(provider3, "m")
        .hooks(hooks3)
        .build();
    let (mut run3, core_steer3) = agent3.start(vec![], "go", cancel3).unwrap();
    router3.attach(core_steer3);
    assert!(router3.steer_with_origin(
        AgentInput::text("ping"),
        loom_runtime::session::SteerOrigin::Extension
    ));
    assert!(router3.steer_with_origin(
        AgentInput::text("ping"),
        loom_runtime::session::SteerOrigin::User
    ));
    while futures::StreamExt::next(&mut run3).await.is_some() {}
    drop(run3);

    let undelivered3 = router3.close_and_drain_undelivered();
    assert_eq!(
        undelivered3,
        vec![AgentInput::text("ping")],
        "cancelled User 'ping' after claimed Extension 'ping' must be preserved in undelivered"
    );
}

#[tokio::test]
async fn closing_router_while_steers_are_in_flight_preserves_fifo_arrival_order_and_pending_flag() {
    let pending_flag = Arc::new(AtomicBool::new(false));
    let router = loom_runtime::session::SteerRouter::new(Some(pending_flag.clone()));
    let provider = Arc::new(ScriptedProvider::new(vec![
        vec![ModelEvent::Message(Message::assistant_text("t1"))],
        vec![ModelEvent::Message(Message::assistant_text("t2"))],
    ]));
    let agent = loom_core::Agent::builder(provider, "m").build();
    let (mut run, core_steer) = agent
        .start(vec![], "start", CancellationToken::new())
        .unwrap();
    router.attach(core_steer);
    assert!(router.steer_with_origin(
        AgentInput::text("s1"),
        loom_runtime::session::SteerOrigin::User
    ));
    assert!(router.steer_with_origin(
        AgentInput::text("s2"),
        loom_runtime::session::SteerOrigin::User
    ));

    // Step until turn 2 emits MessageStart("s1"), so [s1, s2] are in-flight in
    // loom-core and not yet acknowledged.
    let mut saw_t2 = false;
    while let Some(event) = futures::StreamExt::next(&mut run).await {
        match event {
            loom_core::AgentEvent::TurnStart { turn: 2 } => saw_t2 = true,
            loom_core::AgentEvent::MessageStart { message }
                if saw_t2 && message == Message::user("s1") =>
            {
                break;
            }
            _ => {}
        }
    }

    // Enqueue s3 into core_steer.queue while [s1, s2] are in-flight, then close
    // the router BEFORE dropping `run`.
    assert!(router.steer_with_origin(
        AgentInput::text("s3"),
        loom_runtime::session::SteerOrigin::User
    ));
    router.close_and_stash();
    assert!(
        pending_flag.load(Ordering::SeqCst),
        "pending_flag must stay true while in-flight/stashed user steers exist"
    );

    // Dropping `run` requeues [s1, s2] into core_steer.
    drop(run);
    let drained = router.close_and_drain_undelivered();
    assert_eq!(
        drained,
        vec![
            AgentInput::text("s1"),
            AgentInput::text("s2"),
            AgentInput::text("s3"),
        ],
        "earlier in-flight steers must precede later queued steers in exact FIFO order"
    );
    assert!(
        !pending_flag.load(Ordering::SeqCst),
        "pending_flag must clear after all undelivered steers are drained"
    );
}
