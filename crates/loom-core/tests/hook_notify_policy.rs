use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::executor::block_on;

use loom_core::{
    Agent, AgentEndReason, AgentEvent, CancellationToken, DEFAULT_HOOK_QUARANTINE_STRIKES,
    ErrorKind, ErrorPhase, Hook, HookDispatchKind, HookDispatchTarget, HookEvent,
    HookFailurePolicy, HookPoint, HookRegistration, HookRegistry, LoomError, Message, ModelEvent,
    PromptSection, TurnEndAction,
};
use loom_testing::ScriptedProvider;

#[test]
fn system_prompt_assembled_notify_error_fails_open_and_run_completes() {
    struct FailingPromptNotifyHook {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Hook for FailingPromptNotifyHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if matches!(event, HookEvent::SystemPromptAssembled { .. }) {
                self.calls.fetch_add(1, Ordering::SeqCst);
                return Err(LoomError::config("prompt assembled observer failed"));
            }
            Ok(())
        }
    }

    struct FollowingObserverHook {
        seen_prompts: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl Hook for FollowingObserverHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if let HookEvent::SystemPromptAssembled { prompt } = event {
                self.seen_prompts.lock().unwrap().push(prompt.clone());
            }
            Ok(())
        }
    }

    let failing_calls = Arc::new(AtomicUsize::new(0));
    let seen_prompts = Arc::new(Mutex::new(Vec::new()));
    let hooks = HookRegistry::new();
    hooks.register(
        Arc::new(FailingPromptNotifyHook {
            calls: failing_calls.clone(),
        }),
        HookRegistration::new("failing-prompt-observer"),
    );
    hooks.register(
        Arc::new(FollowingObserverHook {
            seen_prompts: seen_prompts.clone(),
        }),
        HookRegistration::new("following-prompt-observer"),
    );

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hooks(hooks.clone())
        .build();

    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "hi", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );

    assert_eq!(failing_calls.load(Ordering::SeqCst), 1);
    assert_eq!(seen_prompts.lock().unwrap().len(), 1);
    assert_eq!(provider.requests().len(), 1);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. })),
        "SystemPromptAssembled notify error must not emit fatal AgentEvent::Error: {events:?}"
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert!(
        hooks.audit_records().iter().any(|record| {
            record.point == HookPoint::PromptAssemble
                && record.dispatch_kind == Some(HookDispatchKind::Notify)
                && record.event.as_deref() == Some("system_prompt_assembled")
                && record.registration == "failing-prompt-observer"
                && record.decision == "error"
        }),
        "notify error must still be audited with Notify dispatch_kind and event name"
    );
}

#[test]
fn system_prompt_assembled_notify_timeout_fails_open_and_run_completes() {
    struct HangingPromptNotifyHook {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Hook for HangingPromptNotifyHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if matches!(event, HookEvent::SystemPromptAssembled { .. }) {
                self.calls.fetch_add(1, Ordering::SeqCst);
                futures::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    let calls = Arc::new(AtomicUsize::new(0));
    let hooks = HookRegistry::new();
    hooks.register(
        Arc::new(HangingPromptNotifyHook {
            calls: calls.clone(),
        }),
        HookRegistration::new("slow-prompt-observer").with_timeout(Duration::from_millis(30)),
    );

    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hooks(hooks.clone())
        .build();

    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "hi", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(provider.requests().len(), 1);
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. })),
        "SystemPromptAssembled notify timeout must not abort the run: {events:?}"
    );
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(hooks.dispatch_summary().timeouts, 1);
    assert!(hooks.audit_records().iter().any(|record| {
        record.point == HookPoint::PromptAssemble
            && record.dispatch_kind == Some(HookDispatchKind::Notify)
            && record.event.as_deref() == Some("system_prompt_assembled")
            && record.registration == "slow-prompt-observer"
            && record.decision == "timeout"
            && record
                .reason
                .as_deref()
                .is_some_and(|r| r.starts_with("notify hook `system_prompt_assembled` timed out"))
    }));
}

