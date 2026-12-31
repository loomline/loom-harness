use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use futures::executor::block_on;
use loom_compaction::{run_compact_before, run_compact_summary_with_fallback};
use loom_core::{
    CancellationToken, Hook, HookEvent, HookRegistration, HookRegistry, LoomError, Message, Verdict,
};

#[test]
fn compact_before_vetoes_cleanly_without_error() {
    struct VetoHook;

    #[async_trait]
    impl Hook for VetoHook {
        async fn compact_before(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _messages: &[Message],
        ) -> Result<Verdict, LoomError> {
            Ok(Verdict::Deny {
                reason: "hold off".into(),
            })
        }
    }

    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(VetoHook));
    let allowed = block_on(run_compact_before(
        &hooks,
        &[Message::user("hi")],
        &CancellationToken::new(),
    ))
    .unwrap();
    assert!(!allowed);
}

#[test]
fn compact_summary_claim_replaces_default_and_fails_open_on_error() {
    struct ClaimSummaryHook;

    #[async_trait]
    impl Hook for ClaimSummaryHook {
        async fn compact_summary(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _messages: &[Message],
        ) -> Result<Option<String>, LoomError> {
            Ok(Some("custom summary".into()))
        }
    }

    struct FailingSummaryHook {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Hook for FailingSummaryHook {
        async fn compact_summary(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            _messages: &[Message],
        ) -> Result<Option<String>, LoomError> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Err(LoomError::provider("summarizer hook failed"))
        }
    }

    struct EventRecorder {
        events: Arc<Mutex<Vec<HookEvent>>>,
    }

    #[async_trait]
    impl Hook for EventRecorder {
        async fn on_event(
            &self,
            _ctx: &loom_core::ReadonlyContext,
            event: &HookEvent,
        ) -> Result<(), LoomError> {
            self.events.lock().unwrap().push(event.clone());
            Ok(())
        }
    }

    let events = Arc::new(Mutex::new(Vec::new()));
    let mut hooks = HookRegistry::new();
    hooks.add(Arc::new(ClaimSummaryHook));
    hooks.add(Arc::new(EventRecorder {
        events: events.clone(),
    }));
    let default_called = Arc::new(AtomicUsize::new(0));
    let summary = block_on(run_compact_summary_with_fallback(
        &hooks,
        &[Message::user("hello")],
        &CancellationToken::new(),
        || {
            default_called.fetch_add(1, Ordering::SeqCst);
            async { Ok("default summary".into()) }
        },
    ))
    .unwrap();
    assert_eq!(summary, "custom summary");
    assert_eq!(default_called.load(Ordering::SeqCst), 0);
    assert!(matches!(
        events.lock().unwrap().last(),
        Some(HookEvent::CompactAfter { summary_len: 14 })
    ));

    // Failing summary hook fails open, falls back to default, and quarantines after 3 strikes.
    let fail_calls = Arc::new(AtomicUsize::new(0));
    let hooks = HookRegistry::new();
    let sub = hooks.register(
        Arc::new(FailingSummaryHook {
            calls: fail_calls.clone(),
        }),
        HookRegistration::new("flaky-summary"),
    );
    for _ in 0..4 {
        let summary = block_on(run_compact_summary_with_fallback(
            &hooks,
            &[Message::user("hello")],
            &CancellationToken::new(),
            || async { Ok("fallback".into()) },
        ))
        .unwrap();
        assert_eq!(summary, "fallback");
    }
    assert_eq!(fail_calls.load(Ordering::SeqCst), 3);
    assert!(hooks.is_quarantined(&sub, loom_core::HookPoint::CompactSummary));
}
