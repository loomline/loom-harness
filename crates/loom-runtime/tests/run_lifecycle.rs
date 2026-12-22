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
        _ctx: &mut ModelSelectionContext,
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