#[test]
fn system_prompt_assembled_notify_quarantines_without_affecting_prompt_assemble_transform() {
    struct DualPromptHook {
        transform_calls: Arc<AtomicUsize>,
        notify_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Hook for DualPromptHook {
        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            sections: &mut Vec<PromptSection>,
        ) -> Result<(), LoomError> {
            self.transform_calls.fetch_add(1, Ordering::SeqCst);
            sections.push(PromptSection::new("s", "S", "body"));
            Ok(())
        }

        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if matches!(event, HookEvent::SystemPromptAssembled { .. }) {
                self.notify_calls.fetch_add(1, Ordering::SeqCst);
                return Err(LoomError::config("notify boom"));
            }
            Ok(())
        }
    }

    let transform_calls = Arc::new(AtomicUsize::new(0));
    let notify_calls = Arc::new(AtomicUsize::new(0));
    let registry = HookRegistry::new();
    let sub = registry.register(
        Arc::new(DualPromptHook {
            transform_calls: transform_calls.clone(),
            notify_calls: notify_calls.clone(),
        }),
        HookRegistration::new("dual-prompt"),
    );

    let ctx = loom_core::ReadonlyContext::default();
    for _ in 0..5 {
        let mut sections = Vec::new();
        block_on(registry.on_system_prompt(&ctx, &mut sections)).unwrap();
        assert_eq!(sections.len(), 1);
        block_on(registry.emit(
            &ctx,
            &HookEvent::SystemPromptAssembled {
                prompt: "rendered".into(),
            },
        ))
        .unwrap();
    }

    assert_eq!(
        notify_calls.load(Ordering::SeqCst),
        DEFAULT_HOOK_QUARANTINE_STRIKES as usize,
        "failing SystemPromptAssembled observer must quarantine after strike threshold"
    );
    assert_eq!(
        transform_calls.load(Ordering::SeqCst),
        5,
        "PromptAssemble transform hook must continue running and never be quarantined"
    );
    assert!(!registry.is_quarantined(&sub, HookPoint::PromptAssemble));
    assert!(registry.is_notify_quarantined(&sub, HookPoint::PromptAssemble));
    assert!(registry.is_event_quarantined(
        &sub,
        &HookEvent::SystemPromptAssembled {
            prompt: String::new(),
        },
    ));
    let summary = registry.dispatch_summary();
    assert_eq!(summary.quarantines, 1);
    assert_eq!(summary.dispatches_by_point.get("prompt.assemble"), Some(&5));
    assert_eq!(
        summary
            .dispatches_by_point
            .get("notify:system_prompt_assembled"),
        Some(&(DEFAULT_HOOK_QUARANTINE_STRIKES as u64))
    );
    assert!(registry.audit_records().iter().any(|record| {
        record.point == HookPoint::PromptAssemble
            && record.dispatch_kind == Some(HookDispatchKind::Notify)
            && record.event.as_deref() == Some("system_prompt_assembled")
            && record.decision == "quarantined"
            && record
                .reason
                .as_deref()
                .is_some_and(|r| r.contains("notify event `system_prompt_assembled`"))
    }));
}

