use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use futures::executor::block_on;
use loom_core::{
    Hook, HookEvent, HookPoint, HookRegistration, HookRegistry, LoomError, TurnEndAction,
};

#[test]
fn hook_registration_point_filters_dispatch_without_consuming_once() {
    struct CountingHook {
        turn_start_calls: AtomicUsize,
        turn_end_calls: AtomicUsize,
    }

    #[async_trait]
    impl Hook for CountingHook {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            if matches!(event, HookEvent::TurnStart { .. }) {
                self.turn_start_calls.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }

        async fn on_turn_end(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _turn: usize,
            _continuation_active: bool,
        ) -> Result<TurnEndAction, LoomError> {
            self.turn_end_calls.fetch_add(1, Ordering::SeqCst);
            Ok(TurnEndAction::default())
        }
    }

    let hook = Arc::new(CountingHook {
        turn_start_calls: AtomicUsize::new(0),
        turn_end_calls: AtomicUsize::new(0),
    });
    let registry = HookRegistry::new();
    let reg = HookRegistration::new("once-on-turn-end")
        .with_once(true)
        .with_point(HookPoint::TurnEnd);

    let encoded = serde_json::to_value(&reg).unwrap();
    assert_eq!(encoded["point"], serde_json::json!("turn.end"));
    let decoded: HookRegistration = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded.point, Some(HookPoint::TurnEnd));
    assert!(decoded.once);

    let default_encoded = serde_json::to_value(HookRegistration::new("any")).unwrap();
    assert!(default_encoded.get("point").is_none());

    registry.register(hook.clone(), reg);

    let ctx = loom_core::ReadonlyContext::default();
    block_on(registry.emit(&ctx, &HookEvent::TurnStart { turn: 1 })).unwrap();
    block_on(registry.emit(&ctx, &HookEvent::AgentStart)).unwrap();
    assert_eq!(hook.turn_start_calls.load(Ordering::SeqCst), 0);
    assert_eq!(hook.turn_end_calls.load(Ordering::SeqCst), 0);

    block_on(registry.on_turn_end(&ctx, 1, false)).unwrap();
    block_on(registry.on_turn_end(&ctx, 2, false)).unwrap();
    assert_eq!(hook.turn_end_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn hook_point_all_contains_unique_entries_and_covers_catalog() {
    let mut unique = std::collections::BTreeSet::new();
    for &point in HookPoint::ALL {
        assert!(unique.insert(point), "duplicate HookPoint: {point:?}");
        let _ = match point {
            HookPoint::InputTransform
            | HookPoint::InputClaim
            | HookPoint::RunStart
            | HookPoint::RunBeforeSettle
            | HookPoint::RunSettled
            | HookPoint::RunEnd
            | HookPoint::TurnStart
            | HookPoint::TurnEnd
            | HookPoint::PromptAssemble
            | HookPoint::ContextTransform
            | HookPoint::ContextInject
            | HookPoint::ModelConvert
            | HookPoint::ModelSelect
            | HookPoint::ModelThinking
            | HookPoint::ModelHeaders
            | HookPoint::ModelRequest
            | HookPoint::ModelResponse
            | HookPoint::ModelCallStart
            | HookPoint::ModelCallEnd
            | HookPoint::ModelAttemptStart
            | HookPoint::ModelAttemptEnd
            | HookPoint::ToolLoadout
            | HookPoint::ToolBefore
            | HookPoint::ToolAfter
            | HookPoint::ToolProgress
            | HookPoint::ToolStart
            | HookPoint::ToolEnd
            | HookPoint::CompactBefore
            | HookPoint::CompactSummary
            | HookPoint::CompactAfter
            | HookPoint::CompactFailed
            | HookPoint::SessionBeforeSwitch
            | HookPoint::SessionBeforeFork
            | HookPoint::SessionBeforeTree
            | HookPoint::SessionStart
            | HookPoint::SessionShutdown
            | HookPoint::SubagentSpawned
            | HookPoint::SubagentProgress
            | HookPoint::SubagentEnded
            | HookPoint::TaskSpawned
            | HookPoint::TaskProgress
            | HookPoint::TaskEnded
            | HookPoint::CustomEmit => point.as_str(),
        };
    }
    assert_eq!(unique.len(), HookPoint::ALL.len());
}