#[test]
fn turn_end_notify_and_transform_quarantine_channels_are_isolated() {
    struct AlternatingTurnEndHook {
        fail_transform: bool,
        fail_notify: bool,
        transform_calls: Arc<AtomicUsize>,
        notify_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Hook for AlternatingTurnEndHook {
        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            self.transform_calls.fetch_add(1, Ordering::SeqCst);
            if self.fail_transform {
                Err(LoomError::config("transform turn_end boom"))
            } else {
                Ok(TurnEndAction::default())
            }
        }

        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if matches!(event, HookEvent::TurnEnd { .. }) {
                self.notify_calls.fetch_add(1, Ordering::SeqCst);
                if self.fail_notify {
                    return Err(LoomError::config("notify turn_end boom"));
                }
            }
            Ok(())
        }
    }

    let strikes = DEFAULT_HOOK_QUARANTINE_STRIKES as usize;

    // Case 1: notify TurnEnd fails repeatedly while transform on_turn_end succeeds.
    let transform_calls = Arc::new(AtomicUsize::new(0));
    let notify_calls = Arc::new(AtomicUsize::new(0));
    let registry = HookRegistry::new();
    let sub = registry.register(
        Arc::new(AlternatingTurnEndHook {
            fail_transform: false,
            fail_notify: true,
            transform_calls: transform_calls.clone(),
            notify_calls: notify_calls.clone(),
        }),
        HookRegistration::new("notify-flaky"),
    );
    let ctx = loom_core::ReadonlyContext::default();
    for turn in 1..=5 {
        block_on(registry.on_turn_end(&ctx, turn, false)).unwrap();
        block_on(registry.emit(&ctx, &HookEvent::TurnEnd { turn })).unwrap();
    }
    assert_eq!(notify_calls.load(Ordering::SeqCst), strikes);
    assert_eq!(transform_calls.load(Ordering::SeqCst), 5);
    assert!(!registry.is_quarantined(&sub, HookPoint::TurnEnd));
    assert!(registry.is_notify_quarantined(&sub, HookPoint::TurnEnd));
    assert!(registry.is_event_quarantined(&sub, &HookEvent::TurnEnd { turn: 1 }));
    assert_eq!(registry.dispatch_summary().quarantines, 1);
    assert!(registry.audit_records().iter().any(|record| {
        record.point == HookPoint::TurnEnd
            && record.dispatch_kind == Some(HookDispatchKind::Notify)
            && record.event.as_deref() == Some("turn_end")
            && record.decision == "quarantined"
    }));

    // Case 2: transform on_turn_end fails repeatedly while notify TurnEnd succeeds.
    let transform_calls = Arc::new(AtomicUsize::new(0));
    let notify_calls = Arc::new(AtomicUsize::new(0));
    let registry = HookRegistry::new();
    let sub = registry.register(
        Arc::new(AlternatingTurnEndHook {
            fail_transform: true,
            fail_notify: false,
            transform_calls: transform_calls.clone(),
            notify_calls: notify_calls.clone(),
        }),
        HookRegistration::new("transform-flaky"),
    );
    let ctx = loom_core::ReadonlyContext::default();
    for turn in 1..=5 {
        block_on(registry.on_turn_end(&ctx, turn, false)).unwrap();
        block_on(registry.emit(&ctx, &HookEvent::TurnEnd { turn })).unwrap();
    }
    assert_eq!(transform_calls.load(Ordering::SeqCst), strikes);
    assert_eq!(notify_calls.load(Ordering::SeqCst), 5);
    assert!(registry.is_quarantined(&sub, HookPoint::TurnEnd));
    assert!(!registry.is_notify_quarantined(&sub, HookPoint::TurnEnd));
    assert!(!registry.is_event_quarantined(&sub, &HookEvent::TurnEnd { turn: 1 }));
    assert_eq!(registry.dispatch_summary().quarantines, 1);
    assert!(registry.audit_records().iter().any(|record| {
        record.point == HookPoint::TurnEnd
            && record.dispatch_kind == Some(HookDispatchKind::Transform)
            && record.event.is_none()
            && record.decision == "quarantined"
    }));
}

#[test]
fn actionable_once_hooks_are_not_consumed_by_notify_dispatch_and_vice_versa() {
    struct CountingHook {
        turn_end_action_calls: AtomicUsize,
        prompt_action_calls: AtomicUsize,
        event_calls: AtomicUsize,
    }

    impl CountingHook {
        fn new() -> Self {
            Self {
                turn_end_action_calls: AtomicUsize::new(0),
                prompt_action_calls: AtomicUsize::new(0),
                event_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Hook for CountingHook {
        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            self.turn_end_action_calls.fetch_add(1, Ordering::SeqCst);
            Ok(TurnEndAction::default())
        }

        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _sections: &mut Vec<PromptSection>,
        ) -> Result<(), LoomError> {
            self.prompt_action_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _event: &HookEvent,
        ) -> Result<(), LoomError> {
            self.event_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let turn_end_once = Arc::new(CountingHook::new());
    let prompt_once = Arc::new(CountingHook::new());
    let notify_once = Arc::new(CountingHook::new());

    let registry = HookRegistry::new();
    registry.register(
        turn_end_once.clone(),
        HookRegistration::new("once-turn-end")
            .with_once(true)
            .with_point(HookPoint::TurnEnd),
    );
    registry.register(
        prompt_once.clone(),
        HookRegistration::new("once-prompt")
            .with_once(true)
            .with_point(HookPoint::PromptAssemble),
    );
    registry.register(
        notify_once.clone(),
        HookRegistration::new("once-turn-start")
            .with_once(true)
            .with_point(HookPoint::TurnStart),
    );

    // Notification dispatch on overlapping catalog points must never invoke or
    // consume actionable `once` hooks.
    let ctx = loom_core::ReadonlyContext::default();
    block_on(registry.emit(&ctx, &HookEvent::TurnEnd { turn: 1 })).unwrap();
    block_on(registry.emit(
        &ctx,
        &HookEvent::SystemPromptAssembled { prompt: "p".into() },
    ))
    .unwrap();
    assert_eq!(turn_end_once.event_calls.load(Ordering::SeqCst), 0);
    assert_eq!(prompt_once.event_calls.load(Ordering::SeqCst), 0);
    assert_eq!(notify_once.event_calls.load(Ordering::SeqCst), 0);

    // Actionable hooks run exactly once and must not consume the notify `once` hook.
    block_on(registry.on_turn_end(&ctx, 1, false)).unwrap();
    block_on(registry.on_turn_end(&ctx, 2, false)).unwrap();
    let mut sections = Vec::new();
    block_on(registry.on_system_prompt(&ctx, &mut sections)).unwrap();
    block_on(registry.on_system_prompt(&ctx, &mut sections)).unwrap();

    assert_eq!(
        turn_end_once.turn_end_action_calls.load(Ordering::SeqCst),
        1
    );
    assert_eq!(prompt_once.prompt_action_calls.load(Ordering::SeqCst), 1);
    assert_eq!(notify_once.turn_end_action_calls.load(Ordering::SeqCst), 0);
    assert_eq!(notify_once.prompt_action_calls.load(Ordering::SeqCst), 0);
    assert_eq!(notify_once.event_calls.load(Ordering::SeqCst), 0);

    // Notify `once` hook still fires exactly once on its matching notify event.
    block_on(registry.emit(&ctx, &HookEvent::TurnStart { turn: 1 })).unwrap();
    block_on(registry.emit(&ctx, &HookEvent::TurnStart { turn: 2 })).unwrap();
    assert_eq!(notify_once.event_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn actionable_turn_end_once_survives_error_turn_notify_in_agent_loop() {
    struct OnceTurnEndHook {
        action_calls: Arc<AtomicUsize>,
        event_calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Hook for OnceTurnEndHook {
        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            self.action_calls.fetch_add(1, Ordering::SeqCst);
            Ok(TurnEndAction::default())
        }

        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _event: &HookEvent,
        ) -> Result<(), LoomError> {
            self.event_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    let action_calls = Arc::new(AtomicUsize::new(0));
    let event_calls = Arc::new(AtomicUsize::new(0));
    let hooks = HookRegistry::new();
    hooks.register(
        Arc::new(OnceTurnEndHook {
            action_calls: action_calls.clone(),
            event_calls: event_calls.clone(),
        }),
        HookRegistration::new("once-turn-end")
            .with_once(true)
            .with_point(HookPoint::TurnEnd),
    );

    // Run 1 errors during the model call so only `HookEvent::TurnEnd` fires in cleanup.
    let failing_provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Error(
        LoomError::provider("boom"),
    )]]));
    let agent1 = Agent::builder(failing_provider, "m")
        .hooks(hooks.clone())
        .build();
    let events1: Vec<AgentEvent> = block_on(
        agent1
            .start(vec![], "first", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert_eq!(
        events1.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
    assert_eq!(action_calls.load(Ordering::SeqCst), 0);
    assert_eq!(event_calls.load(Ordering::SeqCst), 0);

    // Run 2 completes normally; the actionable `once` hook must still fire once.
    let ok_provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("ok"),
    )]]));
    let agent2 = Agent::builder(ok_provider, "m").hooks(hooks).build();
    let events2: Vec<AgentEvent> = block_on(
        agent2
            .start(vec![], "second", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert_eq!(
        events2.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Completed
        })
    );
    assert_eq!(action_calls.load(Ordering::SeqCst), 1);
    assert_eq!(event_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn prompt_assemble_transform_error_and_timeout_still_fail_closed() {
    struct FailingPromptTransformHook;

    #[async_trait]
    impl Hook for FailingPromptTransformHook {
        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _sections: &mut Vec<PromptSection>,
        ) -> Result<(), LoomError> {
            Err(LoomError::config("prompt transform error"))
        }
    }

    struct HangingPromptTransformHook;

    #[async_trait]
    impl Hook for HangingPromptTransformHook {
        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _sections: &mut Vec<PromptSection>,
        ) -> Result<(), LoomError> {
            futures::future::pending::<()>().await;
            Ok(())
        }
    }

    // Error fails closed before provider call and never quarantines.
    let hooks = HookRegistry::new();
    let sub = hooks.register(
        Arc::new(FailingPromptTransformHook),
        HookRegistration::new("bad-prompt-transform").with_point(HookPoint::PromptAssemble),
    );
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hooks(hooks.clone())
        .build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "hi", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert!(provider.requests().is_empty());
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Error { error } if error.message == "prompt transform error"
    )));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
    assert!(!hooks.is_quarantined(&sub, HookPoint::PromptAssemble));

    // Timeout fails closed before provider call and never quarantines.
    let hooks = HookRegistry::new();
    let sub = hooks.register(
        Arc::new(HangingPromptTransformHook),
        HookRegistration::new("slow-prompt-transform")
            .with_point(HookPoint::PromptAssemble)
            .with_timeout(Duration::from_millis(30)),
    );
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hooks(hooks.clone())
        .build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "hi", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert!(provider.requests().is_empty());
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Error { error }
            if error.kind == ErrorKind::Timeout
                && error.message.starts_with("hook `prompt.assemble` timed out")
    )));
    assert!(hooks.audit_records().iter().any(|record| {
        record.point == HookPoint::PromptAssemble
            && record.dispatch_kind == Some(HookDispatchKind::Transform)
            && record.event.is_none()
            && record.decision == "timeout"
    }));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
    assert!(!hooks.is_quarantined(&sub, HookPoint::PromptAssemble));
}

#[test]
fn pinned_notify_once_observers_on_overlapping_points_and_unscoped_notify_once() {
    struct DualCounterHook {
        prompt_action_calls: AtomicUsize,
        turn_end_action_calls: AtomicUsize,
        prompt_event_calls: AtomicUsize,
        turn_end_event_calls: AtomicUsize,
        other_event_calls: AtomicUsize,
    }

    impl DualCounterHook {
        fn new() -> Self {
            Self {
                prompt_action_calls: AtomicUsize::new(0),
                turn_end_action_calls: AtomicUsize::new(0),
                prompt_event_calls: AtomicUsize::new(0),
                turn_end_event_calls: AtomicUsize::new(0),
                other_event_calls: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl Hook for DualCounterHook {
        async fn on_system_prompt(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _sections: &mut Vec<PromptSection>,
        ) -> Result<(), LoomError> {
            self.prompt_action_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            self.turn_end_action_calls.fetch_add(1, Ordering::SeqCst);
            Ok(TurnEndAction::default())
        }

        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            match event {
                HookEvent::SystemPromptAssembled { .. } => {
                    self.prompt_event_calls.fetch_add(1, Ordering::SeqCst);
                }
                HookEvent::TurnEnd { .. } => {
                    self.turn_end_event_calls.fetch_add(1, Ordering::SeqCst);
                }
                _ => {
                    self.other_event_calls.fetch_add(1, Ordering::SeqCst);
                }
            }
            Ok(())
        }
    }

    let prompt_notify = Arc::new(DualCounterHook::new());
    let turn_end_notify = Arc::new(DualCounterHook::new());
    let unscoped_notify = Arc::new(DualCounterHook::new());

    let prompt_reg = HookRegistration::new("prompt-obs")
        .with_notify_point(HookPoint::PromptAssemble)
        .with_once(true);
    let turn_end_reg = HookRegistration::new("turn-end-obs")
        .with_notify_point(HookPoint::TurnEnd)
        .with_once(true);
    let unscoped_reg = HookRegistration::new("any-notify-once")
        .with_notify_only()
        .with_once(true);

    // Serde round-trip preserves explicit dispatch target and omits default Any.
    let encoded = serde_json::to_value(&prompt_reg).unwrap();
    assert_eq!(encoded["target"], serde_json::json!("notify_only"));
    let decoded: HookRegistration = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded.target, HookDispatchTarget::NotifyOnly);
    assert_eq!(decoded.point, Some(HookPoint::PromptAssemble));
    let default_encoded = serde_json::to_value(HookRegistration::new("default")).unwrap();
    assert!(default_encoded.get("target").is_none());

    let registry = HookRegistry::new();
    registry.register(prompt_notify.clone(), prompt_reg);
    registry.register(turn_end_notify.clone(), turn_end_reg);
    registry.register(unscoped_notify.clone(), unscoped_reg);

    // Typed transform calls must never invoke or consume NotifyOnly `once` hooks.
    let ctx = loom_core::ReadonlyContext::default();
    let mut sections = Vec::new();
    block_on(registry.on_system_prompt(&ctx, &mut sections)).unwrap();
    block_on(registry.on_turn_end(&ctx, 1, false)).unwrap();
    for h in [&prompt_notify, &turn_end_notify, &unscoped_notify] {
        assert_eq!(h.prompt_action_calls.load(Ordering::SeqCst), 0);
        assert_eq!(h.turn_end_action_calls.load(Ordering::SeqCst), 0);
    }

    // Matching notify events invoke each pinned observer exactly once; unscoped
    // notify-only hook consumes on the first notify event and skips subsequent ones.
    block_on(registry.emit(
        &ctx,
        &HookEvent::SystemPromptAssembled { prompt: "p".into() },
    ))
    .unwrap();
    block_on(registry.emit(
        &ctx,
        &HookEvent::SystemPromptAssembled { prompt: "p".into() },
    ))
    .unwrap();
    block_on(registry.emit(&ctx, &HookEvent::TurnEnd { turn: 1 })).unwrap();
    block_on(registry.emit(&ctx, &HookEvent::TurnEnd { turn: 2 })).unwrap();

    assert_eq!(prompt_notify.prompt_event_calls.load(Ordering::SeqCst), 1);
    assert_eq!(prompt_notify.turn_end_event_calls.load(Ordering::SeqCst), 0);
    assert_eq!(
        turn_end_notify.turn_end_event_calls.load(Ordering::SeqCst),
        1
    );
    assert_eq!(turn_end_notify.prompt_event_calls.load(Ordering::SeqCst), 0);
    assert_eq!(unscoped_notify.prompt_event_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        unscoped_notify.turn_end_event_calls.load(Ordering::SeqCst),
        0
    );
}

#[test]
fn system_prompt_assembled_notify_cancel_and_panic_propagate() {
    struct CancelOnPromptNotifyHook {
        cancel: CancellationToken,
    }

    #[async_trait]
    impl Hook for CancelOnPromptNotifyHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if matches!(event, HookEvent::SystemPromptAssembled { .. }) {
                self.cancel.cancel();
                futures::future::pending::<()>().await;
            }
            Ok(())
        }
    }

    struct PanicOnPromptNotifyHook;

    #[async_trait]
    impl Hook for PanicOnPromptNotifyHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if matches!(event, HookEvent::SystemPromptAssembled { .. }) {
                panic!("prompt observer panic");
            }
            Ok(())
        }
    }

    // Cancellation during SystemPromptAssembled propagates as Cancelled (never FailOpen).
    let cancel = CancellationToken::new();
    let hooks = HookRegistry::new();
    hooks.register(
        Arc::new(CancelOnPromptNotifyHook {
            cancel: cancel.clone(),
        }),
        HookRegistration::new("cancel-prompt-obs"),
    );
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m")
        .hooks(hooks.clone())
        .build();
    let events: Vec<AgentEvent> = block_on(agent.start(vec![], "hi", cancel).unwrap().0.collect());
    assert!(provider.requests().is_empty());
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Cancelled
        })
    );
    assert_eq!(hooks.dispatch_summary().cancellations, 1);

    // Panic during SystemPromptAssembled propagates as Internal Hook error and ends run with Error.
    let hooks = HookRegistry::new();
    hooks.register(
        Arc::new(PanicOnPromptNotifyHook),
        HookRegistration::new("panic-prompt-obs"),
    );
    let provider = Arc::new(ScriptedProvider::new(vec![vec![ModelEvent::Message(
        Message::assistant_text("unused"),
    )]]));
    let agent = Agent::builder(provider.clone(), "m").hooks(hooks).build();
    let events: Vec<AgentEvent> = block_on(
        agent
            .start(vec![], "hi", CancellationToken::new())
            .unwrap()
            .0
            .collect(),
    );
    assert!(provider.requests().is_empty());
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::Error { error }
            if error.kind == ErrorKind::Internal
                && error.phase == Some(ErrorPhase::Hook)
                && error.message.contains("prompt observer panic")
    )));
    assert_eq!(
        events.last(),
        Some(&AgentEvent::AgentEnd {
            reason: AgentEndReason::Error
        })
    );
}

#[test]
fn hook_event_declares_notify_fail_open_policy_distinct_from_transform_points() {
    let prompt_event = HookEvent::SystemPromptAssembled {
        prompt: "system".into(),
    };
    assert_eq!(prompt_event.point(), HookPoint::PromptAssemble);
    assert_eq!(prompt_event.dispatch_kind(), HookDispatchKind::Notify);
    assert_eq!(prompt_event.failure_policy(), HookFailurePolicy::FailOpen);
    assert_eq!(prompt_event.default_timeout(), Duration::from_secs(5));
    assert_eq!(
        HookPoint::PromptAssemble.dispatch_kind(),
        HookDispatchKind::Transform
    );
    assert_eq!(
        HookPoint::PromptAssemble.failure_policy(),
        HookFailurePolicy::FailClosed
    );

    let turn_end_event = HookEvent::TurnEnd { turn: 1 };
    assert_eq!(turn_end_event.point(), HookPoint::TurnEnd);
    assert_eq!(turn_end_event.dispatch_kind(), HookDispatchKind::Notify);
    assert_eq!(turn_end_event.failure_policy(), HookFailurePolicy::FailOpen);
    assert_eq!(turn_end_event.default_timeout(), Duration::from_secs(5));
    assert_eq!(
        HookPoint::TurnEnd.dispatch_kind(),
        HookDispatchKind::Transform
    );
    assert_eq!(
        HookPoint::TurnEnd.failure_policy(),
        HookFailurePolicy::FailOpen
    );
}
